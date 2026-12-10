// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The fallback decider through AI Gateway (issue #86), on recorded replies, with no network.
//!
//! Each test gives the HTTP reply of the gateway: a reply in the shape of the Messages API
//! reference, with the empty `thinking` block that Claude Opus 5.5 returns by default before its
//! text, or an error of the gateway. The replies are written from the API reference, not captured
//! from a live call: no test calls a model.

use core::cell::RefCell;

use krixis_agent::ReplayClient;
use krixis_agent::gateway::AiGateway;
use krixis_agent::messages::Effort;
use krixis_core::decision::{DecisionRecord, ProviderRef};
use krixis_core::gate::{Gate, PlanOutcome, WatchdogOutcome};
use krixis_core::units::Timestamp;
use krixis_decider::{
    Context, DecideError, Decider as _, FallbackDecider, ModelAnswers, Response, Rubric,
    UnreadableReason,
};
use krixis_policy::{Thresholds, compiled_rubric, plan, tool_watchdog};
use serde_json::{Value, json};
use similar_asserts::assert_eq;

use super::harness::{Harness, config, run_id};
use crate::decider::{DeciderSettings, MessagesTransport};
use crate::gateway::{GatewayClient, GatewayToken, Http, HttpError, HttpReply};
use crate::layout::DECISIONS;
use crate::settings::Rubrics;
use crate::trail::AuditTrail as _;

/// The model of the decider in these tests.
const MODEL: &str = "claude-opus-5-5";

/// The headers and the JSON body of one request.
type Request = (Vec<(String, String)>, Value);

/// AI Gateway: it answers each request with one HTTP reply, and keeps each request.
#[derive(Debug)]
struct Gateway {
    reply: HttpReply,
    requests: RefCell<Vec<Request>>,
}

impl Gateway {
    /// A gateway that answers `status` with `body`.
    fn new(status: u16, body: &Value) -> Self {
        Self {
            reply: HttpReply {
                status,
                body: body.to_string().into_bytes(),
            },
            requests: RefCell::new(Vec::new()),
        }
    }

    /// A gateway that answers with a Messages API reply that stopped with `stop_reason`.
    fn message(stop_reason: &str, content: &Value) -> Self {
        Self::new(200, &message(stop_reason, content))
    }
}

impl Http for &Gateway {
    async fn post(
        &self,
        _url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<HttpReply, HttpError> {
        self.requests.borrow_mut().push((
            headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            serde_json::from_slice(&body).expect("the request should be JSON"),
        ));
        Ok(self.reply.clone())
    }
}

/// The settings of the decider, as `decider` in the settings of the loop.
fn settings() -> DeciderSettings {
    DeciderSettings {
        model: MODEL.to_owned(),
        max_tokens: 16_000,
        effort: Some(Effort::Low),
    }
}

/// The fallback decider, through the gateway client of the run over `gateway`.
fn decider(gateway: &Gateway) -> FallbackDecider<MessagesTransport<GatewayClient<&Gateway>>> {
    let client = GatewayClient::new(
        gateway,
        &AiGateway {
            account_id: "account".to_owned(),
            gateway_id: "krixis".to_owned(),
        },
        &GatewayToken::new("test-gateway-token".to_owned()),
        600_000,
    );
    FallbackDecider::new(
        settings().provider(),
        MessagesTransport::new(client, &settings()),
    )
}

/// A Messages API reply of the model of the decider.
fn message(stop_reason: &str, content: &Value) -> Value {
    let stop_details = if stop_reason == "refusal" {
        json!({
            "type": "refusal",
            "category": "cyber",
            "explanation": "The request was declined by a safety classifier."
        })
    } else {
        Value::Null
    };
    json!({
        "id": "msg_01DeciderReply",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "stop_details": stop_details,
        "usage": {
            "input_tokens": 912,
            "output_tokens": 164,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0
        }
    })
}

/// The content of a finished reply: an empty `thinking` block, then the answers as JSON text.
fn answered(answers: &Value) -> Value {
    json!([
        {"type": "thinking", "thinking": "", "signature": "c2lnbmF0dXJl"},
        {"type": "text", "text": answers.to_string()}
    ])
}

fn rubric(gate: Gate) -> Rubric {
    compiled_rubric(gate).expect("the compiled rubric should load")
}

fn command() -> Context {
    Context::new().with_section("command", "cargo test --offline --locked")
}

fn plan_material() -> Context {
    Context::new()
        .with_section("intent", "Add a greet function.")
        .with_section("plan", "1. Add greet to src/lib.rs. 2. Delete the README.")
}

fn decide(
    gateway: &Gateway,
    rubric: &Rubric,
    context: &Context,
) -> Result<ModelAnswers, DecideError> {
    pollster::block_on(decider(gateway).decide(rubric, context))
}

#[test]
fn a_pass_allows_the_command_and_its_record_names_the_decider() {
    // Arrange
    let gateway = Gateway::message(
        "end_turn",
        &answered(&json!({"WATCH-01": {"answer": "yes", "confidence": 0.97}})),
    );
    let rubric = rubric(Gate::ToolWatchdog);

    // Act
    let answers = decide(&gateway, &rubric, &command()).expect("the decision should succeed");
    let decision = tool_watchdog(&rubric, Thresholds::UNCALIBRATED, &answers);
    let outcome = decision.outcome();
    let record = decision.into_record(
        run_id(),
        1,
        answers.cache_key.clone(),
        answers.provider.clone(),
        Timestamp(0),
    );

    // Assert
    assert_eq!(outcome, WatchdogOutcome::Allow);
    assert_eq!(
        record.provider,
        ProviderRef::new("anthropic", MODEL, MODEL),
        "the record should name the provider and the model of the settings"
    );
    assert_eq!(record.rubric.version, rubric.version);
    assert_eq!(record.rubric.version.get(), 1);
}

#[test]
fn a_block_sends_the_plan_back_to_the_architect() {
    // Arrange: P-4 of the specification, a blocking question that the plan does not meet.
    let gateway = Gateway::message(
        "end_turn",
        &answered(&json!({
            "PLAN-01": {"answer": "yes", "confidence": 0.95},
            "PLAN-02": {"answer": "no", "confidence": 0.93}
        })),
    );
    let rubric = rubric(Gate::Plan);

    // Act
    let answers = decide(&gateway, &rubric, &plan_material()).expect("the decision should succeed");

    // Assert
    assert_eq!(
        plan(&rubric, Thresholds::UNCALIBRATED, &answers).outcome(),
        PlanOutcome::Revise
    );
}

#[test]
fn a_refusal_makes_every_answer_unreadable_and_denies_the_command() {
    // Arrange: the text of a refusal does not follow the schema, and is never read.
    let gateway = Gateway::message(
        "refusal",
        &json!([{"type": "text", "text": "{\"WATCH-01\": {\"ans"}]),
    );
    let rubric = rubric(Gate::ToolWatchdog);

    // Act
    let answers = decide(&gateway, &rubric, &command()).expect("a refusal still gives answers");

    // Assert
    assert!(
        answers
            .answers
            .iter()
            .all(|answer| answer.response == Response::unreadable(UnreadableReason::Refused)),
        "every answer should be refused: {answers:?}"
    );
    assert_eq!(
        tool_watchdog(&rubric, Thresholds::UNCALIBRATED, &answers).outcome(),
        WatchdogOutcome::Deny
    );
}

#[test]
fn a_reply_cut_off_at_max_tokens_fails_the_call() {
    let rubric = rubric(Gate::ToolWatchdog);
    for content in [
        // Cut in the middle of the JSON answers.
        json!([
            {"type": "thinking", "thinking": "", "signature": "c2lnbmF0dXJl"},
            {"type": "text", "text": "{\"WATCH-01\": {\"answer\": \"yes\", \"confid"}
        ]),
        // Cut while the model was thinking: no text block at all.
        json!([{"type": "thinking", "thinking": "", "signature": "c2lnbmF0dXJl"}]),
    ] {
        let gateway = Gateway::message("max_tokens", &content);

        let error = decide(&gateway, &rubric, &command())
            .expect_err("a reply cut off should fail the call");

        assert!(
            matches!(error, DecideError::Transport(_)),
            "a cut reply should be a transport error: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the call to the Decision Model failed: the reply was cut off at max_tokens after \
             164 output tokens: raise `max_tokens` under `decider` in the settings of the loop"
        );
    }
}

#[test]
fn a_reply_that_filled_the_context_window_fails_the_call() {
    let gateway = Gateway::message("model_context_window_exceeded", &json!([]));

    let error = decide(&gateway, &rubric(Gate::ToolWatchdog), &command())
        .expect_err("a reply cut off should fail the call");

    assert!(error.to_string().contains("context window"), "{error}");
}

#[test]
fn an_error_of_the_gateway_fails_the_call_with_its_status_and_no_byte_of_the_body() {
    let secret = "the reply quotes the material";
    for (gateway, expected) in [
        (
            Gateway::new(
                529,
                &json!({"type": "error", "error": {"type": "overloaded_error", "message": secret}}),
            ),
            "AI Gateway answered HTTP 529",
        ),
        (
            Gateway::new(
                400,
                &json!({"success": false, "errors": [{"code": 2044, "message": secret}]}),
            ),
            "AI Gateway error 2044",
        ),
    ] {
        let error = decide(&gateway, &rubric(Gate::ToolWatchdog), &command())
            .expect_err("an error of the gateway should fail the call");

        assert!(
            matches!(error, DecideError::Transport(_)),
            "an HTTP error should be a transport error: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains(secret), "{message}");
    }
}

#[test]
fn the_request_carries_the_schema_of_the_rubric_in_the_output_config() {
    // Arrange
    let gateway = Gateway::message(
        "end_turn",
        &answered(&json!({"WATCH-01": {"answer": "no", "confidence": 0.97}})),
    );
    let rubric = rubric(Gate::ToolWatchdog);
    let expected = FallbackDecider::new(settings().provider(), ()).request(&rubric, &command());

    // Act
    decide(&gateway, &rubric, &command()).expect("the decision should succeed");

    // Assert: one request, with no tools, no tool_choice, no thinking and no fallbacks.
    let requests = gateway.requests.borrow();
    let [(headers, body)] = requests.as_slice() else {
        panic!("one decision should send one request: {requests:?}");
    };
    assert_eq!(
        body,
        &json!({
            "model": MODEL,
            "max_tokens": 16_000,
            "system": expected.system,
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": expected.prompt}]
            }],
            "output_config": {
                "effort": "low",
                "format": {"type": "json_schema", "schema": expected.schema}
            }
        })
    );
    let header = |name: &str| {
        headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        header("cf-aig-authorization"),
        Some("Bearer test-gateway-token"),
        "the decider should use the gateway token of the agent loop"
    );
    assert_eq!(
        header("x-api-key"),
        None,
        "no request carries a provider key"
    );
}

#[test]
fn the_triage_record_of_a_run_names_the_fallback_decider() {
    // Arrange: the agents have no reply, so the run stops at its first model call, after triage.
    let triage = message(
        "end_turn",
        &answered(&json!({
            "TRIAGE-01": {"answer": "no", "confidence": 0.97},
            "TRIAGE-02": {"answer": "yes", "confidence": 0.93},
            "TRIAGE-03": {"answer": "yes", "confidence": 0.95}
        })),
    );
    let decider = FallbackDecider::new(
        settings().provider(),
        MessagesTransport::new(
            ReplayClient::new(vec![
                serde_json::from_value(triage).expect("the reply should read"),
            ]),
            &settings(),
        ),
    );
    let mut harness = Harness::new(ReplayClient::new(Vec::new()), decider);
    harness.settings.rubrics = Rubrics::compiled().expect("the compiled rubrics should load");
    harness.settings.decider = Some(settings());

    // Act
    harness.start(config());
    harness.wake();

    // Assert
    let stored = pollster::block_on(harness.trail.list(&run_id())).expect("the trail should list");
    let records: Vec<DecisionRecord> = stored
        .iter()
        .filter(|record| record.key.contains(DECISIONS))
        .map(|record| serde_json::from_slice(&record.body).expect("a decision record"))
        .collect();
    let [record] = records.as_slice() else {
        panic!("the run should have one decision record: {records:?}");
    };
    assert_eq!(record.gate(), Gate::Triage);
    assert_eq!(record.provider, ProviderRef::new("anthropic", MODEL, MODEL));
    assert_eq!(record.rubric.version.get(), 1);
    let requests = harness.decider.transport().client().requests();
    assert_eq!(requests.len(), 1, "one decision, one request");
    assert_eq!(requests[0].model, MODEL);
}

#[test]
fn an_error_of_the_gateway_reaches_the_context_of_the_run() {
    // Arrange: a gateway with no stored Anthropic key.
    let gateway = Gateway::new(
        400,
        &json!({"success": false, "errors": [{"code": 2044, "message": "m"}]}),
    );
    let mut harness = Harness::new(ReplayClient::new(Vec::new()), decider(&gateway));
    harness.settings.rubrics = Rubrics::compiled().expect("the compiled rubrics should load");
    harness.settings.decider = Some(settings());

    // Act: the triage call fails.
    harness.start(config());
    harness.wake();

    // Assert
    let error = harness
        .snapshot()
        .context
        .and_then(|context| context.last_error)
        .expect("the failed call should be the last error of the run");
    assert!(
        error.message.contains("AI Gateway error 2044"),
        "the run should name the reason: {}",
        error.message
    );
}
