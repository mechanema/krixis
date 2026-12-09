// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The crash window: the object is evicted after an attempt ran and before its result was stored.
//! The storage fails the commit of the result, the wake stops, and a new instance of the loop
//! resumes from the storage.

use krixis_agent::ReplayClient;
use krixis_core::gate::HardGate;
use krixis_core::run::{Agent, Command, DeciderRequest, Phase, SandboxRequest};
use similar_asserts::assert_eq;

use super::harness::{Harness, confident_decider, config, happy_replies, submit_plan};
use crate::store::{Commit, Snapshot};

/// Whether `commit` stores the outcome of an attempt whose command `matches`.
fn finishes(commit: &Commit, snapshot: &Snapshot, matches: fn(&Command) -> bool) -> bool {
    commit.finished.is_some_and(|attempt| {
        snapshot
            .dispatches
            .iter()
            .any(|dispatch| dispatch.attempt == attempt && matches(&dispatch.command))
    })
}

#[test]
fn a_model_call_cut_by_a_crash_fails_and_its_retry_is_a_new_attempt() {
    // Arrange: the reply of the first Architect call is lost with the object.
    let mut replies = vec![submit_plan("toolu_lost")];
    replies.extend(happy_replies());
    let harness = Harness::new(ReplayClient::new(replies), confident_decider());
    harness.start(config());
    harness.store.fail_once(|commit, snapshot| {
        finishes(commit, snapshot, |command| {
            matches!(
                command,
                Command::CallModel {
                    agent: Agent::Architect,
                    ..
                }
            )
        })
    });

    // Act: the wake runs the triage, then the Architect call, whose result is not stored.
    let cut = pollster::block_on(harness.orchestrator().wake());

    // Assert
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    assert_eq!(harness.model.requests().len(), 1);
    let snapshot = harness.snapshot();
    let started = &snapshot.dispatches[0];
    assert!(
        matches!(
            started.command,
            Command::CallModel {
                agent: Agent::Architect,
                ..
            }
        ),
        "the Architect call should be the stored attempt"
    );
    assert!(
        started.started.is_some(),
        "the attempt should be marked started"
    );
    assert!(
        snapshot.conversation(Agent::Architect).is_none(),
        "the reply of the lost attempt should not be stored"
    );

    // Act: a new instance resumes on the next alarm.
    let resumed = harness.wake();

    // Assert: the attempt is not run again; it fails, and the retry rule sends a new attempt.
    assert_eq!(
        harness.model.requests().len(),
        1,
        "the attempt cut by the crash should not run again"
    );
    assert_eq!(resumed.failures.len(), 1);
    assert!(
        resumed.failures[0].message.contains("evicted or restarted"),
        "got {:?}",
        resumed.failures
    );
    let snapshot = harness.snapshot();
    let pending = snapshot
        .run
        .as_ref()
        .and_then(krixis_core::run::Run::pending)
        .expect("the run should keep its command");
    assert_eq!(pending.failures, 1);
    assert!(
        snapshot.dispatches.is_empty(),
        "the retry waits for its timer"
    );

    // Act: the retry timer fires, and the run goes on to the end.
    harness.run_to_rest();

    // Assert
    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
    assert_eq!(
        harness.model.requests().len(),
        5,
        "one request per attempt: the lost one, then the four of the run"
    );
    assert_eq!(
        harness.model.requests()[0],
        harness.model.requests()[1],
        "the retry sends the same request: the conversation was not stored"
    );
}

#[test]
fn a_sandbox_job_cut_by_a_crash_is_looked_up_by_its_job_id_not_run_again() {
    // Arrange: the result of the format gate is lost with the object.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness.store.fail_once(|commit, snapshot| {
        finishes(commit, snapshot, |command| {
            matches!(
                command,
                Command::CallSandbox {
                    request: SandboxRequest::HardGate(HardGate::Format),
                    ..
                }
            )
        })
    });

    // Act
    let cut = pollster::block_on(harness.orchestrator().wake());
    harness.run_to_rest();

    // Assert
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    let format_runs = harness.sandbox.calls_of("exec cmd-");
    let format_job = format_runs
        .iter()
        .find(|call| call.contains("fmt"))
        .expect("the format gate should run")
        .split(' ')
        .nth(1)
        .expect("the call should name its job")
        .to_owned();
    assert_eq!(
        format_runs
            .iter()
            .filter(|call| call.split(' ').nth(1) == Some(format_job.as_str()))
            .count(),
        1,
        "the format gate should start once: {format_runs:?}"
    );
    assert_eq!(
        harness.sandbox.calls_of("poll"),
        vec![format!("poll {format_job}")],
        "the resume should look the job up by its id"
    );
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}

#[test]
fn a_file_write_cut_by_a_crash_runs_again_once() {
    // Arrange: the result of the Coder's write is lost with the object.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness.store.fail_once(|commit, snapshot| {
        finishes(commit, snapshot, |command| {
            matches!(
                command,
                Command::CallSandbox {
                    request: SandboxRequest::Tool { .. },
                    ..
                }
            )
        })
    });

    // Act
    let cut = pollster::block_on(harness.orchestrator().wake());
    harness.run_to_rest();

    // Assert: a write of a whole file is idempotent, so the resume writes it again.
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    assert_eq!(
        harness.sandbox.calls_of("write"),
        vec!["write src/lib.rs".to_owned(), "write src/lib.rs".to_owned()]
    );
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}

#[test]
fn a_long_job_is_polled_on_the_next_wakes() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.sandbox.long_jobs.set(true);
    harness.start(config());

    // Act: the first wake stops at the first gate, which still runs.
    let first = harness.wake();

    // Assert
    assert_eq!(
        first.next_alarm,
        Some(
            harness
                .clock_now()
                .saturating_add(krixis_core::units::DurationMs(5_000))
        ),
        "the next wake should poll the job after the poll interval"
    );
    assert_eq!(harness.sandbox.calls_of("poll"), Vec::<String>::new());

    // Act
    harness.run_to_rest();

    // Assert: each gate that runs a job is started once and polled once. The secret scan is one
    // call, with no job.
    assert_eq!(harness.sandbox.calls_of("exec").len(), 3);
    assert_eq!(harness.sandbox.calls_of("poll").len(), 3);
    assert_eq!(harness.sandbox.calls_of("secret-scan").len(), 1);
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}

#[test]
fn a_decision_cut_by_a_crash_leaves_a_gap_and_the_retry_takes_the_next_seq() {
    // Arrange: the triage decision is made, then lost with the object before its commit.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness.store.fail_once(|commit, snapshot| {
        finishes(commit, snapshot, |command| {
            matches!(
                command,
                Command::CallDecider {
                    request: DeciderRequest::Triage,
                    ..
                }
            )
        })
    });

    // Act
    let cut = pollster::block_on(harness.orchestrator().wake());
    harness.run_to_rest();

    // Assert: each attempt reserved its own seq. The lost attempt left no record, so seq 1 is a
    // gap that the verifier accepts, and the retry never meets a key of the lost attempt.
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    let decisions: Vec<String> = harness
        .trail
        .keys()
        .into_iter()
        .filter(|key| key.contains("/decisions/"))
        .collect();
    assert_eq!(
        decisions,
        vec![
            "audit/krixis-loop-test/decisions/2-triage.json",
            "audit/krixis-loop-test/decisions/3-plan.json",
            "audit/krixis-loop-test/decisions/4-pr_review.json",
        ]
    );
    let verification = harness.verify_trail();
    assert_eq!(verification.findings, Vec::new());
    assert_eq!(verification.gaps, [1]);
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}
