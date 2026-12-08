// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Events applied twice, the schedule table and the alarm.

use krixis_agent::ReplayClient;
use krixis_core::id::EventId;
use krixis_core::run::{
    ActivePhase, CloseReason, EscalationReason, Event, KillSwitch, Paused, Phase, Timer,
};
use krixis_core::units::{DurationMs, Timestamp};
use similar_asserts::assert_eq;

use super::harness::{DownDecider, Harness, T0, confident_decider, config, happy_replies, intent};
use crate::error::LoopError;
use crate::orchestrator::Report;
use crate::ports::SwitchError;
use crate::store::{Row, Slot};

#[test]
fn an_event_applied_twice_is_dropped_the_second_time() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    let orchestrator = harness.orchestrator();

    // Act
    let first =
        pollster::block_on(orchestrator.deliver(EventId::new("delivery-2"), Event::LabelRemoved))
            .expect("the event should apply");
    let state = harness.snapshot().run;
    let second =
        pollster::block_on(orchestrator.deliver(EventId::new("delivery-2"), Event::LabelRemoved))
            .expect("the event should be dropped");

    // Assert
    assert_eq!(first.phase, Some(Phase::Closed(CloseReason::LabelRemoved)));
    assert!(first.dropped.is_empty());
    assert_eq!(
        second.dropped,
        vec!["event delivery-2 was already applied".to_owned()]
    );
    assert_eq!(harness.snapshot().run, state, "the state should not change");
}

#[test]
fn an_intent_delivered_twice_starts_one_run() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    let state = harness.snapshot().run;

    // Act: the same delivery, then a redelivery under another id.
    let again = harness.start(config());
    let other = pollster::block_on(harness.orchestrator().start(
        EventId::new("delivery-other"),
        intent(),
        super::harness::run_start(config()),
    ))
    .expect("the event should be dropped");

    // Assert
    assert_eq!(again.dropped.len(), 1, "{again:?}");
    assert_eq!(other.dropped.len(), 1, "{other:?}");
    assert!(other.dropped[0].contains("already exists"), "{other:?}");
    assert_eq!(harness.snapshot().run, state, "the state should not change");
}

#[test]
fn an_intent_goes_through_start() {
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());

    let result = pollster::block_on(harness.orchestrator().deliver(
        EventId::new("delivery-1"),
        Event::IntentReceived(super::harness::run_start(config())),
    ));

    assert!(
        matches!(result, Err(LoopError::StartWithoutIntent)),
        "{result:?}"
    );
}

#[test]
fn timers_are_rows_of_the_schedule_table_and_the_alarm_is_the_earliest() {
    // Arrange: a Decision Model that cannot be reached.
    let harness = Harness::new(ReplayClient::new(Vec::new()), DownDecider::new());

    // Act
    let started = harness.start(config());

    // Assert: the duration row, and the wake row of the triage call, due now.
    let duration = Row {
        slot: Slot::Timer(Timer::Duration),
        due: T0.saturating_add(DurationMs::from_days(1)),
    };
    assert_eq!(
        harness.snapshot().schedule,
        vec![
            duration,
            Row {
                slot: Slot::Wake,
                due: T0
            }
        ]
    );
    assert_eq!(started.next_alarm, Some(T0));

    // Act: the call fails.
    let failed = harness.wake();

    // Assert: the retry row replaces the wake row, and the alarm is the earliest row.
    let retry = Row {
        slot: Slot::Timer(Timer::Retry),
        due: T0.saturating_add(DurationMs(1_000)),
    };
    assert_eq!(harness.snapshot().schedule, vec![duration, retry]);
    assert_eq!(failed.next_alarm, Some(retry.due));
    assert_eq!(harness.decider.calls.get(), 1);

    // Act: an alarm that fires early runs nothing.
    let early = harness.wake();

    // Assert
    assert_eq!(harness.decider.calls.get(), 1);
    assert_eq!(early.next_alarm, Some(retry.due));

    // Act: the retries run out.
    harness.run_to_rest();

    // Assert
    assert_eq!(harness.decider.calls.get(), 3, "one call and two retries");
    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    assert!(
        snapshot.schedule.is_empty(),
        "an escalated run keeps no row"
    );
    assert_eq!(
        harness.orchestrator().next_alarm().expect("should load"),
        None
    );
}

#[test]
fn a_wake_runs_a_bounded_number_of_commands_and_the_next_wake_goes_on() {
    // Arrange
    let mut harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.settings.max_commands_per_wake = 1;
    harness.start(config());

    // Act
    let first = harness.wake();

    // Assert: the triage ran; the Architect call waits for the next wake, due now.
    assert_eq!(first.phase, Some(Phase::Active(ActivePhase::Planning)));
    assert_eq!(first.next_alarm, Some(T0));
    assert_eq!(harness.model.requests().len(), 0);

    // Act
    let reports = harness.run_to_rest();

    // Assert
    assert!(reports.len() > 10, "each command should take one wake");
    assert_eq!(
        harness
            .snapshot()
            .run
            .as_ref()
            .map(krixis_core::run::Run::phase),
        Some(Phase::Delivered)
    );
}

/// The triage call of a started run, held by the kill switch before it ran: the run is suspended
/// in triage, no decision record was reserved, and the kill switch row checks again after its
/// interval.
fn assert_triage_held(
    harness: &Harness<ReplayClient, krixis_decider::MockDecider>,
    report: &Report,
) {
    assert_eq!(
        report.phase,
        Some(Phase::Suspended(Paused::Active(ActivePhase::Triage)))
    );
    let snapshot = harness.snapshot();
    assert!(snapshot.dispatches.is_empty(), "no call should wait");
    assert_eq!(
        snapshot.context.map(|context| context.records),
        Some(0),
        "the triage call should not have started"
    );
    assert_eq!(
        report.next_alarm,
        Some(Timestamp(T0.0 + 60_000)),
        "the kill switch row checks again after its interval"
    );
}

#[test]
fn the_kill_switch_holds_the_next_call_before_it_runs() {
    // Arrange: the triage call was sent while the switch was off.
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    harness.switch.set(Ok(KillSwitch::On));

    // Act
    let report = harness.wake();

    // Assert
    assert_triage_held(&harness, &report);
}

#[test]
fn a_switch_turned_on_during_a_wake_holds_the_call_before_it_runs() {
    // Arrange: off when the wake starts, on when the loop reads it again before the call.
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    harness
        .switch
        .script([Ok(KillSwitch::Off), Ok(KillSwitch::On)]);

    // Act
    let report = harness.wake();

    // Assert
    assert_triage_held(&harness, &report);
    assert_eq!(
        harness.switch.reads.get(),
        3,
        "start, wake, then before the call"
    );
}

#[test]
fn an_unreadable_kill_switch_counts_as_on() {
    // Arrange
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    harness
        .switch
        .set(Err(SwitchError("the namespace is unreachable".to_owned())));

    // Act
    let report = harness.wake();

    // Assert
    assert_triage_held(&harness, &report);
}

#[test]
fn a_held_call_runs_once_the_kill_switch_is_off_again() {
    // Arrange: the triage call is held. The model has no reply: the run stops at the Architect.
    let harness = Harness::new(ReplayClient::new(Vec::new()), confident_decider());
    harness.start(config());
    harness.switch.set(Ok(KillSwitch::On));
    harness.wake();

    // Act: the kill switch row fires while the switch is still on, then once it is off.
    harness.clock.set(Timestamp(T0.0 + 60_000));
    let still_on = harness.wake();
    harness.switch.set(Ok(KillSwitch::Off));
    harness.clock.set(Timestamp(T0.0 + 120_000));
    let resumed = harness.wake();

    // Assert: still suspended, then the triage ran and the run plans.
    assert_eq!(
        still_on.phase,
        Some(Phase::Suspended(Paused::Active(ActivePhase::Triage)))
    );
    assert_eq!(
        still_on.next_alarm,
        Some(Timestamp(T0.0 + 120_000)),
        "the kill switch row checks again after its interval"
    );
    assert_eq!(
        harness.snapshot().context.map(|context| context.records),
        Some(1),
        "the triage call should have run once"
    );
    assert_eq!(resumed.phase, Some(Phase::Active(ActivePhase::Planning)));
}

#[test]
fn a_wake_starts_no_command_once_its_time_is_spent() {
    // Arrange: each read of the clock takes one minute, and a wake may start commands for three:
    // the reads before the triage take two, the triage takes three more.
    let mut harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.settings.max_wake_ms = 3 * 60 * 1_000;
    harness.start(config());
    harness.clock.tick.set(DurationMs(60_000));

    // Act
    let first = harness.wake();

    // Assert: the triage ran, then the time ran out: the Architect call waits for the next wake.
    assert_eq!(first.phase, Some(Phase::Active(ActivePhase::Planning)));
    assert_eq!(harness.model.requests().len(), 0);
    assert!(
        harness
            .snapshot()
            .dispatches
            .iter()
            .all(|dispatch| dispatch.started.is_none()),
        "the waiting call should not have started"
    );
    assert!(
        first
            .next_alarm
            .is_some_and(|due| due <= harness.clock_now()),
        "the next wake should be due at once: {first:?}"
    );
}
