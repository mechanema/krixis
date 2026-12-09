// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The decision record: the stored result of a decision gate, `decision_record.json` in section 8
//! of the specification.
//!
//! `krixis-decider` returns the answers of a Decision Model, as its `ModelAnswers`, before any
//! policy. `krixis-policy` turns them into a [`Verdict`], and the run's Durable Object passes the
//! record to the run state machine with [`Event::DecisionMade`].
//!
//! The decider and the record share the types of this module: the [`ProviderRef`] that answers,
//! the [`RubricVersion`], the [`QuestionKind`] of each question with its [`MinScore`], and each
//! [`Answer`] with its [`Score`].
//!
//! The record serializes with the fields of section 8. The `gate` field names the gate, and the
//! shape of the `verdict` field follows it, so a record cannot hold the verdict of another gate:
//!
//! ```json
//! { "gate": "triage", "verdict": { "outcome": "clarify", "security_mark": true } }
//! { "gate": "plan", "verdict": "revise" }
//! ```
//!
//! [`Event::DecisionMade`]: crate::run::Event::DecisionMade

use core::fmt;
use core::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::gate::{Gate, PlanOutcome, PrReviewOutcome, TriageOutcome, WatchdogOutcome};
use crate::id::RunId;
use crate::units::Timestamp;

/// The error returned when a value is outside the range of a [`Score`], a [`MinScore`] or a
/// [`RubricVersion`].
#[derive(Debug, Clone, Copy, PartialEq, Error)]
pub enum RangeError {
    /// The value is not a [`Score`]: a number from 1 to 5.
    #[error("score {0} is not a number from 1 to 5")]
    Score(f64),
    /// The value is not a [`MinScore`]: an integer from 1 to 5.
    #[error("minimum score {0} is outside 1 to 5")]
    MinScore(u8),
    /// The value is not a [`RubricVersion`]: it is zero.
    #[error("the rubric version must be a positive integer")]
    RubricVersion,
}

/// The stored result of a decision gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecord {
    /// The run identifier.
    pub run_id: RunId,
    /// The position of the record in the run.
    pub seq: u64,
    /// The rubric that the Decision Model answered.
    pub rubric: RubricRef,
    /// The Decision Model that answered.
    pub provider: ProviderRef,
    /// The hash of the canonical JSON of the rubric, the provider, the model and the context.
    pub cache_key: String,
    /// The answer to each question of the rubric.
    pub answers: Vec<AnswerRecord>,
    /// The gate and its verdict, serialized as the `gate` and `verdict` fields.
    #[serde(flatten)]
    pub verdict: Verdict,
    /// The hash of the previous record of the run's audit trail, or `None` in the first record
    /// (issue #17). The loop sets it when it chains the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
    /// When the decision was made. The run's Durable Object passes the time in.
    pub decided_at: Timestamp,
}

impl DecisionRecord {
    /// The decision gate of the record.
    #[must_use]
    pub const fn gate(&self) -> Gate {
        self.verdict.gate()
    }
}

/// The rubric of a decision record: its id and its version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RubricRef {
    /// The rubric id.
    pub id: String,
    /// The rubric version.
    pub version: RubricVersion,
}

/// The version of a rubric: a positive integer, raised on every change to a question.
///
/// Thresholds are calibrated per provider, model and rubric version. It serializes as a JSON
/// number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RubricVersion(NonZeroU32);

impl RubricVersion {
    /// Wraps `version`.
    #[must_use]
    pub const fn new(version: NonZeroU32) -> Self {
        Self(version)
    }

    /// The version as an integer.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<u32> for RubricVersion {
    type Error = RangeError;

    fn try_from(version: u32) -> Result<Self, Self::Error> {
        NonZeroU32::new(version)
            .map(Self)
            .ok_or(RangeError::RubricVersion)
    }
}

impl From<RubricVersion> for u32 {
    fn from(version: RubricVersion) -> Self {
        version.get()
    }
}

impl fmt::Display for RubricVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The Decision Model that answers: provider, model name and model version.
///
/// The three fields go into the decision cache key, and thresholds are calibrated per provider,
/// model and rubric version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderRef {
    /// The Decision Model provider, such as `mock`.
    pub name: String,
    /// The model name.
    pub model: String,
    /// The model version.
    pub model_version: String,
}

impl ProviderRef {
    /// Creates a provider from its name, its model name and its model version.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        model: impl Into<String>,
        model_version: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            model: model.into(),
            model_version: model_version.into(),
        }
    }
}

/// The answer to one question of a rubric, with what the rubric expects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnswerRecord {
    /// The question id, such as `PLAN-01`.
    pub id: String,
    /// The kind of the question and the answer that meets it, serialized as the `kind` field and
    /// the `expected` or `min_score` field.
    #[serde(flatten)]
    pub kind: QuestionKind,
    /// Whether the question follows the blocking rows of its gate's decision table.
    pub blocking: bool,
    /// The answer, or `None` when the Decision Model gave no readable answer.
    pub answer: Option<Answer>,
    /// The confidence of the answer, from 0 to 1, or `None` when it is missing or not a number.
    pub confidence: Option<f64>,
    /// The confidence band of the answer. An unreadable answer is in the low band.
    pub band: Band,
}

/// The kind of a question, and the answer that meets it.
///
/// It serializes as the `kind` field, with the `expected` field for a predicate and the
/// `min_score` field for a score, as in a rubric (section 7 of the specification, "Rubrics").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionKind {
    /// A question answered `true` or `false`.
    Predicate {
        /// The answer that meets the question.
        expected: bool,
    },
    /// A question answered with a score from 1 to 5.
    Score {
        /// The lowest score that meets the question.
        min_score: MinScore,
    },
}

/// The lowest score that meets a score question: an integer from 1 to 5.
///
/// It serializes as a JSON number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct MinScore(u8);

impl MinScore {
    /// The minimum score as an integer.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for MinScore {
    type Error = RangeError;

    fn try_from(score: u8) -> Result<Self, Self::Error> {
        if (1..=5).contains(&score) {
            Ok(Self(score))
        } else {
            Err(RangeError::MinScore(score))
        }
    }
}

impl From<MinScore> for u8 {
    fn from(score: MinScore) -> Self {
        score.0
    }
}

/// One answer of a Decision Model. It serializes as a JSON boolean or number.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    /// The answer to a predicate.
    Predicate(bool),
    /// The answer to a score question.
    Score(Score),
}

impl Answer {
    /// The answer that meets a question of `kind`: the expected answer of a predicate, the minimum
    /// score of a score question.
    #[must_use]
    pub fn meeting(kind: QuestionKind) -> Self {
        match kind {
            QuestionKind::Predicate { expected } => Self::Predicate(expected),
            QuestionKind::Score { min_score } => Self::Score(Score::from(min_score)),
        }
    }

    /// Whether the answer is of the kind of a question of `kind`: a predicate answer for a
    /// predicate, a score for a score question. An answer of the wrong kind is unreadable.
    #[must_use]
    pub const fn is_kind_of(self, kind: QuestionKind) -> bool {
        matches!(
            (self, kind),
            (Self::Predicate(_), QuestionKind::Predicate { .. })
                | (Self::Score(_), QuestionKind::Score { .. })
        )
    }
}

/// A score answer: a number from 1 to 5. Fractions are allowed.
///
/// It serializes as a JSON number. It derives neither [`Eq`] nor [`Hash`], since it holds an
/// [`f64`].
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Score(f64);

impl Score {
    /// The score as a number.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Score {
    type Error = RangeError;

    fn try_from(score: f64) -> Result<Self, Self::Error> {
        if (1.0..=5.0).contains(&score) {
            Ok(Self(score))
        } else {
            Err(RangeError::Score(score))
        }
    }
}

impl From<MinScore> for Score {
    fn from(score: MinScore) -> Self {
        Self(f64::from(score.get()))
    }
}

impl From<Score> for f64 {
    fn from(score: Score) -> Self {
        score.0
    }
}

/// The confidence band of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Band {
    /// The confidence is at or above the high threshold.
    Confident,
    /// The confidence is at or above the low threshold, and below the high threshold.
    Uncertain,
    /// The confidence is below the low threshold, or the answer is unreadable.
    Low,
}

/// The verdict of a decision gate: the outcome, and what the gate records next to it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "gate", content = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// The verdict of the triage gate.
    Triage(TriageVerdict),
    /// The outcome of the plan gate.
    Plan(PlanOutcome),
    /// The outcome of the tool watchdog.
    ToolWatchdog(WatchdogOutcome),
    /// The verdict of the pull request review gate.
    PrReview(PrReviewVerdict),
}

impl Verdict {
    /// The decision gate of the verdict.
    #[must_use]
    pub const fn gate(&self) -> Gate {
        match self {
            Self::Triage(_) => Gate::Triage,
            Self::Plan(_) => Gate::Plan,
            Self::ToolWatchdog(_) => Gate::ToolWatchdog,
            Self::PrReview(_) => Gate::PrReview,
        }
    }
}

/// The verdict of the triage gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TriageVerdict {
    /// The outcome of the gate.
    pub outcome: TriageOutcome,
    /// Set when `TRIAGE-01` is not confidently `false`. It caps the pull request review gate at a
    /// draft.
    pub security_mark: bool,
}

/// The verdict of the pull request review gate.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrReviewVerdict {
    /// The outcome of the gate.
    pub outcome: PrReviewOutcome,
    /// The questions that a confident or uncertain answer does not meet. The pull request
    /// description lists them.
    #[serde(default)]
    pub highlighted: Vec<String>,
    /// The questions whose answer is in the low band. The pull request description lists them.
    #[serde(default)]
    pub unchecked: Vec<String>,
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeSet;

    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{
        Answer, AnswerRecord, Band, DecisionRecord, MinScore, PrReviewVerdict, ProviderRef,
        QuestionKind, RangeError, RubricRef, RubricVersion, Score, TriageVerdict, Verdict,
    };
    use crate::gate::{Gate, PlanOutcome, PrReviewOutcome, TriageOutcome, WatchdogOutcome};
    use crate::id::RunId;
    use crate::units::Timestamp;

    /// The specification, whose section 8 holds the field table of `decision_record.json`.
    const SPECIFICATION: &str = include_str!("../../../docs/specification.md");

    fn score(value: f64) -> Score {
        Score::try_from(value).expect("the value should be a score")
    }

    fn min_score(value: u8) -> MinScore {
        MinScore::try_from(value).expect("the value should be a minimum score")
    }

    fn record(verdict: Verdict) -> DecisionRecord {
        DecisionRecord {
            run_id: RunId::new("krixis-test").expect("the run id should be valid"),
            seq: 3,
            rubric: RubricRef {
                id: "plan".to_owned(),
                version: RubricVersion::try_from(1).expect("1 should be a rubric version"),
            },
            provider: ProviderRef::new("mock", "mock", "1"),
            cache_key: "c0ffee".to_owned(),
            answers: vec![
                AnswerRecord {
                    id: "PLAN-01".to_owned(),
                    kind: QuestionKind::Predicate { expected: true },
                    blocking: true,
                    answer: Some(Answer::Predicate(true)),
                    confidence: Some(0.95),
                    band: Band::Confident,
                },
                AnswerRecord {
                    id: "PLAN-13".to_owned(),
                    kind: QuestionKind::Score {
                        min_score: min_score(3),
                    },
                    blocking: false,
                    answer: Some(Answer::Score(score(2.6))),
                    confidence: Some(0.95),
                    band: Band::Confident,
                },
                AnswerRecord {
                    id: "PLAN-02".to_owned(),
                    kind: QuestionKind::Predicate { expected: true },
                    blocking: true,
                    answer: None,
                    confidence: None,
                    band: Band::Low,
                },
            ],
            verdict,
            prev_hash: None,
            decided_at: Timestamp(1_000),
        }
    }

    /// The fields that the table of `decision_record.json`, in section 8 of the specification,
    /// lists: the first cell of each row, with its backticks taken off.
    fn section_8_fields() -> BTreeSet<String> {
        SPECIFICATION
            .lines()
            .skip_while(|line| *line != "### `decision_record.json`")
            .skip(1)
            .skip_while(|line| !line.starts_with('|'))
            .take_while(|line| line.starts_with('|'))
            // The header row and the separator row name no field.
            .skip(2)
            .filter_map(|row| row.split('|').nth(1))
            .map(|cell| cell.trim().trim_matches('`').to_owned())
            .collect()
    }

    #[test]
    fn a_stored_record_has_the_fields_of_section_8_and_round_trips() {
        let mut original = record(Verdict::Plan(PlanOutcome::Revise));
        original.prev_hash = Some("f00d".to_owned());

        let json = serde_json::to_value(&original).expect("a decision record should serialize");

        let fields: BTreeSet<String> = json
            .as_object()
            .expect("a decision record should serialize as a JSON object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            fields,
            section_8_fields(),
            "the top-level fields should be the rows of the table of section 8"
        );
        assert_eq!(json["rubric"], json!({"id": "plan", "version": 1}));
        assert_eq!(
            json["provider"],
            json!({"name": "mock", "model": "mock", "model_version": "1"})
        );
        assert_eq!(
            json["answers"][0],
            json!({"id": "PLAN-01", "kind": "predicate", "expected": true, "blocking": true,
                   "answer": true, "confidence": 0.95, "band": "confident"})
        );
        assert_eq!(
            json["answers"][1],
            json!({"id": "PLAN-13", "kind": "score", "min_score": 3, "blocking": false,
                   "answer": 2.6, "confidence": 0.95, "band": "confident"})
        );
        let back: DecisionRecord =
            serde_json::from_value(json).expect("a decision record should deserialize");
        assert_eq!(back, original);
    }

    #[test]
    fn a_record_has_the_gate_and_verdict_fields_of_section_8() {
        let json = serde_json::to_value(record(Verdict::Plan(PlanOutcome::Revise)))
            .expect("a decision record should serialize");
        assert_eq!(json["gate"], "plan");
        assert_eq!(json["verdict"], "revise");
        assert_eq!(json["answers"][0]["kind"], "predicate");
        assert_eq!(json["answers"][0]["expected"], true);
        assert_eq!(json["answers"][1]["min_score"], 3);
        assert_eq!(json["answers"][1]["answer"], 2.6);
        assert!(
            json["answers"][2]["answer"].is_null(),
            "a missing answer should be null"
        );
        assert!(
            json.get("prev_hash").is_none(),
            "an unset prev_hash should be left out"
        );
    }

    #[test]
    fn every_verdict_round_trips_through_json() {
        let verdicts = [
            Verdict::Triage(TriageVerdict {
                outcome: TriageOutcome::Clarify,
                security_mark: true,
            }),
            Verdict::Plan(PlanOutcome::Pass),
            Verdict::ToolWatchdog(WatchdogOutcome::Deny),
            Verdict::PrReview(PrReviewVerdict {
                outcome: PrReviewOutcome::Draft,
                highlighted: vec!["QUAL-01".to_owned()],
                unchecked: vec![],
            }),
        ];
        for verdict in verdicts {
            let original = record(verdict);
            let json =
                serde_json::to_string(&original).expect("a decision record should serialize");
            let back: DecisionRecord =
                serde_json::from_str(&json).expect("a decision record should deserialize");
            assert_eq!(back, original);
        }
    }

    #[test]
    fn the_gate_comes_from_the_verdict() {
        assert_eq!(record(Verdict::Plan(PlanOutcome::Pass)).gate(), Gate::Plan);
    }

    #[test]
    fn a_verdict_of_the_wrong_shape_for_its_gate_does_not_deserialize() {
        let mut json = serde_json::to_value(record(Verdict::Plan(PlanOutcome::Pass)))
            .expect("a decision record should serialize");
        json["gate"] = "triage".into();
        let parsed: Result<DecisionRecord, _> = serde_json::from_value(json);
        assert!(
            parsed.is_err(),
            "a plan outcome should not read as a triage verdict"
        );
    }

    #[test]
    fn a_record_with_a_value_out_of_range_does_not_deserialize() {
        let json = serde_json::to_value(record(Verdict::Plan(PlanOutcome::Pass)))
            .expect("a decision record should serialize");
        let mut score_of_seven = json.clone();
        score_of_seven["answers"][1]["answer"] = 7.into();
        let mut min_score_of_zero = json.clone();
        min_score_of_zero["answers"][1]["min_score"] = 0.into();
        let mut version_zero = json;
        version_zero["rubric"]["version"] = 0.into();

        for (name, json) in [
            ("a score of 7", score_of_seven),
            ("a minimum score of 0", min_score_of_zero),
            ("a rubric version of 0", version_zero),
        ] {
            assert!(
                serde_json::from_value::<DecisionRecord>(json).is_err(),
                "a record with {name} should not deserialize"
            );
        }
    }

    #[test]
    fn scores_are_numbers_from_one_to_five_with_fractions() {
        for value in [1.0, 2.6, 5.0] {
            assert_eq!(Score::try_from(value).map(Score::get), Ok(value));
        }
        assert_eq!(Score::try_from(5.01), Err(RangeError::Score(5.01)));
        for value in [0.99, f64::NAN, f64::INFINITY] {
            assert!(
                Score::try_from(value).is_err(),
                "{value} should not be a score"
            );
        }
    }

    #[test]
    fn minimum_scores_are_integers_from_one_to_five() {
        for value in 1..=5 {
            assert_eq!(MinScore::try_from(value).map(MinScore::get), Ok(value));
        }
        assert_eq!(MinScore::try_from(0), Err(RangeError::MinScore(0)));
        assert_eq!(MinScore::try_from(6), Err(RangeError::MinScore(6)));
    }

    #[test]
    fn rubric_versions_are_positive_integers() {
        assert_eq!(RubricVersion::try_from(3).map(RubricVersion::get), Ok(3));
        assert_eq!(RubricVersion::try_from(0), Err(RangeError::RubricVersion));
        assert_eq!(
            RubricVersion::try_from(12).map(|version| version.to_string()),
            Ok("12".to_owned())
        );
    }

    #[test]
    fn the_meeting_answer_is_the_expected_answer_or_the_minimum_score() {
        assert_eq!(
            Answer::meeting(QuestionKind::Predicate { expected: false }),
            Answer::Predicate(false)
        );
        assert_eq!(
            Answer::meeting(QuestionKind::Score {
                min_score: min_score(3)
            }),
            Answer::Score(score(3.0))
        );
    }

    #[test]
    fn an_answer_is_of_the_kind_of_its_question() {
        let predicate = QuestionKind::Predicate { expected: true };
        let score_question = QuestionKind::Score {
            min_score: min_score(3),
        };

        assert!(
            Answer::Predicate(false).is_kind_of(predicate),
            "a predicate answer should be of the kind of a predicate"
        );
        assert!(
            Answer::Score(score(4.0)).is_kind_of(score_question),
            "a score should be of the kind of a score question"
        );
        assert!(
            !Answer::Score(score(4.0)).is_kind_of(predicate),
            "a score should not be of the kind of a predicate"
        );
        assert!(
            !Answer::Predicate(true).is_kind_of(score_question),
            "a predicate answer should not be of the kind of a score question"
        );
    }
}
