// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The rubrics of the decision gates, as the build compiled them: section 7 of the specification,
//! "Rubrics", and section 11, "Rust as Wasm in a Worker" (issue #21).
//!
//! `rubrics/<gate>.yaml` is the source of each rubric. `krixis-rubrics`, a native tool, validates it
//! and writes `rubrics/<gate>.json` next to it; a test of that tool fails when the JSON is not the
//! compiled YAML. This module embeds the JSON and reads it with `serde_json`: no YAML parser reaches
//! a Wasm crate.

use alloc::vec::Vec;

use krixis_core::gate::Gate;
use krixis_decider::Rubric;
use serde_json::error::Category;

use crate::error::GateError;
use crate::rubric::check_rubric;

/// The compiled rubric of the triage gate.
const TRIAGE: &str = include_str!("../../../rubrics/triage.json");
/// The compiled rubric of the plan gate.
const PLAN: &str = include_str!("../../../rubrics/plan.json");
/// The compiled rubric of the tool watchdog.
const TOOL_WATCHDOG: &str = include_str!("../../../rubrics/tool_watchdog.json");
/// The compiled rubric of the pull request review gate.
const PR_REVIEW: &str = include_str!("../../../rubrics/pr_review.json");

/// A compiled rubric that cannot serve its gate.
///
/// The build checks every rubric before it writes its JSON, so this error means that the JSON was
/// changed by hand, or that the rules of the gates changed since the build: the gate must not
/// decide on it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CompiledRubricError {
    /// The JSON does not decode into a rubric. The error keeps the kind, line and column of the
    /// decoder, never its message.
    #[error(
        "the compiled rubric of the {gate:?} gate does not decode: {kind} error at line {line}, \
         column {column}"
    )]
    Decode {
        /// The gate of the rubric.
        gate: Gate,
        /// The kind of the error: `syntax`, `data`, `eof` or `io`.
        kind: &'static str,
        /// The line of the error, from 1.
        line: usize,
        /// The column of the error, from 1.
        column: usize,
    },
    /// The rubric breaks a rule of section 7, "Rubrics".
    #[error("the compiled rubric of the {gate:?} gate is invalid: {errors:?}")]
    Invalid {
        /// The gate of the rubric.
        gate: Gate,
        /// Every rule that the rubric breaks.
        errors: Vec<GateError>,
    },
}

/// The compiled JSON of the rubric of `gate`, as the build wrote it.
#[must_use]
pub const fn compiled_json(gate: Gate) -> &'static str {
    match gate {
        Gate::Triage => TRIAGE,
        Gate::Plan => PLAN,
        Gate::ToolWatchdog => TOOL_WATCHDOG,
        Gate::PrReview => PR_REVIEW,
    }
}

/// The rubric of `gate`, as the build compiled it from `rubrics/<gate>.yaml`, once it passes the
/// rubric checks of the gate again ([`check_rubric`]).
///
/// # Errors
///
/// Returns a [`CompiledRubricError`] when the JSON does not decode, or the rubric breaks a rule of
/// section 7, "Rubrics".
pub fn compiled_rubric(gate: Gate) -> Result<Rubric, CompiledRubricError> {
    let rubric: Rubric =
        serde_json::from_str(compiled_json(gate)).map_err(|error| CompiledRubricError::Decode {
            gate,
            kind: match error.classify() {
                Category::Io => "io",
                Category::Syntax => "syntax",
                Category::Data => "data",
                Category::Eof => "eof",
            },
            line: error.line(),
            column: error.column(),
        })?;
    let errors = check_rubric(gate, &rubric);
    if errors.is_empty() {
        Ok(rubric)
    } else {
        Err(CompiledRubricError::Invalid { gate, errors })
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::Gate;
    use similar_asserts::assert_eq;

    use super::{compiled_json, compiled_rubric};
    use crate::rubric_id;

    const GATES: [Gate; 4] = [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview];

    #[test]
    fn every_gate_loads_its_compiled_rubric() {
        for gate in GATES {
            let rubric = compiled_rubric(gate)
                .unwrap_or_else(|error| panic!("the rubric of {gate:?} should load: {error}"));

            assert_eq!(rubric.gate, gate, "the rubric should belong to its gate");
            assert_eq!(rubric.version.get(), 1, "every rubric starts at version 1");
        }
    }

    #[test]
    fn the_rubrics_hold_the_questions_of_the_decision_tables() {
        let ids = |gate| {
            compiled_rubric(gate)
                .expect("the rubric should load")
                .questions
                .into_iter()
                .map(|question| question.id.as_str().to_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(ids(Gate::Triage), ["TRIAGE-01", "TRIAGE-02", "TRIAGE-03"]);
        assert_eq!(ids(Gate::Plan), ["PLAN-01", "PLAN-02"]);
        assert_eq!(ids(Gate::ToolWatchdog), ["WATCH-01"]);
        assert_eq!(ids(Gate::PrReview), ["REVIEW-01", "SEC-01", "FIX-01"]);
    }

    #[test]
    fn only_the_plan_rubric_has_the_pass_mark_of_the_specification() {
        for gate in GATES {
            let rubric = compiled_rubric(gate).expect("the rubric should load");

            let expected = (gate == Gate::Plan).then_some(85);
            assert_eq!(rubric.pass_mark, expected, "the pass mark of {gate:?}");
        }
    }

    #[test]
    fn each_json_names_its_gate() {
        for gate in GATES {
            let json: serde_json::Value =
                serde_json::from_str(compiled_json(gate)).expect("the JSON should parse");

            assert_eq!(
                json["gate"].as_str(),
                Some(rubric_id(gate)),
                "the JSON of {gate:?} should name its gate"
            );
        }
    }
}
