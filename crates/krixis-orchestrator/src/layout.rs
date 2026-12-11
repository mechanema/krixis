// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The keys of the run artifacts and of the audit trail: section 8 of the specification, "R2
//! Layout".
//!
//! ```text
//! runs/<run_id>/
//!   intent.json
//!   plans/<attempt>.json
//!   questions/<seq>.json          the question of a `clarify` outcome, <seq> of its decision
//!   shadow/<seq>-<gate>.json      the answers of the shadow decider, <seq> of its decision (#95)
//!   patches/<iteration>.patch
//!   context/patch-<iteration>.patch   the patch of each `Coding` iteration
//!   context/output-<command>.txt      a tool output above the size threshold (#22)
//!   logs/<command>-<gate>.log         the whole log of a hard gate that failed (#22)
//! audit/<run_id>/
//!   decisions/<seq>-<gate>.json   the decision records
//!   transitions/<revision>.json   the transition records
//! ```
//!
//! Each key is written once and never overwritten. A run id holds only `[a-z0-9-]`, so every key
//! is safe in R2. The audit trail has its own prefix: a bucket lock holds `audit/` and not
//! `runs/` (issue #17).
//!
//! `<command>` is the id of the command that ran the tool call or the gate, unique in its run and
//! kept by a retry: a crash replay writes the same key, and never the key of another call. The id
//! that the model sees, and that `retrieve_context` reads, is the key relative to `runs/<run_id>/`:
//! a [`ContextRef`].

use krixis_agent::ContextRef;
use krixis_core::gate::Gate;
use krixis_core::id::RunId;

/// `runs/<run_id>/intent.json`.
#[must_use]
pub fn intent(run: &RunId) -> String {
    format!("runs/{run}/intent.json")
}

/// `runs/<run_id>/plans/<attempt>.json`.
#[must_use]
pub fn plan(run: &RunId, attempt: u32) -> String {
    format!("runs/{run}/plans/{attempt}.json")
}

/// The folder of the decision records in the trail of a run.
pub const DECISIONS: &str = "decisions/";

/// The folder of the transition records in the trail of a run.
pub const TRANSITIONS: &str = "transitions/";

/// `audit/<run_id>/`: the audit trail of a run.
#[must_use]
pub fn audit(run: &RunId) -> String {
    format!("audit/{run}/")
}

/// `audit/<run_id>/decisions/<seq>-<gate>.json`: a decision record.
#[must_use]
pub fn decision(run: &RunId, seq: u64, gate: Gate) -> String {
    format!("audit/{run}/{DECISIONS}{seq}-{}.json", gate_name(gate))
}

/// `audit/<run_id>/transitions/<revision>.json`: the transition record of a revision of the run.
#[must_use]
pub fn transition(run: &RunId, revision: u64) -> String {
    format!("audit/{run}/{TRANSITIONS}{revision}.json")
}

/// `runs/<run_id>/questions/<seq>.json`: the question of a `clarify` outcome, named by the `seq`
/// of the triage decision record that asked it.
#[must_use]
pub fn question(run: &RunId, seq: u64) -> String {
    format!("runs/{run}/questions/{seq}.json")
}

/// `runs/<run_id>/shadow/<seq>-<gate>.json`: the answers of the shadow decider of a gate (issue
/// #95), named by the `seq` of the decision record of the same attempt. Out of `audit/`: the
/// answers decide nothing, and stay out of the hash chain of the decision records.
#[must_use]
pub fn shadow(run: &RunId, seq: u64, gate: Gate) -> String {
    format!("runs/{run}/shadow/{seq}-{}.json", gate_name(gate))
}

/// `runs/<run_id>/patches/<iteration>.patch`: the final patch, stored in `Publishing`.
#[must_use]
pub fn patch(run: &RunId, iteration: u32) -> String {
    format!("runs/{run}/patches/{iteration}.patch")
}

/// `runs/<run_id>/context/patch-<iteration>.patch`: the patch of a `Coding` iteration, kept for the
/// Critic, the pull request review gate and `Publishing`.
#[must_use]
pub fn working_patch(run: &RunId, iteration: u32) -> String {
    format!("runs/{run}/context/patch-{iteration}.patch")
}

/// `runs/<run_id>/<id>`: a tool output or a hard gate log that the run stored outside the
/// conversation (issue #22). The key is built from the parsed parts of `reference` and from the run,
/// never from the text that the model sent.
#[must_use]
pub fn context(run: &RunId, reference: &ContextRef) -> String {
    format!("runs/{run}/{reference}")
}

/// The name of `gate` in a key, as it serializes.
const fn gate_name(gate: Gate) -> &'static str {
    match gate {
        Gate::Triage => "triage",
        Gate::Plan => "plan",
        Gate::ToolWatchdog => "tool_watchdog",
        Gate::PrReview => "pr_review",
    }
}

#[cfg(test)]
mod tests {
    use krixis_agent::ContextRef;
    use krixis_core::gate::{Gate, HardGate};
    use krixis_core::id::{CommandId, RunId};
    use similar_asserts::assert_eq;

    use super::{
        audit, context, decision, gate_name, intent, patch, shadow, transition, working_patch,
    };

    #[test]
    fn keys_follow_the_layout_of_section_8() {
        let run = RunId::new("krixis-abc").expect("the run id should be valid");

        assert_eq!(intent(&run), "runs/krixis-abc/intent.json");
        assert_eq!(audit(&run), "audit/krixis-abc/");
        assert_eq!(
            decision(&run, 3, Gate::ToolWatchdog),
            "audit/krixis-abc/decisions/3-tool_watchdog.json"
        );
        assert_eq!(transition(&run, 2), "audit/krixis-abc/transitions/2.json");
        assert_eq!(
            shadow(&run, 3, Gate::PrReview),
            "runs/krixis-abc/shadow/3-pr_review.json"
        );
        assert_eq!(patch(&run, 2), "runs/krixis-abc/patches/2.patch");
        assert_eq!(
            working_patch(&run, 2),
            "runs/krixis-abc/context/patch-2.patch"
        );
        assert_eq!(
            context(&run, &ContextRef::Output(CommandId(12))),
            "runs/krixis-abc/context/output-12.txt"
        );
        assert_eq!(
            context(
                &run,
                &ContextRef::GateLog {
                    command: CommandId(30),
                    gate: HardGate::Tests
                }
            ),
            "runs/krixis-abc/logs/30-tests.log"
        );
    }

    #[test]
    fn gate_names_are_their_serialized_names() {
        for gate in [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview] {
            let json = serde_json::to_string(&gate).expect("a gate should serialize");
            assert_eq!(json, format!("\"{}\"", gate_name(gate)));
        }
    }
}
