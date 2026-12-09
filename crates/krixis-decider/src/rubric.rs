// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The rubric of a decision gate, as the build compiles it to JSON (`docs/specification.md`,
//! section 7, "Rubrics").
//!
//! The gate, the version and the kind of each question are the types of `krixis-core`, which the
//! stored decision record also holds. These types only check what each field holds on its own. The
//! rules of a whole rubric, such as unique ids, the questions each gate needs and the pass mark,
//! are `krixis_policy::check_rubric`: the build runs them on `rubrics/<gate>.yaml` before it
//! writes its JSON (`krixis-rubrics`), and each gate runs them again on the rubric it gets (#21).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use krixis_core::decision::{QuestionKind, RubricVersion};
use krixis_core::gate::Gate;
use serde::{Deserialize, Serialize};

/// An error in one field of a rubric.
///
/// The version and the minimum score are types of `krixis-core`: a rubric of version zero, or with
/// a minimum score outside 1 to 5, does not deserialize.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RubricError {
    /// The question id is not upper-case letters, a hyphen and two digits.
    #[error("question id {0:?} is not upper-case letters, a hyphen and two digits")]
    InvalidQuestionId(String),
}

/// The id of a question: upper-case letters, a hyphen and two digits, such as `PLAN-01`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct QuestionId(String);

impl QuestionId {
    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is_valid(id: &str) -> bool {
        let Some((prefix, number)) = id.split_once('-') else {
            return false;
        };
        !prefix.is_empty()
            && prefix.bytes().all(|byte| byte.is_ascii_uppercase())
            && number.len() == 2
            && number.bytes().all(|byte| byte.is_ascii_digit())
    }
}

impl TryFrom<String> for QuestionId {
    type Error = RubricError;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&id) {
            Ok(Self(id))
        } else {
            Err(RubricError::InvalidQuestionId(id))
        }
    }
}

impl TryFrom<&str> for QuestionId {
    type Error = RubricError;

    fn try_from(id: &str) -> Result<Self, Self::Error> {
        Self::try_from(String::from(id))
    }
}

impl From<QuestionId> for String {
    fn from(id: QuestionId) -> Self {
        id.0
    }
}

impl fmt::Display for QuestionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One question of a rubric.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// The id of the question, unique in the rubric.
    pub id: QuestionId,
    /// The question that the Decision Model answers.
    pub text: String,
    /// The kind of the question, with the answer that meets it: the `kind` field, with `expected`
    /// for a predicate and `min_score` for a score.
    #[serde(flatten)]
    pub kind: QuestionKind,
    /// Whether the question follows the blocking rows of its gate's decision table.
    pub blocking: bool,
}

/// The versioned list of questions of one decision gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rubric {
    /// The gate that every question of the rubric belongs to.
    pub gate: Gate,
    /// The version of the rubric. Thresholds are calibrated per version.
    pub version: RubricVersion,
    /// Plan rubric only: the percent of questions met that passes the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_mark: Option<u8>,
    /// The questions, in the order the decider asks them.
    pub questions: Vec<Question>,
}

#[cfg(test)]
mod tests {
    use krixis_core::decision::{MinScore, QuestionKind};
    use krixis_core::gate::Gate;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{QuestionId, Rubric, RubricError};

    #[test]
    fn reads_a_compiled_rubric() {
        let compiled = json!({
            "gate": "plan",
            "version": 3,
            "pass_mark": 85,
            "questions": [
                {"id": "PLAN-01", "text": "Does the plan do what the intent asks?",
                 "kind": "predicate", "expected": true, "blocking": true},
                {"id": "PLAN-13", "text": "Is the plan easy to review?", "kind": "score",
                 "min_score": 3, "blocking": false}
            ]
        });

        let rubric: Rubric =
            serde_json::from_value(compiled.clone()).expect("rubric should deserialize");

        assert_eq!(rubric.gate, Gate::Plan);
        assert_eq!(rubric.version.get(), 3);
        assert_eq!(rubric.pass_mark, Some(85));
        assert_eq!(
            rubric.questions[0].kind,
            QuestionKind::Predicate { expected: true }
        );
        assert_eq!(
            rubric.questions[1].kind,
            QuestionKind::Score {
                min_score: MinScore::try_from(3).expect("3 should be a minimum score")
            }
        );
        assert_eq!(
            serde_json::to_value(&rubric).expect("rubric should serialize"),
            compiled,
            "a rubric should serialize back to its compiled JSON"
        );
    }

    #[test]
    fn gate_names_follow_the_specification() {
        let names = [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview]
            .map(|gate| serde_json::to_value(gate).expect("gate should serialize"));

        assert_eq!(
            names,
            [
                json!("triage"),
                json!("plan"),
                json!("tool_watchdog"),
                json!("pr_review")
            ]
        );
    }

    #[test]
    fn accepts_question_ids_of_the_specification() {
        for id in ["TRIAGE-01", "PLAN-20", "SEC-01", "WATCH-01", "A-00"] {
            assert!(
                QuestionId::try_from(id).is_ok(),
                "{id} should be a question id"
            );
        }
    }

    #[test]
    fn rejects_malformed_question_ids() {
        for id in [
            "",
            "PLAN",
            "PLAN-1",
            "PLAN-001",
            "plan-01",
            "-01",
            "PLAN-0A",
            "PL4N-01",
            "PLAN_01",
            "SCOPE-02-1",
        ] {
            assert_eq!(
                QuestionId::try_from(id),
                Err(RubricError::InvalidQuestionId(id.into())),
                "{id:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_a_zero_version_and_a_minimum_score_outside_one_to_five() {
        for (name, compiled) in [
            (
                "a version of 0",
                json!({"gate": "triage", "version": 0, "questions": []}),
            ),
            (
                "a minimum score of 6",
                json!({"gate": "plan", "version": 1, "pass_mark": 85, "questions": [
                    {"id": "PLAN-13", "text": "Is the plan easy to review?", "kind": "score",
                     "min_score": 6, "blocking": false}
                ]}),
            ),
        ] {
            assert!(
                serde_json::from_value::<Rubric>(compiled).is_err(),
                "a rubric with {name} should not deserialize"
            );
        }
    }
}
