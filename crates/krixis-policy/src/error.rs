// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Why a decision gate fails closed.

use krixis_core::decision::RubricVersion;
use krixis_core::gate::Gate;
use krixis_decider::QuestionId;

/// An error that makes a decision gate fail closed: the gate adds a vote of its most severe
/// outcome, `escalate`, or `deny` at the tool watchdog.
///
/// A gate never returns it as an `Err`: it records it in the vote it casts, so that no caller can
/// forget to fail closed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GateError {
    /// The rubric belongs to another gate.
    #[error("the {gate:?} gate got the rubric of the {rubric:?} gate")]
    WrongGate {
        /// The gate that decides.
        gate: Gate,
        /// The gate of the rubric.
        rubric: Gate,
    },
    /// The answers are to another gate or another version of the rubric.
    #[error(
        "the answers are to the {gate:?} rubric at version {rubric_version}, not to the rubric"
    )]
    OtherRubric {
        /// The gate of the answers.
        gate: Gate,
        /// The rubric version of the answers.
        rubric_version: RubricVersion,
    },
    /// The answers hold a question that the rubric does not have. A decider drops the answers to
    /// such questions, so the answers are to another rubric.
    #[error("the answers hold question {0}, which the rubric does not have")]
    UnknownQuestion(QuestionId),
    /// An answer is to a question of another kind, expected answer, minimum score or blocking value
    /// than the question of the rubric.
    #[error("the answer to question {0} is to another question than the one of the rubric")]
    OtherQuestion(QuestionId),
    /// Two questions of the rubric share an id.
    #[error("two questions of the rubric have the id {0}")]
    DuplicateQuestion(QuestionId),
    /// No question of the rubric blocks: the gate would pass on answers that block nothing.
    #[error("no question of the rubric blocks")]
    NoBlockingQuestion,
    /// A question that the gate's decision table names is missing from the rubric.
    #[error("the rubric has no question {id}")]
    MissingQuestion {
        /// The id of the question.
        id: &'static str,
    },
    /// A question that the gate's decision table names has another kind, expected answer or
    /// blocking value in the rubric than in the table.
    #[error("question {id} differs from its decision table in kind, expected answer or blocking")]
    QuestionMismatch {
        /// The id of the question.
        id: &'static str,
    },
    /// The rubric holds `SCOPE-02`, which the final diff gate computes, not a Decision Model.
    #[error("the rubric holds SCOPE-02, which the final diff gate computes")]
    ScopeQuestion,
    /// The plan rubric has no pass mark, or one outside 1 to 100.
    #[error("the plan rubric has no pass mark from 1 to 100, it has {0:?}")]
    PassMark(Option<u8>),
    /// A rubric other than the plan rubric has a pass mark.
    #[error("only the plan rubric has a pass mark")]
    UnexpectedPassMark,
}
