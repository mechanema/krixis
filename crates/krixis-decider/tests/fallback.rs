// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Tests of the fallback decider on recorded replies, with no network.

use core::slice;
use std::cell::RefCell;
use std::collections::VecDeque;

use krixis_core::decision::{Answer, ProviderRef, Score};
use krixis_decider::{
    CacheKey, Confidence, Context, DecideError, Decider, FallbackDecider, Generation,
    GenerationRequest, ModelAnswers, Response, Rubric, Transport, TransportError, UnreadableReason,
};
use serde_json::json;
use similar_asserts::assert_eq;

/// A transport that replays recorded replies, and keeps the requests it got.
struct Recorded {
    replies: RefCell<VecDeque<Result<Generation, TransportError>>>,
    requests: RefCell<Vec<GenerationRequest>>,
}

impl Recorded {
    fn new(replies: impl IntoIterator<Item = Result<Generation, TransportError>>) -> Self {
        Self {
            replies: RefCell::new(replies.into_iter().collect()),
            requests: RefCell::new(Vec::new()),
        }
    }

    fn text(reply: &str) -> Self {
        Self::new([Ok(Generation::Text(String::from(reply)))])
    }
}

impl Transport for Recorded {
    async fn generate(&self, request: &GenerationRequest) -> Result<Generation, TransportError> {
        self.requests.borrow_mut().push(request.clone());
        self.replies
            .borrow_mut()
            .pop_front()
            .expect("transport should have a recorded reply left")
    }
}

/// A plan rubric in the shape of `docs/specification.md`, section 7, "Plan Gate".
fn plan_rubric() -> Rubric {
    let predicate = |id: &str, blocking: bool| {
        json!({"id": id, "text": format!("Does the plan meet {id}?"), "kind": "predicate",
               "expected": true, "blocking": blocking})
    };
    let score = |id: &str| {
        json!({"id": id, "text": format!("How well does the plan meet {id}?"), "kind": "score",
               "min_score": 3, "blocking": false})
    };
    serde_json::from_value(json!({
        "gate": "plan",
        "version": 4,
        "pass_mark": 85,
        "questions": [
            predicate("PLAN-01", true),
            predicate("PLAN-02", true),
            predicate("PLAN-03", false),
            predicate("PLAN-04", false),
            predicate("PLAN-05", false),
            predicate("PLAN-06", false),
            predicate("PLAN-07", false),
            score("PLAN-13"),
            score("PLAN-14"),
        ]
    }))
    .expect("plan rubric should deserialize")
}

fn provider() -> ProviderRef {
    ProviderRef::new("fallback", "model-a", "2026-11-01")
}

fn context() -> Context {
    Context::new()
        .with_section("intent", "Add a --verbose flag to the command-line tool.")
        .with_section(
            "plan",
            "1. Parse --verbose in src/main.rs. 2. Add a test in tests/cli.rs.",
        )
}

fn decider(transport: Recorded) -> FallbackDecider<Recorded> {
    FallbackDecider::new(provider(), transport)
}

fn decide(decider: &FallbackDecider<Recorded>) -> Result<ModelAnswers, DecideError> {
    pollster::block_on(decider.decide(&plan_rubric(), &context()))
}

fn answered(answer: Answer, value: f64) -> Response {
    Response::Answered {
        answer,
        confidence: Confidence::try_from(value).expect("value should be a confidence"),
    }
}

fn score(value: f64) -> Answer {
    Answer::Score(Score::try_from(value).expect("value should be a score"))
}

fn responses(answers: &ModelAnswers) -> Vec<(&str, Response)> {
    answers
        .answers
        .iter()
        .map(|answer| (answer.question.as_str(), answer.response))
        .collect()
}

#[test]
fn reads_a_reply_that_follows_the_schema() {
    let reply = r#"{
        "PLAN-01": {"answer": "yes", "confidence": 0.95},
        "PLAN-02": {"answer": "yes", "confidence": 0.91},
        "PLAN-03": {"answer": "no", "confidence": 0.95},
        "PLAN-04": {"answer": "no", "confidence": 0.95},
        "PLAN-05": {"answer": "yes", "confidence": 0.8},
        "PLAN-06": {"answer": "yes", "confidence": 1},
        "PLAN-07": {"answer": "yes", "confidence": 0},
        "PLAN-13": {"answer": "2", "confidence": 0.95},
        "PLAN-14": {"answer": "5", "confidence": 0.9}
    }"#;

    let result = decide(&decider(Recorded::text(reply)));

    let answers = result.expect("decision should succeed");
    assert_eq!(
        responses(&answers),
        [
            ("PLAN-01", answered(Answer::Predicate(true), 0.95)),
            ("PLAN-02", answered(Answer::Predicate(true), 0.91)),
            ("PLAN-03", answered(Answer::Predicate(false), 0.95)),
            ("PLAN-04", answered(Answer::Predicate(false), 0.95)),
            ("PLAN-05", answered(Answer::Predicate(true), 0.8)),
            ("PLAN-06", answered(Answer::Predicate(true), 1.0)),
            ("PLAN-07", answered(Answer::Predicate(true), 0.0)),
            ("PLAN-13", answered(score(2.0), 0.95)),
            ("PLAN-14", answered(score(5.0), 0.9)),
        ]
    );
    assert_eq!(answers.provider, provider());
    assert_eq!(
        answers.cache_key,
        CacheKey::compute(&provider(), &plan_rubric(), &context())
            .expect("cache key should compute")
    );
}

// One question per rule of "Unreadable answers" in `docs/specification.md`, section 7. A transport
// without constrained decoding could return such a reply: the decider checks every answer again.
#[test]
fn marks_each_unreadable_answer_with_its_reason() {
    let reply = r#"{
        "PLAN-01": {"answer": "yes", "confidence": 0.95},
        "PLAN-03": {"answer": "no", "confidence": 0.6},
        "PLAN-03": {"answer": "yes", "confidence": 0.6},
        "PLAN-04": {"answer": "3", "confidence": 0.9},
        "PLAN-05": {"answer": "yes"},
        "PLAN-06": {"answer": "yes", "confidence": "high"},
        "PLAN-07": {"answer": "yes", "confidence": 1.3},
        "PLAN-13": {"answer": "yes", "confidence": 0.9},
        "PLAN-14": {"answer": "7", "confidence": 0.9},
        "PLAN-99": {"answer": "no", "confidence": 1}
    }"#;

    let result = decide(&decider(Recorded::text(reply)));

    let unreadable = Response::unreadable;
    assert_eq!(
        responses(&result.expect("decision should succeed")),
        [
            ("PLAN-01", answered(Answer::Predicate(true), 0.95)),
            ("PLAN-02", unreadable(UnreadableReason::Missing)),
            ("PLAN-03", unreadable(UnreadableReason::Duplicated)),
            ("PLAN-04", unreadable(UnreadableReason::WrongKind)),
            ("PLAN-05", unreadable(UnreadableReason::InvalidConfidence)),
            ("PLAN-06", unreadable(UnreadableReason::InvalidConfidence)),
            ("PLAN-07", unreadable(UnreadableReason::InvalidConfidence)),
            ("PLAN-13", unreadable(UnreadableReason::WrongKind)),
            ("PLAN-14", unreadable(UnreadableReason::ScoreOutOfRange)),
        ]
    );
}

// Jev returns a score as an expected level that may be fractional, and the specification allows it.
#[test]
fn reads_a_fractional_score() {
    let reply = r#"{"PLAN-13": {"answer": "2.6", "confidence": 0.95}}"#;

    let result = decide(&decider(Recorded::text(reply)));

    let answers = result.expect("decision should succeed");
    let plan_13 = answers
        .answers
        .iter()
        .find(|answer| answer.question.as_str() == "PLAN-13")
        .expect("the answers should have PLAN-13");
    assert_eq!(plan_13.response, answered(score(2.6), 0.95));
}

#[test]
fn a_refusal_makes_every_answer_unreadable() {
    let result = decide(&decider(Recorded::new([Ok(Generation::Refused)])));

    let answers = result.expect("a refusal should still give answers");
    assert_eq!(answers.answers.len(), plan_rubric().questions.len());
    assert!(
        answers
            .answers
            .iter()
            .all(|answer| answer.response == Response::unreadable(UnreadableReason::Refused)),
        "every answer should be refused: {answers:?}"
    );
}

// "A failed call is not an answer": the run gets `CommandFailed`, and the command retries apply.
#[test]
fn a_failed_call_is_an_error_not_an_answer() {
    let result = decide(&decider(Recorded::new([Err(TransportError::new(
        "timed out after 30 s",
    ))])));

    match result {
        Err(error @ DecideError::Transport(_)) => assert_eq!(
            error.to_string(),
            "the call to the Decision Model failed: timed out after 30 s",
            "the error should name the reason of the transport"
        ),
        other => panic!("a failed call should be a transport error, not {other:?}"),
    }
}

#[test]
fn a_reply_that_is_not_one_json_object_is_an_error() {
    for reply in [
        r#"{"PLAN-01": {"answer": "yes", "confid"#,
        "I cannot answer that.",
        "[]",
    ] {
        let result = decide(&decider(Recorded::text(reply)));

        assert!(
            matches!(result, Err(DecideError::MalformedReply(_))),
            "{reply:?} should be a malformed reply, not {result:?}"
        );
    }
}

#[test]
fn sends_one_request_with_the_schema_and_the_context() {
    let decider = decider(Recorded::text("{}"));

    decide(&decider).expect("decision should succeed");

    let requests = decider.transport().requests.borrow();
    let expected = FallbackDecider::new(provider(), ()).request(&plan_rubric(), &context());
    assert_eq!(requests.as_slice(), slice::from_ref(&expected));
    assert_eq!(expected.model, "model-a");
    assert!(
        expected
            .prompt
            .contains(r#""intent": "Add a --verbose flag to the command-line tool.""#),
        "the context should reach the model as JSON: {}",
        expected.prompt
    );
    assert_eq!(
        expected.schema["required"].as_array().map(Vec::len),
        Some(9)
    );
}
