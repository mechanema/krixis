// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The deciders of each decision gate: the one that decides, and a shadow decider that answers the
//! same questions next to it (issue #95).
//!
//! # The shadow call
//!
//! A gate with a [`ShadowSettings`] asks its questions to a model of the System One API, such as
//! Clef on Workers AI, in the same attempt of `CallDecider`:
//!
//! - It runs only once the deciding decider has answered, and the attempt waits for it. A failed
//!   deciding call is retried: a shadow call before it would be paid again for each retry.
//! - It changes no band, no verdict and no state of the run. Its answers go to
//!   `runs/<run_id>/shadow/<seq>-<gate>.json` ([`layout::shadow`](crate::layout::shadow)), named by the `seq` of the
//!   decision record of the attempt, so that each pairs with its record. The key is out of
//!   `audit/`: out of the hash chain of the decision records and out of the bucket lock. The
//!   retention of the run artifacts applies.
//! - A shadow call that fails, or whose answers R2 does not take, fails nothing: the
//!   [`Report`](crate::Report) names it in [`Report::shadows`](crate::Report::shadows), and the
//!   host logs it. It never reaches the context of the run.
//! - The kill switch is read again just before the shadow call, as before each call: a switch
//!   that is on, or that cannot be read, holds it, and nothing is sent.
//! - The run is charged the estimate of the shadow call, [`ShadowSettings::estimate`], on top of
//!   the estimate of the deciding call, unless the call was held or refused before it was sent. This
//!   is the one effect of a shadow decider on a run: it spends budget, so a run can escalate on
//!   its budget sooner.
//!
//! A crash during the shadow call cuts the attempt: it is fed back as `CommandFailed`, and its
//! retry asks the deciding decider again. A shadow record may then stay with no decision record
//! of its `seq`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use krixis_core::gate::Gate;
use krixis_core::id::RunId;
use krixis_core::units::{Cost, Timestamp};
use krixis_decider::{
    ModelAnswers, SystemOneModel, SystemOneRequest, SystemOneTransport, TransportError,
};
use serde::{Deserialize, Deserializer, Serialize};

/// The deciders of each decision gate.
///
/// Missing, every gate is decided by the decider of the host and has no shadow decider: the run
/// behaves as before issue #95.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deciders {
    /// The triage gate.
    #[serde(default)]
    pub triage: GateDeciders,
    /// The plan gate.
    #[serde(default)]
    pub plan: GateDeciders,
    /// The tool watchdog.
    #[serde(default)]
    pub tool_watchdog: GateDeciders,
    /// The pull request review gate.
    #[serde(default)]
    pub pr_review: GateDeciders,
}

impl Deciders {
    /// The deciders of `gate`.
    #[must_use]
    pub const fn of(&self, gate: Gate) -> &GateDeciders {
        match gate {
            Gate::Triage => &self.triage,
            Gate::Plan => &self.plan,
            Gate::ToolWatchdog => &self.tool_watchdog,
            Gate::PrReview => &self.pr_review,
        }
    }

    /// The shadow decider of each gate that has one.
    pub fn shadows(&self) -> impl Iterator<Item = &ShadowSettings> {
        [
            &self.triage,
            &self.plan,
            &self.tool_watchdog,
            &self.pr_review,
        ]
        .into_iter()
        .filter_map(|gate| gate.shadow.as_ref())
    }

    /// The largest estimate of a shadow call: what a `CallDecider` may cost on top of the deciding
    /// call. [`Cost::ZERO`] when no gate has a shadow decider.
    #[must_use]
    pub fn shadow_estimate(&self) -> Cost {
        self.shadows()
            .map(|shadow| shadow.estimate)
            .max()
            .unwrap_or(Cost::ZERO)
    }
}

/// The deciders of one decision gate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateDeciders {
    /// The decider whose answers set the band and the verdict. `fallback` when absent.
    #[serde(default)]
    pub decides: Deciding,
    /// The decider that answers the same questions in shadow, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow: Option<ShadowSettings>,
}

/// The decider whose answers set the band and the verdict of a gate.
///
/// Only the decider of the host decides today. A model of the System One API, `clef` or
/// `clef-flash`, is refused here: it stays a candidate until issue #50 calibrates its answers, and
/// runs as a shadow decider only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum Deciding {
    /// The `decider` port of the host: the fallback decider in the Worker (issue #86), the mock
    /// decider in the local runner.
    #[default]
    #[serde(rename = "fallback")]
    Fallback,
}

impl<'de> Deserialize<'de> for Deciding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        match name.as_str() {
            "fallback" => Ok(Self::Fallback),
            "clef" | "clef-flash" => Err(serde::de::Error::custom(format!(
                "{name} cannot decide a gate: Clef stays a candidate until issue #50 calibrates \
                 it, so set it as the shadow decider of the gate"
            ))),
            _ => Err(serde::de::Error::unknown_variant(&name, &["fallback"])),
        }
    }
}

/// The shadow decider of a gate: a model of the System One API, and the estimate of one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowSettings {
    /// The model: `clef` or `clef-flash`.
    pub model: SystemOneModel,
    /// The cost charged to the run for each shadow call. Workers AI bills the input tokens of a
    /// Clef model and no output token, and the decider reports no usage: set it to the context
    /// window of the model at its input price ([`SystemOneModel::context_window`]), an upper bound
    /// of the input tokens of one call, its prompt template included.
    pub estimate: Cost,
}

/// The shadow port of a host with no shadow decider, such as the local runner: every call fails
/// before any request.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoShadow;

/// Why every call of [`NoShadow`] fails.
pub const NO_SHADOW: &str = "this host has no shadow decider";

impl SystemOneTransport for NoShadow {
    async fn evaluate(&self, _request: &SystemOneRequest) -> Result<String, TransportError> {
        Err(TransportError::new(NO_SHADOW))
    }
}

/// The log line of a shadow call.
pub const SHADOW_LOG: &str = "krixis.decider.shadow";

/// One shadow call, for the logs of the host. It names the gate, the `seq` and the model, never a
/// byte of the context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowCall {
    /// The decision gate.
    pub gate: Gate,
    /// The `seq` of the decision record of the attempt.
    pub seq: u64,
    /// The model of the shadow decider.
    pub model: SystemOneModel,
    /// The cost charged to the run for the call.
    pub charged: Cost,
    /// How the call ended.
    pub outcome: ShadowOutcome,
}

/// How a shadow call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShadowOutcome {
    /// The model answered, and its answers are stored under `key`.
    Stored {
        /// The key of the record, under `runs/<run_id>/shadow/`.
        key: String,
        /// The model version that the reply named.
        model_version: String,
    },
    /// The model answered, and R2 did not take the record.
    Unstored {
        /// The key of the record.
        key: String,
        /// Why the store failed.
        error: String,
    },
    /// The kill switch was on, or could not be read, just before the call: nothing was sent, and
    /// nothing is charged.
    Held,
    /// The decider refused before any call: nothing was sent, and nothing is charged.
    Refused(String),
    /// The call failed, or its reply did not follow the API.
    Failed(String),
}

impl ShadowOutcome {
    /// The name of the outcome in the log line.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Stored { .. } => "stored",
            Self::Unstored { .. } => "unstored",
            Self::Held => "held",
            Self::Refused(_) => "refused",
            Self::Failed(_) => "failed",
        }
    }
}

/// The record of a shadow call, under `runs/<run_id>/shadow/<seq>-<gate>.json`: the answers of the
/// model, with the provider, the model, its version, the rubric version and the cache key. It has
/// no band and no verdict: the answers decide nothing.
#[derive(Serialize)]
pub(crate) struct ShadowRecord<'a> {
    pub(crate) run_id: &'a RunId,
    /// The `seq` of the decision record of the same attempt.
    pub(crate) seq: u64,
    pub(crate) answered_at: Timestamp,
    #[serde(flatten)]
    pub(crate) answers: &'a ModelAnswers,
}

impl ShadowRecord<'_> {
    /// The JSON of the record.
    pub(crate) fn to_json(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|error| error.to_string())
    }
}

/// The outcome of a shadow decision that failed, with the reason that the decider gave.
pub(crate) fn failed(error: &krixis_decider::DecideError) -> ShadowOutcome {
    if error.is_refusal() {
        ShadowOutcome::Refused(error.to_string())
    } else {
        ShadowOutcome::Failed(error.to_string())
    }
}

/// The model version of `answers`, as the reply named it.
pub(crate) fn model_version(answers: &ModelAnswers) -> String {
    answers.provider.model_version.clone()
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::Gate;
    use krixis_core::units::Cost;
    use krixis_decider::SystemOneModel;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{Deciders, Deciding, GateDeciders, ShadowSettings};

    #[test]
    fn missing_deciders_decide_with_the_host_and_have_no_shadow() {
        let deciders: Deciders = serde_json::from_value(json!({})).expect("parses");

        assert_eq!(deciders, Deciders::default());
        for gate in [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview] {
            assert_eq!(deciders.of(gate).decides, Deciding::Fallback);
            assert_eq!(deciders.of(gate).shadow, None);
        }
        assert_eq!(deciders.shadow_estimate(), Cost::ZERO);
    }

    #[test]
    fn a_gate_names_its_shadow_decider_and_the_largest_estimate_bounds_a_call() {
        let deciders: Deciders = serde_json::from_value(json!({
            "triage": {"decides": "fallback", "shadow": {"model": "clef", "estimate": 14_000}},
            "plan": {"shadow": {"model": "clef-flash", "estimate": 900}},
        }))
        .expect("parses");

        assert_eq!(
            deciders.of(Gate::Triage),
            &GateDeciders {
                decides: Deciding::Fallback,
                shadow: Some(ShadowSettings {
                    model: SystemOneModel::Clef,
                    estimate: Cost(14_000),
                }),
            }
        );
        assert_eq!(
            deciders.of(Gate::Plan).shadow.map(|shadow| shadow.model),
            Some(SystemOneModel::ClefFlash)
        );
        assert_eq!(deciders.of(Gate::PrReview), &GateDeciders::default());
        assert_eq!(deciders.shadow_estimate(), Cost(14_000));
    }

    #[test]
    fn clef_cannot_decide_a_gate_before_issue_50() {
        for model in ["clef", "clef-flash"] {
            let error = serde_json::from_value::<Deciders>(json!({"triage": {"decides": model}}))
                .expect_err("a Clef model should not decide a gate");

            assert!(
                error.to_string().contains(&format!(
                    "{model} cannot decide a gate: Clef stays a candidate until issue #50 \
                     calibrates it"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn the_deciders_refuse_an_unknown_decider_model_or_field() {
        for deciders in [
            json!({"triage": {"decides": "jev"}}),
            json!({"triage": {"shadow": {"model": "clef-omni", "estimate": 1}}}),
            json!({"triage": {"shadow": {"model": "clef"}}}),
            json!({"triage": {"shadow": {"model": "clef", "estimate": 1, "gateway": "krixis"}}}),
            json!({"review": {}}),
        ] {
            assert!(
                serde_json::from_value::<Deciders>(deciders.clone()).is_err(),
                "{deciders} should be refused"
            );
        }
    }
}
