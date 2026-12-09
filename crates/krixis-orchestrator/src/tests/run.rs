// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A whole run, from the intent to the stored patch.

use krixis_agent::{ReplayClient, TurnState};
use krixis_core::id::EventId;
use krixis_core::run::{Agent, CloseReason, EscalationReason, Event, Limits, Phase};
use krixis_core::units::{Cost, Timestamp};
use similar_asserts::assert_eq;

use super::harness::{
    Harness, T0, confident_decider, config, finish_coding, happy_replies, intent, run_id,
    write_file,
};
use crate::{IndexRow, Intent, MAX_PATCH_BYTES, layout};

#[test]
fn a_run_goes_from_the_intent_to_the_stored_patch() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());

    // Act
    let started = harness.start(config());
    let reports = harness.run_to_rest();

    // Assert
    assert_eq!(
        started.phase,
        Some(Phase::Active(krixis_core::run::ActivePhase::Triage))
    );
    let snapshot = harness.snapshot();
    let run = snapshot.run.as_ref().expect("the run should exist");
    assert_eq!(
        run.phase(),
        Phase::Delivered,
        "{:?}",
        snapshot
            .context
            .as_ref()
            .and_then(|context| context.last_error.as_ref())
    );
    assert_eq!(run.iterations(), 1);
    assert!(run.spent() > Cost::ZERO, "the calls should be charged");
    assert_eq!(harness.model.remaining(), 0, "every reply should be used");
    assert!(snapshot.dispatches.is_empty(), "nothing should wait");
    assert!(
        snapshot.schedule.is_empty(),
        "a delivered run keeps no timer: {:?}",
        snapshot.schedule
    );
    assert_eq!(
        harness.artifacts.keys(),
        vec![
            "runs/krixis-loop-test/context/patch-1.patch",
            "runs/krixis-loop-test/intent.json",
            "runs/krixis-loop-test/patches/1.patch",
            "runs/krixis-loop-test/plans/1.json",
        ]
    );
    assert_eq!(
        *harness.artifacts.copies.borrow(),
        vec![
            "runs/krixis-loop-test/context/patch-1.patch runs/krixis-loop-test/patches/1.patch"
                .to_owned()
        ],
        "Publishing should copy the patch in the store, never read it (issue #21)"
    );
    assert_eq!(
        *harness.sandbox.diff_limits.borrow(),
        vec![Some(MAX_PATCH_BYTES)],
        "the loop should ask for the patch cap, never the agent default"
    );
    let plan = harness.artifacts.json("runs/krixis-loop-test/plans/1.json");
    assert_eq!(plan["attempt"], 1);
    assert_eq!(plan["files"][0], "src/lib.rs");
    let mut trail: Vec<String> = (1..=run.revision())
        .map(|revision| layout::transition(&run_id(), revision))
        .collect();
    trail.extend([
        "audit/krixis-loop-test/decisions/1-triage.json".to_owned(),
        "audit/krixis-loop-test/decisions/2-plan.json".to_owned(),
        "audit/krixis-loop-test/decisions/3-pr_review.json".to_owned(),
    ]);
    trail.sort();
    assert_eq!(harness.trail.keys(), trail);
    let verification = harness.verify_trail();
    assert_eq!(verification.findings, Vec::new());
    assert_eq!(verification.gaps, Vec::<u64>::new());
    assert_eq!(snapshot.chain.length, run.revision() + 3);
    assert!(
        snapshot.unflushed.is_empty(),
        "every record should be appended"
    );
    let triage: serde_json::Value = serde_json::from_slice(
        &harness
            .trail
            .body("audit/krixis-loop-test/decisions/1-triage.json")
            .expect("the triage decision should be in the trail"),
    )
    .expect("a decision record should parse");
    assert_eq!(triage["seq"], 1);
    assert_eq!(triage["gate"], "triage");
    assert_eq!(triage["verdict"]["outcome"], "light");
    for agent in [Agent::Architect, Agent::Coder, Agent::Critic] {
        let conversation = snapshot
            .conversation(agent)
            .expect("each agent should have a stored conversation");
        assert_eq!(conversation.state(), TurnState::Idle);
    }
    assert_eq!(
        harness.sandbox.calls_of("write"),
        vec!["write src/lib.rs".to_owned()]
    );
    assert_eq!(
        harness.sandbox.calls_of("exec").len(),
        3,
        "the format, lint and test gates should run once each"
    );
    assert_eq!(
        harness.sandbox.calls_of("secret-scan").len(),
        1,
        "the secret scan should run once"
    );
    let rows: Vec<&IndexRow> = started
        .index_rows
        .iter()
        .chain(reports.iter().flat_map(|report| report.index_rows.iter()))
        .collect();
    let changes: Vec<(&str, u64)> = rows
        .iter()
        .map(|row| (row.state.as_str(), row.revision))
        .collect();
    assert_eq!(
        changes,
        vec![
            ("Triage", 1),
            ("Planning", 2),
            ("PlanGate", 3),
            ("Coding", 4),
            ("HardGates", 5),
            ("CriticReview", 6),
            ("PrReviewGate", 7),
            ("Publishing", 8),
            ("Delivered", 9)
        ]
    );
    let phase_changes: Vec<Phase> = started
        .phase_changes
        .iter()
        .chain(
            reports
                .iter()
                .flat_map(|report| report.phase_changes.iter()),
        )
        .copied()
        .collect();
    assert_eq!(
        phase_changes,
        rows.iter().map(|row| row.phase).collect::<Vec<_>>(),
        "each row of the run is a state change"
    );
    let delivered = rows.last().expect("the run should have rows");
    assert_eq!(delivered.run_id, run_id());
    assert_eq!(delivered.repository.as_deref(), Some("mechanema/krixis"));
    assert_eq!(delivered.issue, Some(14));
    assert_eq!(delivered.phase, Phase::Delivered);
    assert_eq!(
        delivered.cost,
        run.spent(),
        "the cost of the run when it ended"
    );
    assert_eq!(delivered.revision, run.revision());
    assert_eq!(
        rows[0].changed_at, T0,
        "the time of the intent, from the loop"
    );
    assert!(
        rows.windows(2)
            .all(|pair| pair[0].changed_at <= pair[1].changed_at),
        "each change is at or after the one before: {rows:?}"
    );
}

#[test]
fn a_row_of_the_run_index_names_no_repository_when_the_intent_names_none() {
    // Arrange: a local run, whose intent names neither a repository nor an issue.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    let intent = Intent {
        repository: None,
        issue: None,
        ..intent()
    };

    // Act
    let started = harness.start_with(intent, config());

    // Assert
    let row = started
        .index_rows
        .last()
        .expect("the start should write a row");
    assert_eq!(row.repository, None);
    assert_eq!(row.issue, None);
    assert_eq!(row.state, "Triage");
    assert_eq!(row.revision, 1);
}

#[test]
fn a_stuck_report_gives_the_row_of_a_closed_run_again_so_a_lost_write_catches_up() {
    // Arrange: a run closed at T0 + 1 second, whose row the host failed to write.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness.clock.set(Timestamp(T0.0 + 1_000));
    let closed = pollster::block_on(
        harness
            .orchestrator()
            .deliver(EventId::new("delivery-2"), Event::LabelRemoved),
    )
    .expect("the removal should apply");
    let lost = closed
        .index_rows
        .last()
        .cloned()
        .expect("the close should give a row");
    harness.clock.set(Timestamp(T0.0 + 3_600_000));

    // Act: the detector reads the run as quiet an hour later, from its stale row.
    let reported = pollster::block_on(
        harness
            .orchestrator()
            .deliver(EventId::new("stuck-1"), Event::StuckReported),
    )
    .expect("the report should apply");

    // Assert
    assert_eq!(reported.index_rows, vec![lost.clone()]);
    assert!(
        reported.phase_changes.is_empty(),
        "a row written again is no state change"
    );
    assert_eq!(
        closed.phase_changes,
        vec![Phase::Closed(CloseReason::LabelRemoved)]
    );
    assert_eq!(lost.phase, Phase::Closed(CloseReason::LabelRemoved));
    assert_eq!(
        lost.changed_at,
        Timestamp(T0.0 + 1_000),
        "when the run closed"
    );
}

#[test]
fn the_final_diff_gate_sends_a_patch_outside_the_scope_back_then_escalates() {
    // Arrange: a command of the workspace left a file outside `allowed_paths`, which no tool call
    // check saw; one remediation round, and a Coder that writes a new patch each turn.
    let harness = Harness::new(
        ReplayClient::new(vec![
            super::harness::submit_plan("toolu_plan"),
            write_file("toolu_write_1", "src/lib.rs", "pub fn greet() {}"),
            finish_coding("toolu_finish_1"),
            write_file("toolu_write_2", "src/lib.rs", "pub fn greet() -> u8 { 1 }"),
            finish_coding("toolu_finish_2"),
        ]),
        confident_decider(),
    );
    harness
        .sandbox
        .files
        .borrow_mut()
        .insert("docs/notes.md".to_owned(), "notes\n".to_owned());
    let mut config = config();
    config.limits = Limits {
        remediation_rounds: 1,
        ..config.limits
    };

    // Act
    harness.start(config);
    harness.run_to_rest();

    // Assert
    let snapshot = harness.snapshot();
    let run = snapshot.run.as_ref().expect("the run should exist");
    assert_eq!(
        run.phase(),
        Phase::Escalated(EscalationReason::RemediationRounds)
    );
    assert_eq!(run.iterations(), 2);
    let context = snapshot.context.expect("the run should have a context");
    assert!(
        context
            .findings
            .iter()
            .any(|finding| finding.agent == Agent::Coder
                && finding.text.contains("final diff gate")
                && finding.text.contains("docs/notes.md")),
        "the Coder should read why the final diff gate failed: {:?}",
        context.findings
    );
    let second_turn = harness.model.requests()[3].clone();
    let task = serde_json::to_string(&second_turn.messages).expect("messages should serialize");
    assert!(
        task.contains("docs/notes.md"),
        "the next turn of the Coder should hold the reason of the final diff gate"
    );
}

#[test]
fn each_model_call_is_charged_from_the_price_table_even_when_its_reply_fails() {
    // Arrange: the Architect refuses. Its reply reports 100 input and 10 output tokens.
    let refusal: krixis_agent::MessagesResponse = serde_json::from_value(serde_json::json!({
        "id": "msg_refusal",
        "model": "claude-opus-5-5",
        "content": [{"type": "text", "text": "I cannot help with that."}],
        "stop_reason": "refusal",
        "usage": {"input_tokens": 100, "output_tokens": 10}
    }))
    .expect("the reply should decode");
    let harness = Harness::new(ReplayClient::new(vec![refusal]), confident_decider());
    harness.start(config());

    // Act
    let report = harness.wake();

    // Assert: the triage is charged its estimate (the decider reports no usage), and the refused
    // reply its usage at one unit per token, in `CommandFailed`.
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].message.contains("refused"),
        "{:?}",
        report.failures
    );
    let run = harness.snapshot().run.expect("the run should exist");
    assert_eq!(run.spent(), Cost(10 + 110));
}

#[test]
fn a_call_whose_estimate_passes_the_budget_is_never_made() {
    // Arrange: a budget that covers the triage, not the estimate of a model call (its prompt and
    // its maximum output, at one unit per token).
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    let mut config = config();
    config.limits = Limits {
        budget: Cost(5_000),
        ..config.limits
    };
    harness.start(config);

    // Act
    harness.run_to_rest();

    // Assert
    assert_eq!(
        harness.model.requests().len(),
        0,
        "no model call should be made"
    );
    let run = harness.snapshot().run.expect("the run should exist");
    assert_eq!(run.phase(), Phase::Escalated(EscalationReason::Budget));
    assert_eq!(run.spent(), Cost(10), "only the triage is charged");
}

#[test]
fn the_pull_request_review_gate_never_reads_a_cut_patch() {
    // Arrange: a patch longer than the context of the decision gates.
    let mut harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.settings.context_limit = krixis_agent::OutputLimit::new(64);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the gate is never asked, and the run escalates once the retries run out.
    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    assert!(
        harness
            .artifacts
            .keys()
            .iter()
            .all(|key| !key.ends_with("-pr_review.json")),
        "no pull request review should be recorded: {:?}",
        harness.artifacts.keys()
    );
    let last = snapshot
        .context
        .and_then(|context| context.last_error)
        .expect("the failure should be stored");
    assert!(
        last.message.contains("never reviews a cut patch"),
        "{last:?}"
    );
    let ranges = harness.artifacts.ranges.borrow();
    assert!(
        !ranges.is_empty()
            && ranges
                .iter()
                .all(|range| range == "runs/krixis-loop-test/context/patch-1.patch 0 64"),
        "the gate should read the limit of the patch at most, never the whole patch: {ranges:?}"
    );
}

#[test]
fn a_patch_above_the_limit_that_the_loop_asked_for_fails_and_is_never_stored() {
    // Arrange: an agent that sends one byte more than the limit of the request.
    let mut harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.settings.sandbox.diff_max_bytes = Some(1_024);
    harness.sandbox.ignores_diff_limit.set(true);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the command fails on each retry, then the run escalates. No cut patch is stored.
    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    assert!(
        harness
            .artifacts
            .keys()
            .iter()
            .all(|key| !key.contains("/context/patch-") && !key.contains("/patches/")),
        "no patch should be stored: {:?}",
        harness.artifacts.keys()
    );
    assert!(
        harness
            .sandbox
            .diff_limits
            .borrow()
            .iter()
            .all(|limit| *limit == Some(1_024)),
        "the loop should ask for the limit of the settings"
    );
    let last = snapshot
        .context
        .and_then(|context| context.last_error)
        .expect("the failure should be stored");
    assert!(
        last.message.contains("1025 bytes") && last.message.contains("never cuts a patch"),
        "{last:?}"
    );
}
