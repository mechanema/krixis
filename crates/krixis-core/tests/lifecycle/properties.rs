// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Property tests: random sequences of events, valid or not, from the start of a run.
//!
//! Most events answer the last command that the run sent, so that runs go deep into the lifecycle.
//! The others are timers, comments, label removals, a clock that moves both ways, the kill switch,
//! a held call, a report of the stuck-run detector, and events that fit no state.

use core::num::NonZeroU32;

use krixis_core::decision::{PrReviewVerdict, TriageVerdict, Verdict};
use krixis_core::gate::{
    CriticOutcome, Gate, HardGateOutcome, PlanOutcome, PolicyVerdict, PrReviewOutcome,
    TriageOutcome, WatchdogOutcome,
};
use krixis_core::id::{CommandId, EventId, Login, PatchHash, ToolCallId};
use krixis_core::run::{
    Agent, AgentStep, CloseReason, Command, DeciderRequest, EscalationReason, Estimates, Event,
    Input, KillSwitch, Limits, PatchInfo, Paused, PendingStatus, Phase, PhaseKind, Resumer,
    Retries, Run, RunConfig, SandboxReply, SandboxRequest, Start, Timer, ToolCall, Transition,
    TransitionError, transition,
};
use krixis_core::units::{Cost, DurationMs, Timestamp};
use proptest::prelude::{Just, ProptestConfig, Strategy, any};
use proptest::test_runner::TestCaseError;
use proptest::{collection, option, prop_assert, prop_assert_eq, prop_oneof, proptest};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::harness::{REQUESTER, patch_hash, record, run_id};

/// One step of a random sequence.
#[derive(Debug, Clone)]
enum Action {
    /// A result of the last command that the run sent.
    Reply { choice: u8, cost: Option<u8> },
    /// The last command that the run sent failed.
    Fail { cost: Option<u8> },
    /// A timer fires: one that is set, at its due time or early, or any timer when none is.
    Fire { choice: u8 },
    /// A comment, from the requester or from someone else, under one of the two rules.
    Human { requester: bool, maintainer: bool },
    /// The trigger label is removed.
    LabelRemoved,
    /// An event that fits no state: another command, a second intent, another gate, a timer.
    Junk { choice: u8 },
    /// The clock moves forward or back.
    Clock { forward: bool, millis: u32 },
    /// The kill switch is turned on or off.
    KillSwitch(bool),
    /// The Durable Object read the switch on just before it ran the last command that the run sent.
    Hold,
    /// The stuck-run detector reports the run.
    Stuck,
    /// The estimates of the next calls change.
    Estimates {
        model: u16,
        decider: u16,
        sandbox: u16,
    },
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        60 => (any::<u8>(), option::of(0..40_u8))
            .prop_map(|(choice, cost)| Action::Reply { choice, cost }),
        3 => option::of(0..40_u8).prop_map(|cost| Action::Fail { cost }),
        3 => any::<u8>().prop_map(|choice| Action::Fire { choice }),
        2 => (any::<bool>(), any::<bool>())
            .prop_map(|(requester, maintainer)| Action::Human { requester, maintainer }),
        1 => Just(Action::LabelRemoved),
        3 => any::<u8>().prop_map(|choice| Action::Junk { choice }),
        4 => (any::<bool>(), 0..300_000_u32)
            .prop_map(|(forward, millis)| Action::Clock { forward, millis }),
        2 => any::<bool>().prop_map(Action::KillSwitch),
        2 => Just(Action::Hold),
        2 => Just(Action::Stuck),
        2 => (0..60_u16, 0..60_u16, 0..60_u16)
            .prop_map(|(model, decider, sandbox)| Action::Estimates { model, decider, sandbox }),
    ]
}

fn run_config() -> impl Strategy<Value = RunConfig> {
    (
        any::<bool>(),
        200..6_000_u64,
        3_600_000..30_000_000_u64,
        1..=3_u32,
        0..=3_u32,
        0..=2_u32,
    )
        .prop_map(
            |(github_writes, budget, max_duration, plan_attempts, remediation_rounds, retries)| {
                RunConfig {
                    limits: Limits {
                        budget: Cost(budget),
                        max_duration: DurationMs(max_duration),
                        plan_attempts: NonZeroU32::new(plan_attempts).unwrap_or(NonZeroU32::MIN),
                        remediation_rounds,
                    },
                    retries: Retries {
                        max: retries,
                        delay: DurationMs(1_000),
                    },
                    kill_switch_interval: DurationMs(60_000),
                    clarification_deadline: RunConfig::DEFAULT_CLARIFICATION_DEADLINE,
                    github_writes,
                }
            },
        )
}

/// Feeds a random sequence to one run.
struct Driver {
    run: Option<Run>,
    now: Timestamp,
    kill_switch: KillSwitch,
    estimates: Estimates,
    events: u64,
    last_call: Option<Command>,
}

impl Driver {
    fn input(&mut self, event: Event) -> Input {
        self.events += 1;
        Input {
            id: EventId::new(format!("event-{}", self.events)),
            now: self.now,
            kill_switch: self.kill_switch,
            estimates: self.estimates,
            event,
        }
    }

    /// The event of `action`, or `None` when the action only changes the driver.
    fn event(&mut self, action: &Action) -> Option<Event> {
        match *action {
            Action::Reply { choice, cost } => {
                Some(self.reply(choice, cost.map(|cost| Cost(cost.into()))))
            }
            Action::Fail { cost } => Some(Event::CommandFailed {
                command: self.last_id(),
                cost: cost.map(|cost| Cost(cost.into())),
            }),
            Action::Fire { choice } => Some(self.fire(choice)),
            Action::Human {
                requester,
                maintainer,
            } => Some(Event::HumanReplied {
                author: Login::new(if requester { REQUESTER } else { "someone" }),
                rule: if maintainer {
                    Resumer::Maintainer
                } else {
                    Resumer::Requester
                },
            }),
            Action::LabelRemoved => Some(Event::LabelRemoved),
            Action::Junk { choice } => Some(self.junk(choice)),
            Action::Clock { forward, millis } => {
                let millis = u64::from(millis);
                self.now = if forward {
                    self.now.saturating_add(DurationMs(millis))
                } else {
                    Timestamp(self.now.0.saturating_sub(millis))
                };
                None
            }
            Action::KillSwitch(on) => {
                self.kill_switch = if on { KillSwitch::On } else { KillSwitch::Off };
                None
            }
            Action::Hold => Some(Event::CommandHeld {
                command: self.last_id(),
            }),
            Action::Stuck => Some(Event::StuckReported),
            Action::Estimates {
                model,
                decider,
                sandbox,
            } => {
                self.estimates = Estimates {
                    model_call: Cost(model.into()),
                    decider_call: Cost(decider.into()),
                    sandbox_call: Cost(sandbox.into()),
                };
                None
            }
        }
    }

    fn last_id(&self) -> CommandId {
        self.last_call
            .as_ref()
            .and_then(Command::id)
            .unwrap_or(CommandId(0))
    }

    /// A result of the last command that the run sent: mostly one that fits, sometimes one that
    /// does not.
    fn reply(&self, choice: u8, cost: Option<Cost>) -> Event {
        let command = self.last_id();
        match &self.last_call {
            Some(Command::CallModel { agent, .. }) => Event::ModelReplied {
                command,
                cost,
                step: agent_step(*agent, choice),
            },
            Some(Command::CallDecider { request, .. }) => Event::DecisionMade {
                command,
                cost,
                record: Box::new(record(verdict(request, choice))),
            },
            Some(Command::CallSandbox { request, .. }) => Event::SandboxReplied {
                command,
                cost,
                reply: sandbox_reply(request, choice),
            },
            Some(Command::WriteArtifact { .. } | Command::WriteGitHub { .. }) => {
                Event::WriteDone { command }
            }
            Some(
                Command::SetTimer { .. }
                | Command::ClearTimer { .. }
                | Command::UpdateRunIndex { .. },
            )
            | None => Event::WriteDone { command },
        }
    }

    fn fire(&mut self, choice: u8) -> Event {
        let set: Vec<Timer> = Timer::ALL
            .into_iter()
            .filter(|timer| {
                self.run
                    .as_ref()
                    .and_then(|run| run.timer(*timer))
                    .is_some()
            })
            .collect();
        let timer = if set.is_empty() {
            Timer::ALL[usize::from(choice) % Timer::ALL.len()]
        } else {
            set[usize::from(choice) % set.len()]
        };
        // Alarms run late, never early, but a timer that fires early must not break the run either.
        if choice.is_multiple_of(4)
            && let Some(due) = self.run.as_ref().and_then(|run| run.timer(timer))
        {
            self.now = self.now.max(due);
        }
        Event::TimerFired { timer }
    }

    fn junk(&self, choice: u8) -> Event {
        match choice % 4 {
            0 => Event::ModelReplied {
                command: CommandId(u64::from(choice) + 10_000),
                cost: None,
                step: AgentStep::CodeWritten,
            },
            1 => Event::IntentReceived(Start {
                run_id: run_id(),
                requester: Login::new(REQUESTER),
                config: self.run.as_ref().map_or_else(
                    || RunConfig {
                        limits: Limits::new(Cost(1), DurationMs(1)),
                        retries: Retries {
                            max: 0,
                            delay: DurationMs(1),
                        },
                        kill_switch_interval: DurationMs(1),
                        clarification_deadline: DurationMs(1),
                        github_writes: false,
                    },
                    |run| *run.config(),
                ),
            }),
            2 => Event::DecisionMade {
                command: self.last_id(),
                cost: None,
                record: Box::new(record(Verdict::ToolWatchdog(WatchdogOutcome::Allow))),
            },
            _ => Event::TimerFired {
                timer: Timer::ALL[usize::from(choice / 4) % Timer::ALL.len()],
            },
        }
    }
}

fn agent_step(agent: Agent, choice: u8) -> AgentStep {
    if choice == u8::MAX {
        // The end of turn of another agent.
        return AgentStep::PlanWritten;
    }
    if choice.is_multiple_of(4) {
        let policies = [
            PolicyVerdict::Allow,
            PolicyVerdict::Review,
            PolicyVerdict::Deny,
        ];
        let calls = (0..(choice / 4) % 4)
            .map(|index| ToolCall {
                id: ToolCallId::new(format!("tool-{index}")),
                policy: policies[usize::from(choice.wrapping_add(index)) % policies.len()],
            })
            .collect();
        return AgentStep::ToolCalls(calls);
    }
    match agent {
        Agent::Architect => AgentStep::PlanWritten,
        Agent::Coder => AgentStep::CodeWritten,
        Agent::Critic if choice.is_multiple_of(3) => AgentStep::Reviewed(CriticOutcome::Changes),
        Agent::Critic => AgentStep::Reviewed(CriticOutcome::Approve),
    }
}

fn verdict(request: &DeciderRequest, choice: u8) -> Verdict {
    if choice == u8::MAX {
        // The verdict of another gate.
        return Verdict::Plan(PlanOutcome::Pass);
    }
    let pick = usize::from(choice);
    match request {
        DeciderRequest::Triage => {
            let outcomes = [
                TriageOutcome::Light,
                TriageOutcome::Full,
                TriageOutcome::Light,
                TriageOutcome::Full,
                TriageOutcome::Light,
                TriageOutcome::Clarify,
                TriageOutcome::Full,
                TriageOutcome::Escalate,
            ];
            Verdict::Triage(TriageVerdict {
                outcome: outcomes[pick % outcomes.len()],
                security_mark: choice >= 128,
            })
        }
        DeciderRequest::Plan { .. } => {
            let outcomes = [
                PlanOutcome::Pass,
                PlanOutcome::Pass,
                PlanOutcome::Revise,
                PlanOutcome::Pass,
                PlanOutcome::Pass,
                PlanOutcome::Escalate,
            ];
            Verdict::Plan(outcomes[pick % outcomes.len()])
        }
        DeciderRequest::ToolWatchdog { .. } => {
            let outcomes = [
                WatchdogOutcome::Allow,
                WatchdogOutcome::Deny,
                WatchdogOutcome::Allow,
            ];
            Verdict::ToolWatchdog(outcomes[pick % outcomes.len()])
        }
        DeciderRequest::PrReview { .. } => {
            let outcomes = [
                PrReviewOutcome::Ready,
                PrReviewOutcome::Fix,
                PrReviewOutcome::Draft,
                PrReviewOutcome::Ready,
                PrReviewOutcome::Fix,
                PrReviewOutcome::Ready,
                PrReviewOutcome::Escalate,
            ];
            Verdict::PrReview(PrReviewVerdict {
                outcome: outcomes[pick % outcomes.len()],
                highlighted: Vec::new(),
                unchecked: Vec::new(),
            })
        }
    }
}

fn sandbox_reply(request: &SandboxRequest, choice: u8) -> SandboxReply {
    match request {
        SandboxRequest::Tool { .. } => SandboxReply::Tool,
        SandboxRequest::HardGate(_) if choice.is_multiple_of(8) => {
            SandboxReply::HardGate(HardGateOutcome::Fail)
        }
        SandboxRequest::HardGate(_) => SandboxReply::HardGate(HardGateOutcome::Pass),
        SandboxRequest::Patch { .. } => SandboxReply::Patch(PatchInfo {
            // A few hashes only, so that a patch repeats now and then. Seed 0 is the empty patch.
            hash: match choice % 40 {
                0 => PatchHash::EMPTY,
                seed => patch_hash(seed),
            },
            final_diff: if choice.is_multiple_of(11) {
                HardGateOutcome::Fail
            } else {
                HardGateOutcome::Pass
            },
        }),
    }
}

/// The estimate that the run checked before it sent `command`, if the command is metered.
const fn estimate(command: &Command, estimates: &Estimates) -> Option<Cost> {
    match command {
        Command::CallModel { .. } => Some(estimates.model_call),
        Command::CallDecider { .. } => Some(estimates.decider_call),
        Command::CallSandbox { .. } => Some(estimates.sandbox_call),
        _ => None,
    }
}

/// The outcome `escalate` of a decision gate, if the event carries one.
fn escalate_outcome(event: &Event) -> Option<Gate> {
    let Event::DecisionMade { record, .. } = event else {
        return None;
    };
    match &record.verdict {
        Verdict::Triage(verdict) if verdict.outcome == TriageOutcome::Escalate => {
            Some(Gate::Triage)
        }
        Verdict::Plan(PlanOutcome::Escalate) => Some(Gate::Plan),
        Verdict::PrReview(verdict) if verdict.outcome == PrReviewOutcome::Escalate => {
            Some(Gate::PrReview)
        }
        _ => None,
    }
}

/// Checks the invariants of one transition.
fn check(
    before: &Run,
    input: &Input,
    result: &Result<Transition, TransitionError>,
) -> Result<(), TestCaseError> {
    let Ok(next) = result else {
        // A rejected event leaves the state as it was: the driver keeps `before`.
        return Ok(());
    };
    let run = &next.state;
    let phase = run.phase();
    let config = run.config();

    // No event leaves a terminal state.
    if before.phase().is_terminal() {
        prop_assert_eq!(phase, before.phase());
    }

    // A run reaches `Closed` only by a label removal, an unanswered question, or a question stored
    // while GitHub writes are off. Every other stop that a gate or a limit decides is `Escalated`.
    if phase != before.phase() {
        match phase {
            Phase::Closed(CloseReason::LabelRemoved) => {
                prop_assert_eq!(&input.event, &Event::LabelRemoved)
            }
            Phase::Closed(CloseReason::Unanswered) => prop_assert_eq!(
                &input.event,
                &Event::TimerFired {
                    timer: Timer::ClarificationDeadline
                }
            ),
            Phase::Closed(CloseReason::QuestionStored) => {
                prop_assert!(
                    !config.github_writes,
                    "a stored question means GitHub writes are off"
                );
                prop_assert!(
                    matches!(input.event, Event::WriteDone { .. }),
                    "the question was stored"
                );
            }
            Phase::Delivered => prop_assert!(
                matches!(input.event, Event::WriteDone { .. }),
                "the patch was stored"
            ),
            _ => {}
        }
    }
    if let (Phase::Active(_), Some(gate)) = (before.phase(), escalate_outcome(&input.event)) {
        prop_assert_eq!(phase, Phase::Escalated(EscalationReason::Gate(gate)));
    }

    // Only the report of the detector escalates a stuck run, and the run decides: a run that is not
    // stuck stays as it was.
    if phase == Phase::Escalated(EscalationReason::Stuck) && phase != before.phase() {
        prop_assert_eq!(&input.event, &Event::StuckReported);
    }
    if input.event == Event::StuckReported {
        if before.is_stuck(input.now) {
            prop_assert_eq!(phase, Phase::Escalated(EscalationReason::Stuck));
        } else {
            prop_assert_eq!(
                run,
                before,
                "a report on a run that is not stuck changes nothing"
            );
        }
    }

    // A held call applies only while the switch is on, and suspends an active run.
    if matches!(input.event, Event::CommandHeld { .. }) {
        prop_assert_eq!(input.kill_switch, KillSwitch::On);
        if let Phase::Active(active) = before.phase() {
            prop_assert_eq!(phase, Phase::Suspended(Paused::Active(active)));
        }
        prop_assert_eq!(pending_status(run), Some(PendingStatus::Held));
    }

    // The run sends at most one command that waits for a result, and never passes the budget with
    // an estimate.
    let calls: Vec<&Command> = next
        .commands
        .iter()
        .filter(|command| command.id().is_some())
        .collect();
    prop_assert!(
        calls.len() <= 1,
        "at most one call per transition: {:?}",
        calls
    );
    for call in &calls {
        if let Some(estimate) = estimate(call, &input.estimates) {
            prop_assert!(
                run.spent().saturating_add(estimate) <= config.limits.budget,
                "{:?} passes the budget",
                call
            );
        }
    }

    prop_assert!(
        run.plan_attempts() <= config.limits.plan_attempts.get(),
        "too many plans"
    );
    prop_assert!(
        run.remediation_rounds() <= config.limits.remediation_rounds,
        "too many rounds"
    );

    // Each kind of state keeps its timers and its pending command.
    let pending = run.pending().map(|pending| pending.status);
    let duration = run.timer(Timer::Duration).is_some();
    let deadline = run.timer(Timer::ClarificationDeadline).is_some();
    let kill_switch = run.timer(Timer::KillSwitch).is_some();
    match phase {
        Phase::Active(_) => {
            prop_assert!(
                matches!(pending, Some(PendingStatus::Sent | PendingStatus::Retrying)),
                "an active run always has work in flight"
            );
            prop_assert!(
                duration && !deadline && !kill_switch,
                "an active run counts its time"
            );
        }
        Phase::AwaitingHuman => {
            prop_assert!(
                pending.is_none() && deadline && !duration,
                "a waiting run sends nothing"
            );
        }
        Phase::Suspended(Paused::Active(_)) => {
            prop_assert_eq!(pending, Some(PendingStatus::Held));
            prop_assert!(
                kill_switch && !duration,
                "a suspended run checks the switch, and its time stops"
            );
        }
        Phase::Suspended(Paused::AwaitingHuman) => {
            prop_assert!(
                pending.is_none() && kill_switch && !duration,
                "a suspended run sends nothing"
            );
        }
        Phase::Delivered | Phase::Escalated(_) | Phase::Closed(_) => {
            prop_assert_eq!(phase.kind(), PhaseKind::Terminal);
            prop_assert!(!duration && !deadline, "a terminal run counts no time");
        }
    }

    // A state change raises the revision by one, and asks for one row of the run index, with that
    // revision and the time of the event. Any other transition keeps the revision and the time, and
    // asks for no row, except a report of the detector, which asks for the row of the state again.
    // One revision always has one row: the index cannot hold two rows of one revision.
    let rows: Vec<(Phase, u64, Timestamp)> = next
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::UpdateRunIndex {
                phase,
                revision,
                changed_at,
            } => Some((*phase, *revision, *changed_at)),
            _ => None,
        })
        .collect();
    let row = (phase, run.revision(), run.changed_at());
    if phase == before.phase() {
        prop_assert_eq!(run.revision(), before.revision());
        prop_assert_eq!(run.changed_at(), before.changed_at());
        if input.event == Event::StuckReported {
            prop_assert_eq!(rows, vec![row]);
        } else {
            prop_assert!(rows.is_empty(), "no state change, no row: {rows:?}");
        }
    } else {
        prop_assert_eq!(run.revision(), before.revision() + 1);
        prop_assert_eq!(run.changed_at(), input.now);
        prop_assert_eq!(rows, vec![row]);
    }

    // The Durable Object stores the state with the pending commands, and the event it applied: each
    // serializes, and reads back the same.
    prop_assert_eq!(&round_trip(run)?, run);
    prop_assert_eq!(&round_trip(&next.commands)?, &next.commands);
    prop_assert_eq!(&round_trip(input)?, input);
    Ok(())
}

/// Where the pending command of `run` is, if it has one.
fn pending_status(run: &Run) -> Option<PendingStatus> {
    run.pending().map(|pending| pending.status)
}

/// Writes `value` as JSON, and reads it back.
fn round_trip<T: Serialize + DeserializeOwned>(value: &T) -> Result<T, TestCaseError> {
    let json =
        serde_json::to_string(value).map_err(|error| TestCaseError::fail(error.to_string()))?;
    serde_json::from_str(&json).map_err(|error| TestCaseError::fail(error.to_string()))
}

/// Starts a run with `config`, applies `actions` one by one, and checks each transition.
fn run_sequence(config: RunConfig, actions: &[Action]) -> Result<(), TestCaseError> {
    let mut driver = Driver {
        run: None,
        now: Timestamp(1_000_000),
        kill_switch: KillSwitch::Off,
        estimates: Estimates {
            model_call: Cost(10),
            decider_call: Cost(5),
            sandbox_call: Cost(2),
        },
        events: 0,
        last_call: None,
    };
    let start = driver.input(Event::IntentReceived(Start {
        run_id: run_id(),
        requester: Login::new(REQUESTER),
        config,
    }));
    let started =
        transition(None, &start).map_err(|error| TestCaseError::fail(error.to_string()))?;
    driver.last_call = started
        .commands
        .iter()
        .find(|command| command.id().is_some())
        .cloned();
    driver.run = Some(started.state);

    for action in actions {
        let Some(event) = driver.event(action) else {
            continue;
        };
        let input = driver.input(event);
        let before = driver
            .run
            .clone()
            .ok_or_else(|| TestCaseError::fail("the run should exist"))?;
        let result = transition(Some(&before), &input);
        check(&before, &input, &result)?;
        if let Ok(next) = result {
            if let Some(call) = next.commands.iter().find(|command| command.id().is_some()) {
                driver.last_call = Some(call.clone());
            }
            driver.run = Some(next.state);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn random_event_sequences_keep_the_invariants(
        config in run_config(),
        actions in collection::vec(action(), 1..150),
    ) {
        run_sequence(config, &actions)?;
    }
}
