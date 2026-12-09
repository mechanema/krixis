// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The questions that the decision tables name, and the checks of a rubric and its answers before a
//! gate reads them: section 7 of the specification, "Decision Gates" and "Rubrics".

use alloc::vec::Vec;

use krixis_core::decision::QuestionKind;
use krixis_core::gate::Gate;
use krixis_decider::{ModelAnswers, Rubric};

use crate::error::GateError;

/// Is the intent a security change? Its rows set the security mark.
pub(crate) const TRIAGE_01: &str = "TRIAGE-01";
/// Is the change small enough for the light track?
pub(crate) const TRIAGE_02: &str = "TRIAGE-02";
/// Can the Coder fix every failed item without a new plan? The remediation choice.
pub(crate) const FIX_01: &str = "FIX-01";
/// Whether every changed file is in `allowed_paths`: the final diff gate computes it, so no rubric
/// holds it.
const SCOPE_02: &str = "SCOPE-02";

/// A question that a decision table names, as the table gives it.
struct Named {
    id: &'static str,
    kind: QuestionKind,
    blocking: bool,
    /// Whether the rubric must hold the question. `SEC-01` is optional.
    required: bool,
}

impl Named {
    const fn predicate(id: &'static str, expected: bool, blocking: bool) -> Self {
        Self {
            id,
            kind: QuestionKind::Predicate { expected },
            blocking,
            required: true,
        }
    }

    const fn optional(self) -> Self {
        Self {
            required: false,
            ..self
        }
    }
}

const TRIAGE: [Named; 3] = [
    Named::predicate(TRIAGE_01, false, false),
    Named::predicate(TRIAGE_02, true, false),
    Named::predicate("TRIAGE-03", true, true),
];

const PLAN: [Named; 2] = [
    Named::predicate("PLAN-01", true, true),
    Named::predicate("PLAN-02", true, true),
];

const TOOL_WATCHDOG: [Named; 1] = [Named::predicate("WATCH-01", true, true)];

const PR_REVIEW: [Named; 3] = [
    Named::predicate("REVIEW-01", true, true),
    // A second layer only, behind the secret scan of the hard gates.
    Named::predicate("SEC-01", false, true).optional(),
    Named::predicate(FIX_01, true, false),
];

/// The questions that the decision table of `gate` names.
const fn named(gate: Gate) -> &'static [Named] {
    match gate {
        Gate::Triage => &TRIAGE,
        Gate::Plan => &PLAN,
        Gate::ToolWatchdog => &TOOL_WATCHDOG,
        Gate::PrReview => &PR_REVIEW,
    }
}

/// The id of the rubric of `gate`, for the `rubric` field of a decision record.
///
/// The rubric format of section 7 has no id field, and there is one rubric per decision gate: the
/// id is the name of the gate, as the `gate` field of a rubric spells it.
#[must_use]
pub const fn rubric_id(gate: Gate) -> &'static str {
    match gate {
        Gate::Triage => "triage",
        Gate::Plan => "plan",
        Gate::ToolWatchdog => "tool_watchdog",
        Gate::PrReview => "pr_review",
    }
}

/// Every error of `rubric` as the rubric of `gate`, whatever the answers: the whole-rubric rules of
/// section 7 of the specification, "Rubrics".
///
/// The build runs it on each rubric before it compiles it to JSON (`krixis-rubrics`), the loader of
/// the compiled rubrics runs it again ([`compiled_rubric`](crate::compiled_rubric)), and each gate
/// runs it on the rubric it gets: a rubric with an error never decides, its gate fails closed. An
/// empty list means the rubric is valid.
#[must_use]
pub fn check_rubric(gate: Gate, rubric: &Rubric) -> Vec<GateError> {
    let mut errors = Vec::new();
    if rubric.gate != gate {
        errors.push(GateError::WrongGate {
            gate,
            rubric: rubric.gate,
        });
    }
    errors.extend(rubric_errors(gate, rubric));
    errors
}

/// Every error that makes `gate` fail closed on `rubric` and `answers`.
pub(crate) fn check(gate: Gate, rubric: &Rubric, answers: &ModelAnswers) -> Vec<GateError> {
    let mut errors = Vec::new();
    if rubric.gate != gate {
        errors.push(GateError::WrongGate {
            gate,
            rubric: rubric.gate,
        });
    }
    if answers.gate != rubric.gate || answers.rubric_version != rubric.version {
        errors.push(GateError::OtherRubric {
            gate: answers.gate,
            rubric_version: answers.rubric_version,
        });
    }
    for record in &answers.answers {
        match rubric
            .questions
            .iter()
            .find(|question| question.id == record.question)
        {
            None => errors.push(GateError::UnknownQuestion(record.question.clone())),
            Some(question)
                if question.kind != record.kind || question.blocking != record.blocking =>
            {
                errors.push(GateError::OtherQuestion(record.question.clone()));
            }
            Some(_) => {}
        }
    }
    errors.extend(rubric_errors(gate, rubric));
    errors
}

/// The errors of the questions and the pass mark of `rubric`, for `gate`.
fn rubric_errors(gate: Gate, rubric: &Rubric) -> Vec<GateError> {
    let mut errors = Vec::new();
    for (index, question) in rubric.questions.iter().enumerate() {
        let mut earlier = rubric.questions.iter().take(index);
        if earlier.any(|other| other.id == question.id) {
            errors.push(GateError::DuplicateQuestion(question.id.clone()));
        }
        if question.id.as_str() == SCOPE_02 {
            errors.push(GateError::ScopeQuestion);
        }
    }
    if !rubric.questions.iter().any(|question| question.blocking) {
        errors.push(GateError::NoBlockingQuestion);
    }
    for named in named(gate) {
        match rubric
            .questions
            .iter()
            .find(|question| question.id.as_str() == named.id)
        {
            Some(question)
                if question.kind != named.kind || question.blocking != named.blocking =>
            {
                errors.push(GateError::QuestionMismatch { id: named.id });
            }
            None if named.required => errors.push(GateError::MissingQuestion { id: named.id }),
            Some(_) | None => {}
        }
    }
    match (gate, rubric.pass_mark) {
        (Gate::Plan, Some(1..=100))
        | (Gate::Triage | Gate::ToolWatchdog | Gate::PrReview, None) => {}
        (Gate::Plan, pass_mark) => errors.push(GateError::PassMark(pass_mark)),
        (Gate::Triage | Gate::ToolWatchdog | Gate::PrReview, Some(_)) => {
            errors.push(GateError::UnexpectedPassMark);
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::Gate;
    use similar_asserts::assert_eq;

    use super::rubric_id;

    #[test]
    fn the_rubric_id_is_the_name_of_the_gate_as_it_serializes() {
        for gate in [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview] {
            let name = serde_json::to_value(gate).expect("a gate should serialize");
            assert_eq!(
                name.as_str(),
                Some(rubric_id(gate)),
                "the rubric id of {gate:?} should be its serialized name"
            );
        }
    }
}
