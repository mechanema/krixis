// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The audit trail of a run (issue #17): each record is built in the commit of its event, appended
//! once, and never forks the chain, whatever crash or outage comes in between.

use krixis_agent::ReplayClient;
use krixis_core::decision::{DecisionRecord, ProviderRef, RubricRef, RubricVersion, Verdict};
use krixis_core::gate::PlanOutcome;
use krixis_core::id::{CommandId, EventId};
use krixis_core::run::{Event, Phase};
use krixis_core::units::Timestamp;
use similar_asserts::assert_eq;

use super::harness::{Harness, confident_decider, config, happy_replies, intent, run_id};
use crate::orchestrator::TRAIL_RETRY;
use crate::store::Slot;
use crate::{RunStore as _, layout};

#[test]
fn a_replayed_event_adds_no_record() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    let keys = harness.trail.keys();
    let head = harness.snapshot().chain;

    // Act: the queue delivers the start again.
    let replayed = harness.start_with(intent(), config());

    // Assert
    assert_eq!(replayed.dropped, ["event delivery-1 was already applied"]);
    assert_eq!(harness.trail.keys(), keys);
    assert_eq!(harness.snapshot().chain, head);
    assert_eq!(head.length, 1, "the start changes the state once");
}

#[test]
fn a_flush_cut_by_a_crash_appends_the_same_bytes_again_and_never_forks() {
    // Arrange: the records of a wake are appended, then the object is lost before it removes them
    // from the outbox.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness
        .store
        .fail_once(|commit, _| !commit.flushed.is_empty());

    // Act
    let cut = pollster::block_on(harness.orchestrator().wake());
    harness.run_to_rest();

    // Assert
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    let verification = harness.verify_trail();
    assert_eq!(verification.findings, Vec::new());
    let snapshot = harness.snapshot();
    assert!(
        snapshot.unflushed.is_empty(),
        "every record should be appended"
    );
    assert_eq!(
        u64::try_from(harness.trail.keys().len()).expect("a small count"),
        snapshot.chain.length,
        "each record is stored once"
    );
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}

#[test]
fn a_trail_that_is_down_keeps_the_records_until_a_later_wake_appends_them() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.trail.set_down(true);

    // Act
    let started = harness.start(config());
    let stored = harness.snapshot();
    harness.trail.set_down(false);
    harness.run_to_rest();

    // Assert: the start stores its state change, and keeps its record in the outbox.
    assert_eq!(started.trail_errors, ["the audit trail failed: R2 is down"]);
    assert_eq!(
        stored
            .unflushed
            .iter()
            .map(|entry| entry.key.clone())
            .collect::<Vec<_>>(),
        [layout::transition(&run_id(), 1)]
    );
    assert!(harness.trail.keys().len() > 1);
    assert_eq!(harness.verify_trail().findings, Vec::new());
    assert!(harness.snapshot().unflushed.is_empty());
}

#[test]
fn a_trail_that_stays_down_sets_a_wake_to_append_again() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    harness.trail.set_down(true);

    // Act: the wake runs the triage, and cannot append its records.
    let report = harness.wake();
    let snapshot = harness.snapshot();

    // Assert
    assert!(
        !report.trail_errors.is_empty(),
        "the wake should report the outage"
    );
    assert!(
        !snapshot.unflushed.is_empty(),
        "the records should stay in the outbox"
    );
    let due = snapshot.due(Slot::Wake).expect("a wake row should be set");
    assert!(
        due <= harness.clock_now().saturating_add(TRAIL_RETRY),
        "the wake row should be due within the retry interval"
    );
}

#[test]
fn a_decision_that_the_run_no_longer_waits_for_is_still_in_the_trail() {
    // Arrange: the run waits for its triage decision, under another command.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());
    let before = harness.snapshot();
    let record = DecisionRecord {
        run_id: run_id(),
        seq: 42,
        rubric: RubricRef {
            id: "plan".to_owned(),
            version: RubricVersion::try_from(1).expect("1 should be a rubric version"),
        },
        provider: ProviderRef::new("mock", "mock", "1"),
        cache_key: "c0ffee".to_owned(),
        answers: Vec::new(),
        verdict: Verdict::Plan(PlanOutcome::Revise),
        prev_hash: None,
        decided_at: Timestamp(1_000),
    };

    // Act
    let report = pollster::block_on(harness.orchestrator().deliver(
        EventId::new("command-99-0"),
        Event::DecisionMade {
            command: CommandId(99),
            cost: None,
            record: Box::new(record),
        },
    ))
    .expect("the event should be stored");

    // Assert: the event is dropped, its record is chained, and the state did not change.
    assert_eq!(report.dropped.len(), 1, "{:?}", report.dropped);
    let after = harness.snapshot();
    assert_eq!(after.run, before.run);
    assert_eq!(after.chain.length, before.chain.length + 1);
    assert!(
        harness
            .trail
            .keys()
            .contains(&"audit/krixis-loop-test/decisions/42-plan.json".to_owned())
    );
    assert_eq!(harness.verify_trail().findings, Vec::new());
    assert!(
        harness
            .store
            .is_applied(&EventId::new("command-99-0"))
            .expect("the storage should answer")
    );
}
