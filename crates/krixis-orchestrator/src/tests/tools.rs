// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The policy checks of the tool calls, and the tool watchdog.

use krixis_agent::ReplayClient;
use krixis_core::run::{EscalationReason, Phase};
use serde_json::json;
use similar_asserts::assert_eq;

use super::harness::{
    Harness, confident_decider, config, decider_with, finish_coding, submit_plan, tool_use,
    write_file,
};

/// The `tool_result` blocks of the last message of request `index`, as JSON.
fn tool_results(
    harness: &Harness<ReplayClient, krixis_decider::MockDecider>,
    index: usize,
) -> String {
    let request = &harness.model.requests()[index];
    let last = request
        .messages
        .last()
        .expect("the request should have messages");
    serde_json::to_string(&last.content).expect("the content should serialize")
}

#[test]
fn a_denied_tool_call_never_reaches_the_sandbox() {
    // Arrange: the Coder writes a workflow, which the built-in forbidden list denies.
    let harness = Harness::new(
        ReplayClient::new(vec![
            submit_plan("toolu_plan"),
            write_file("toolu_workflow", ".github/workflows/ci.yml", "on: push"),
            finish_coding("toolu_finish"),
        ]),
        confident_decider(),
    );
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: no write reached the sandbox, and the Coder read the denial.
    assert_eq!(harness.sandbox.calls_of("write"), Vec::<String>::new());
    let results = tool_results(&harness, 2);
    assert!(
        results.contains("toolu_workflow") && results.contains("denied"),
        "the Coder should get the denial as the tool result: {results}"
    );
    assert!(results.contains("\"is_error\":true"), "{results}");
    // Nothing changed, so the patch is empty: the sterile loop rule stops the run.
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Escalated(EscalationReason::SterileLoop))
    );
}

#[test]
fn a_command_marked_for_review_runs_only_on_the_watchdog_allow() {
    // Arrange: a `sed` script, which the allowlist marks for review; the watchdog judges it safe.
    let harness = Harness::new(
        ReplayClient::new(vec![
            submit_plan("toolu_plan"),
            tool_use(
                "toolu_sed",
                "run_command",
                json!({"argv": ["sed", "-n", "1p", "src/lib.rs"]}),
            ),
            finish_coding("toolu_finish"),
        ]),
        confident_decider(),
    );
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert_eq!(
        harness
            .sandbox
            .calls_of("exec cmd-")
            .first()
            .map(|call| call.contains("sed")),
        Some(true)
    );
    assert!(
        harness
            .trail
            .keys()
            .iter()
            .any(|key| key.ends_with("-tool_watchdog.json")),
        "the watchdog decision should be in the trail: {:?}",
        harness.trail.keys()
    );
}

#[test]
fn a_command_that_the_watchdog_denies_never_runs() {
    // Arrange: the watchdog answers that the `sed` script is not safe.
    let harness = Harness::new(
        ReplayClient::new(vec![
            submit_plan("toolu_plan"),
            tool_use(
                "toolu_sed",
                "run_command",
                json!({"argv": ["sed", "-n", "1p", "src/lib.rs"]}),
            ),
            finish_coding("toolu_finish"),
        ]),
        decider_with("WATCH-01", false, 0.97),
    );
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert!(
        harness
            .sandbox
            .calls_of("exec")
            .iter()
            .all(|call| !call.contains("sed")),
        "the denied command should never run: {:?}",
        harness.sandbox.calls_of("exec")
    );
    let results = tool_results(&harness, 2);
    assert!(
        results.contains("toolu_sed") && results.contains("watchdog"),
        "the Coder should get the denial of the watchdog: {results}"
    );
}
