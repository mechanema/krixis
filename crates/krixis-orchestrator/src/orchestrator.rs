// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The loop: load, drop an event already applied, apply, store, run, feed back.

use alloc::borrow::ToOwned;
use alloc::vec::Vec;

use krixis_agent::messages::Usage;
use krixis_agent::prompt::system_prompt;
use krixis_agent::tool::Tool;
use krixis_agent::{Conversation, ModelClient};
use krixis_core::audit::TransitionRecord;
use krixis_core::decision::DecisionRecord;
use krixis_core::id::{EventId, RunId};
use krixis_core::run::{
    Agent, Command, Estimates, Event, Input, KillSwitch, PendingStatus, Phase, Run, Start,
    Transition, transition,
};
use krixis_core::units::{DurationMs, Timestamp};
use krixis_decider::{Decider, SystemOneTransport};

use crate::agent_context::Unstored;
use crate::context::{CommandError, RunContext};
use crate::error::LoopError;
use crate::github::GitHubWriter;
use crate::index::IndexRow;
use crate::intent::Intent;
use crate::layout;
use crate::ports::{ArtifactStore, Clock, CrateRegistry, KillSwitchSource, Sandbox};
use crate::prefetch::CrateFetch;
use crate::settings::Settings;
use crate::shadow::ShadowCall;
use crate::store::{
    Attempt, Commit, Dispatch, Row, RunStore, ScheduleChange, Slot, Snapshot, Started, StoreError,
};
use crate::trail::{AuditTrail, Chain};

/// The ports of the loop: everything it reads and calls, brought by the host.
#[derive(Debug)]
pub struct Ports<'a, S, M, X, D, A, C, G, K, T, R, H> {
    /// The storage of the run.
    pub store: &'a S,
    /// The model of the agents: [`GatewayClient`](crate::gateway::GatewayClient) in the Worker,
    /// [`ReplayClient`](krixis_agent::ReplayClient) in the tests and the local runner.
    pub model: &'a M,
    /// The sandbox agent of the run.
    pub sandbox: &'a X,
    /// The Decision Model of the decision gates.
    pub decider: &'a D,
    /// The store of the run artifacts.
    pub artifacts: &'a A,
    /// The clock.
    pub clock: &'a C,
    /// The GitHub calls of the run, behind their check point (issue #14): the question, the
    /// notice, the commit and the pull request, and the reads of the base and the tarball of the
    /// run (issue #7). A host without a GitHub App passes [`NoGitHub`](crate::github::NoGitHub).
    pub github: &'a G,
    /// The global kill switch (issue #16): the Workers KV namespace in the Worker,
    /// [`FixedSwitch`](crate::ports::FixedSwitch) in the tests and the local runner.
    pub switch: &'a K,
    /// The audit trail of the runs (issue #17): the `audit/` prefix of the R2 bucket in the
    /// Worker, a directory in the local runner, [`MemoryTrail`](crate::trail::MemoryTrail) in the
    /// tests.
    pub trail: &'a T,
    /// The registry of the crates of the lockfile (issue #51): crates.io through the `fetch` of
    /// the runtime in the Worker. The crate prefetch reads it only for a sandbox that starts
    /// empty: the local runner passes [`NoRegistry`](crate::prefetch::NoRegistry).
    pub registry: &'a R,
    /// The model of the shadow deciders of the decision gates (issue #95): the Workers AI binding
    /// in the Worker. A host with no shadow decider passes [`NoShadow`](crate::shadow::NoShadow).
    /// The loop calls it only for a gate whose settings name a shadow decider.
    pub shadow: &'a H,
}

/// What one call of the loop did, for the logs of the host.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// The run, once it exists.
    pub run_id: Option<RunId>,
    /// The state of the run after the call, once it exists.
    pub phase: Option<Phase>,
    /// When the alarm is due: the earliest row of the schedule table.
    pub next_alarm: Option<Timestamp>,
    /// The state changes, in order.
    pub phase_changes: Vec<Phase>,
    /// The rows of the run index that the state machine asked for, in order (`UpdateRunIndex`):
    /// one per state change, and the row of the current state again on a report of the
    /// stuck-run detector, which is no change. The host writes the last one: it holds the latest
    /// state, and replaces the others (see [`RunIndex`](crate::RunIndex)).
    pub index_rows: Vec<IndexRow>,
    /// The events dropped: applied before, or rejected by the state machine.
    pub dropped: Vec<String>,
    /// The attempts of commands that failed, and why.
    pub failures: Vec<CommandError>,
    /// The records of the audit trail that could not be appended, and why. They stay in the outbox
    /// of the run, and a later wake appends them: the host logs [`TRAIL_ALERT`] for each.
    pub trail_errors: Vec<String>,
    /// The tool outputs and hard gate logs that R2 did not take (issue #22). The model read their
    /// preview, and the run went on: the host logs [`CONTEXT_ALERT`](crate::CONTEXT_ALERT) for each.
    pub unstored: Vec<Unstored>,
    /// The downloads of crates of the crate prefetch (issue #51), whatever their outcome. The
    /// host logs one line for each, with the run: never a byte of a body.
    pub crate_fetches: Vec<CrateFetch>,
    /// The calls of the shadow deciders (issue #95), whatever their outcome. The host logs
    /// [`SHADOW_LOG`](crate::shadow::SHADOW_LOG) for each: a failure fails nothing in the run.
    pub shadows: Vec<ShadowCall>,
}

/// The alert of a record of the audit trail that could not be appended (issue #17).
pub const TRAIL_ALERT: &str = "krixis.audit_trail.unwritten";

/// How long the loop waits before it appends the outbox of the audit trail again: one minute.
pub const TRAIL_RETRY: DurationMs = DurationMs(60_000);

/// The loop of one run, over its [`Ports`] and its [`Settings`].
///
/// It holds no state of its own: every call reads the state from the storage, and stores what it
/// does before it calls anything else. The host may build one per event.
///
/// Only [`wake`](Self::wake) runs commands, and the host runs one wake at a time: in the run's
/// Durable Object, the alarm handler. [`start`](Self::start) and [`deliver`](Self::deliver) apply an
/// event and store it, then the host sets the alarm to [`next_alarm`](Self::next_alarm).
#[derive(Debug)]
pub struct Orchestrator<'a, S, M, X, D, A, C, G, K, T, R, H> {
    pub(crate) ports: Ports<'a, S, M, X, D, A, C, G, K, T, R, H>,
    pub(crate) settings: &'a Settings,
}

/// The outcome of one attempt of a command.
#[expect(
    clippy::large_enum_variant,
    reason = "short-lived, one at a time: boxing would allocate for every command"
)]
pub(crate) enum Outcome {
    /// The attempt ended: its event, and the changes it brings to the stored rows.
    Done {
        /// The event that the attempt feeds back.
        event: Event,
        /// The changes, stored with the event.
        staged: Staged,
        /// Why the attempt failed, when the event is `CommandFailed`.
        error: Option<CommandError>,
        /// The tool output or the hard gate log of the attempt that R2 did not take.
        unstored: Option<Unstored>,
        /// The call of the shadow decider of the attempt, for a `CallDecider` of a gate that has
        /// one.
        shadow: Option<ShadowCall>,
    },
    /// A sandbox job still runs: the next wake polls it.
    Running,
}

impl Outcome {
    /// The outcome, with `failed`, a tool output or a hard gate log that R2 did not take.
    pub(crate) fn with_unstored(mut self, failed: Option<Unstored>) -> Self {
        if let Self::Done { unstored, .. } = &mut self {
            *unstored = failed;
        }
        self
    }

    /// The outcome, with the call of the shadow decider of the attempt.
    pub(crate) fn with_shadow(mut self, call: Option<ShadowCall>) -> Self {
        if let Self::Done { shadow, .. } = &mut self {
            *shadow = call;
        }
        self
    }
}

/// The changes that an attempt brings to the stored rows. They are stored in the commit that
/// applies its event, never alone: a replay would otherwise find a conversation ahead of its run.
#[derive(Debug, Default)]
pub(crate) struct Staged {
    /// The conversation that the attempt changed.
    pub(crate) conversation: Option<Conversation>,
    /// The new context of the run.
    pub(crate) context: Option<RunContext>,
}

/// An event on its way into the state machine.
struct Applying {
    id: EventId,
    event: Event,
    staged: Staged,
    /// The attempt whose outcome the event is.
    finished: Option<Attempt>,
    /// The row of the schedule table that fired the event.
    fired: Option<Slot>,
}

impl<'a, S, M, X, D, A, C, G, K, T, R, H> Orchestrator<'a, S, M, X, D, A, C, G, K, T, R, H>
where
    S: RunStore,
    M: ModelClient,
    X: Sandbox,
    D: Decider,
    A: ArtifactStore,
    C: Clock,
    G: GitHubWriter,
    K: KillSwitchSource,
    T: AuditTrail,
    R: CrateRegistry,
    H: SystemOneTransport,
{
    /// The loop of the run that `ports.store` holds.
    #[must_use]
    pub const fn new(
        ports: Ports<'a, S, M, X, D, A, C, G, K, T, R, H>,
        settings: &'a Settings,
    ) -> Self {
        Self { ports, settings }
    }

    /// Starts a run: writes `intent.json` to the artifact store, then applies `IntentReceived`
    /// with the intent as the context of the run.
    ///
    /// A run that exists drops the event: the state machine rejects a second start, and the
    /// artifact store keeps the first `intent.json`.
    ///
    /// # Errors
    ///
    /// Returns a [`LoopError`] when the intent names another run than `start`, when `intent.json`
    /// or the commit cannot be stored. The event is not applied then.
    pub async fn start(
        &self,
        id: EventId,
        intent: Intent,
        start: Start,
    ) -> Result<Report, LoopError> {
        if intent.run_id != start.run_id {
            return Err(LoopError::RunMismatch {
                intent: intent.run_id,
                start: start.run_id,
            });
        }
        let mut report = Report::default();
        if self.ports.store.is_applied(&id)? {
            report
                .dropped
                .push(format!("event {id} was already applied"));
            return self.finish(report);
        }
        let body = serde_json::to_vec(&intent).map_err(StoreError::from)?;
        self.ports
            .artifacts
            .put(&layout::intent(&intent.run_id), body)
            .await
            .map_err(LoopError::Intent)?;
        let applying = Applying {
            id,
            event: Event::IntentReceived(start),
            staged: Staged {
                conversation: None,
                context: Some(RunContext::new(intent)),
            },
            finished: None,
            fired: None,
        };
        let kill_switch = self.kill_switch().await;
        self.apply(&mut report, applying, kill_switch)?;
        self.flush_trail(&mut report).await?;
        self.retry_trail()?;
        self.finish(report)
    }

    /// Applies an event of the queue consumer, such as `HumanReplied` or `LabelRemoved`, or of the
    /// stuck-run detector, `StuckReported`, and stores it. It runs no command: the host sets the
    /// alarm, and the wake runs them.
    ///
    /// # Errors
    ///
    /// Returns a [`LoopError`] when the commit cannot be stored, or for `IntentReceived`, which
    /// goes through [`start`](Self::start).
    pub async fn deliver(&self, id: EventId, event: Event) -> Result<Report, LoopError> {
        if matches!(event, Event::IntentReceived(_)) {
            return Err(LoopError::StartWithoutIntent);
        }
        let kill_switch = self.kill_switch().await;
        let mut report = Report::default();
        let applying = Applying {
            id,
            event,
            staged: Staged::default(),
            finished: None,
            fired: None,
        };
        self.apply(&mut report, applying, kill_switch)?;
        self.flush_trail(&mut report).await?;
        self.retry_trail()?;
        self.finish(report)
    }

    /// The alarm: fires the due timers, settles the attempts that started before this wake, runs
    /// the commands that wait, and sets the next wake.
    ///
    /// The host runs one wake at a time. Every attempt that started before a wake is either a
    /// sandbox job, which the wake polls, or an attempt that a crash cut: see [the crate
    /// documentation](crate) for how the wake settles it.
    ///
    /// # Errors
    ///
    /// Returns a [`LoopError`] when a commit cannot be stored. Everything up to the last stored
    /// commit holds, and the next wake goes on from there.
    pub async fn wake(&self) -> Result<Report, LoopError> {
        let mut report = Report::default();
        let began = self.ports.clock.now();
        let kill_switch = self.kill_switch().await;
        self.fire_timers(&mut report, kill_switch)?;
        self.settle_started(&mut report, kill_switch).await?;
        self.run_waiting(&mut report, kill_switch, began).await?;
        self.flush_trail(&mut report).await?;
        self.reschedule()?;
        self.finish(report)
    }

    /// When the alarm is due: the earliest row of the schedule table, or `None` when no row is
    /// set.
    ///
    /// # Errors
    ///
    /// Returns a [`LoopError`] when the storage fails.
    pub fn next_alarm(&self) -> Result<Option<Timestamp>, LoopError> {
        Ok(self.ports.store.load()?.next_alarm())
    }

    /// The kill switch, now: see [`read_switch`].
    async fn kill_switch(&self) -> KillSwitch {
        read_switch(self.ports.switch).await
    }

    fn finish(&self, mut report: Report) -> Result<Report, LoopError> {
        let snapshot = self.ports.store.load()?;
        report.run_id = snapshot.run.as_ref().map(|run| run.run_id().clone());
        report.phase = snapshot.run.as_ref().map(Run::phase);
        report.next_alarm = snapshot.next_alarm();
        Ok(report)
    }

    // Steps 1 to 3: load, drop, apply, store.

    /// Applies one event, and stores the new state with its pending commands, its timers and the
    /// staged changes, in one commit. A rejected event is dropped: the commit stores only its id,
    /// and removes its attempt or its timer row.
    fn apply(
        &self,
        report: &mut Report,
        applying: Applying,
        kill_switch: KillSwitch,
    ) -> Result<(), LoopError> {
        let store = self.ports.store;
        if store.is_applied(&applying.id)? {
            report
                .dropped
                .push(format!("event {} was already applied", applying.id));
            return Ok(());
        }
        let snapshot = store.load()?;
        let prior = snapshot.run.as_ref().map(Run::revision);
        let now = self.ports.clock.now();
        let mut chain = Chain::new(snapshot.chain.clone());
        let input = Input {
            id: applying.id.clone(),
            now,
            kill_switch,
            estimates: self.estimates(&snapshot),
            event: applying.event,
        };
        let mut commit = Commit {
            applied: Some(applying.id),
            finished: applying.finished,
            ..Commit::default()
        };
        if let Some(slot) = applying.fired {
            commit.schedule.push(ScheduleChange::Clear(slot));
        }
        match transition(snapshot.run.as_ref(), &input) {
            Ok(Transition { state, commands }) => {
                for command in commands {
                    match command {
                        Command::SetTimer { timer, due } => {
                            commit.schedule.push(ScheduleChange::Set(Row {
                                slot: Slot::Timer(timer),
                                due,
                            }));
                        }
                        Command::ClearTimer { timer } => {
                            commit
                                .schedule
                                .push(ScheduleChange::Clear(Slot::Timer(timer)));
                        }
                        Command::UpdateRunIndex {
                            phase,
                            revision,
                            changed_at,
                        } => {
                            // A row at the revision of the stored state is the row of a report of
                            // the detector, written again: no change.
                            if prior.is_none_or(|prior| revision > prior) {
                                tracing::info!(run = %state.run_id(), phase = phase.name(), revision, "the run changed state");
                                report.phase_changes.push(phase);
                            }
                            let context = applying
                                .staged
                                .context
                                .as_ref()
                                .or(snapshot.context.as_ref());
                            report.index_rows.push(index_row(
                                &state,
                                context,
                                Change {
                                    phase,
                                    revision,
                                    changed_at,
                                },
                            ));
                        }
                        other => {
                            if let Some(id) = other.id() {
                                let number = state
                                    .pending()
                                    .filter(|pending| pending.id == id)
                                    .map_or(0, |pending| pending.failures);
                                commit.dispatched.push(Dispatch {
                                    attempt: Attempt {
                                        command: id,
                                        number,
                                    },
                                    command: other,
                                    started: None,
                                });
                            }
                        }
                    }
                }
                if !commit.dispatched.is_empty() {
                    commit.schedule.push(ScheduleChange::Set(Row {
                        slot: Slot::Wake,
                        due: now,
                    }));
                }
                // The records of the commit: the decision that the event carries, then the state
                // change it made, if any.
                let decision = decision_of(&input.event);
                if let Some(record) = decision {
                    chain.decision(record).map_err(LoopError::Audit)?;
                }
                if prior.unwrap_or(0) < state.revision() {
                    chain
                        .transition(TransitionRecord {
                            run_id: state.run_id().clone(),
                            revision: state.revision(),
                            from: snapshot.run.as_ref().map(Run::phase),
                            to: state.phase(),
                            event: input.id.clone(),
                            event_kind: input.event.kind(),
                            decision: decision.map(|record| record.seq),
                            cost: state.spent(),
                            changed_at: now,
                            prev_hash: None,
                        })
                        .map_err(LoopError::Audit)?;
                }
                commit.run = Some(state);
                commit.context = applying.staged.context;
                commit.conversations = applying.staged.conversation.into_iter().collect();
            }
            Err(error) => {
                tracing::warn!(event = %input.id, %error, "the state machine rejected the event");
                report
                    .dropped
                    .push(format!("event {} was rejected: {error}", input.id));
                // A decision that the run no longer waits for was still made, and paid for: its
                // record joins the trail, with no state change.
                if let (Some(record), Some(_)) = (decision_of(&input.event), &snapshot.run) {
                    chain.decision(record).map_err(LoopError::Audit)?;
                }
            }
        }
        if let Some((head, appended)) = chain.into_parts() {
            commit.chain = Some(head);
            commit.appended = appended;
        }
        store.commit(&commit)?;
        Ok(())
    }

    // The audit trail.

    /// Appends each record of the outbox to the audit trail, in the order of the chain, then
    /// removes the appended ones from the outbox. A record that cannot be appended stays, and its
    /// error goes to [`Report::trail_errors`]. The chain is in the records, not in the order of
    /// the appends, so the records after it are still appended.
    async fn flush_trail(&self, report: &mut Report) -> Result<(), LoopError> {
        let unflushed = self.ports.store.load()?.unflushed;
        let mut flushed = Vec::new();
        for entry in unflushed {
            if let Err(error) = self
                .ports
                .trail
                .append(&entry.key, entry.body.as_bytes())
                .await
            {
                tracing::error!(alert = TRAIL_ALERT, key = %entry.key, %error, "a record of the audit trail was not written");
                report.trail_errors.push(error.to_string());
                continue;
            }
            flushed.push(entry.key);
        }
        if !flushed.is_empty() {
            self.ports.store.commit(&Commit {
                flushed,
                ..Commit::default()
            })?;
        }
        Ok(())
    }

    /// Sets the wake row for a record left in the outbox: after [`TRAIL_RETRY`], unless the row is
    /// due sooner. A [`TrailError::Conflict`](crate::trail::TrailError::Conflict) stays too: each retry logs its alert again, until an
    /// operator looks into it.
    fn retry_trail(&self) -> Result<(), LoopError> {
        let snapshot = self.ports.store.load()?;
        let Some(due) = self.trail_retry(&snapshot) else {
            return Ok(());
        };
        if snapshot.due(Slot::Wake).is_some_and(|set| set <= due) {
            return Ok(());
        }
        self.ports.store.commit(&Commit {
            schedule: Vec::from([ScheduleChange::Set(Row {
                slot: Slot::Wake,
                due,
            })]),
            ..Commit::default()
        })?;
        Ok(())
    }

    /// When a wake should append the outbox again, if it holds a record.
    fn trail_retry(&self, snapshot: &Snapshot) -> Option<Timestamp> {
        (!snapshot.unflushed.is_empty()).then(|| self.ports.clock.now().saturating_add(TRAIL_RETRY))
    }

    /// The estimates of the next calls, checked against the budget before each call.
    ///
    /// The estimate of a model call is an upper bound: the largest request of the three agents, in
    /// bytes, plus the margin of the settings, at the input price (a token is at least one byte),
    /// and the maximum output at the output price.
    fn estimates(&self, snapshot: &Snapshot) -> Estimates {
        let prompt = [Agent::Architect, Agent::Coder, Agent::Critic]
            .into_iter()
            .map(|agent| request_bytes(agent, snapshot.conversation(agent)))
            .max()
            .unwrap_or(0)
            .saturating_add(self.settings.prompt_margin_bytes);
        let usage = Usage {
            input_tokens: prompt,
            output_tokens: u64::from(self.settings.model.max_tokens),
            ..Usage::default()
        };
        Estimates {
            model_call: self.settings.prices.cost(&usage),
            // A gate with a shadow decider pays both calls: the bound holds the largest shadow
            // estimate (issue #95).
            decider_call: self
                .settings
                .decider_estimate
                .saturating_add(self.settings.deciders.shadow_estimate()),
            sandbox_call: self.settings.sandbox.estimate(),
        }
    }

    // The schedule table.

    /// Fires each timer row that is due, in the order of their due times.
    fn fire_timers(&self, report: &mut Report, kill_switch: KillSwitch) -> Result<(), LoopError> {
        let now = self.ports.clock.now();
        let mut due: Vec<Row> = self
            .ports
            .store
            .load()?
            .schedule
            .into_iter()
            .filter(|row| matches!(row.slot, Slot::Timer(_)) && row.due <= now)
            .collect();
        due.sort_by_key(|row| row.due);
        for row in due {
            let Slot::Timer(timer) = row.slot else {
                continue;
            };
            // An earlier timer of this wake may have moved or cleared the row.
            if self.ports.store.load()?.due(row.slot) != Some(row.due) {
                continue;
            }
            let applying = Applying {
                id: EventId::new(format!("timer-{}-{}", row.slot.name(), row.due)),
                event: Event::TimerFired { timer },
                staged: Staged::default(),
                finished: None,
                fired: Some(row.slot),
            };
            if self.ports.store.is_applied(&applying.id)? {
                // The row was set again with a due time that already fired.
                self.ports.store.commit(&Commit {
                    schedule: Vec::from([ScheduleChange::Clear(row.slot)]),
                    ..Commit::default()
                })?;
                continue;
            }
            self.apply(report, applying, kill_switch)?;
        }
        Ok(())
    }

    /// Sets the wake row: now when a command waits to run, after the poll interval when a sandbox
    /// job runs or a record of the audit trail waits to be appended, and no row otherwise.
    fn reschedule(&self) -> Result<(), LoopError> {
        let snapshot = self.ports.store.load()?;
        let now = self.ports.clock.now();
        let waiting = snapshot
            .dispatches
            .iter()
            .any(|dispatch| dispatch.started.is_none());
        let polling = snapshot.dispatches.iter().any(|dispatch| {
            dispatch
                .started
                .as_ref()
                .is_some_and(|started| started.job.is_some())
        });
        let due = if waiting {
            Some(now)
        } else if polling {
            Some(now.saturating_add(DurationMs(self.settings.sandbox.poll_interval_ms)))
        } else {
            self.trail_retry(&snapshot)
        };
        if snapshot.due(Slot::Wake) == due {
            return Ok(());
        }
        let change = match due {
            Some(due) => ScheduleChange::Set(Row {
                slot: Slot::Wake,
                due,
            }),
            None => ScheduleChange::Clear(Slot::Wake),
        };
        self.ports.store.commit(&Commit {
            schedule: Vec::from([change]),
            ..Commit::default()
        })?;
        Ok(())
    }

    // Step 4: run the commands and feed their results back.

    /// Settles each attempt that started before this wake: a sandbox job is polled, and an attempt
    /// that a crash cut is settled by the rule of [the crate documentation](crate).
    async fn settle_started(
        &self,
        report: &mut Report,
        kill_switch: KillSwitch,
    ) -> Result<(), LoopError> {
        let started: Vec<Dispatch> = self
            .ports
            .store
            .load()?
            .dispatches
            .into_iter()
            .filter(|dispatch| dispatch.started.is_some())
            .collect();
        for dispatch in started {
            let snapshot = self.ports.store.load()?;
            let outcome = self.resume(&dispatch, &snapshot).await;
            self.settle(report, &dispatch, outcome, kill_switch)?;
        }
        Ok(())
    }

    /// Runs the attempts that wait, one at a time, up to the limits of one wake: its number of
    /// commands, and its time since `began`. It stops at a sandbox job that still runs: the run
    /// waits for it.
    async fn run_waiting(
        &self,
        report: &mut Report,
        kill_switch: KillSwitch,
        began: Timestamp,
    ) -> Result<(), LoopError> {
        let mut ran = 0;
        while ran < self.settings.max_commands_per_wake
            && self.ports.clock.now().saturating_since(began).0 < self.settings.max_wake_ms
        {
            let snapshot = self.ports.store.load()?;
            let Some(dispatch) = snapshot
                .dispatches
                .iter()
                .find(|dispatch| dispatch.started.is_none())
                .cloned()
            else {
                break;
            };
            ran += 1;
            if !is_pending(&snapshot, &dispatch) {
                // The run moved on before the attempt started, for example to `Closed` on a label
                // removal: it makes no new call.
                tracing::info!(attempt = %dispatch.attempt, "the run no longer waits for this attempt");
                self.ports.store.commit(&Commit {
                    finished: Some(dispatch.attempt),
                    ..Commit::default()
                })?;
                continue;
            }
            if checks_kill_switch(&snapshot) && self.kill_switch().await == KillSwitch::On {
                // The switch went on since the call was sent: the call does not run, and the run
                // holds it. The attempt has no started marker: it took no slot of the daily write
                // cap and minted no token.
                tracing::warn!(attempt = %dispatch.attempt, "the kill switch holds the call");
                let applying = Applying {
                    id: EventId::new(format!(
                        "held-{}-{}",
                        dispatch.attempt,
                        self.ports.clock.now()
                    )),
                    event: Event::CommandHeld {
                        command: dispatch.attempt.command,
                    },
                    staged: Staged::default(),
                    finished: Some(dispatch.attempt),
                    fired: None,
                };
                self.apply(report, applying, KillSwitch::On)?;
                continue;
            }
            if let Some(outcome) = self
                .ensure_baseline(report, &dispatch, &snapshot, began)
                .await?
            {
                self.settle(report, &dispatch, outcome, kill_switch)?;
                continue;
            }
            let started = self.mark_started(&dispatch)?;
            let snapshot = self.ports.store.load()?;
            let outcome = self.execute(&dispatch, &started, &snapshot).await;
            let running = matches!(outcome, Outcome::Running);
            self.settle(report, &dispatch, outcome, kill_switch)?;
            if running {
                break;
            }
        }
        Ok(())
    }

    /// Stores the started marker of `dispatch`, before it runs. A `CallDecider` attempt reserves
    /// the `seq` of its decision record in the same commit.
    fn mark_started(&self, dispatch: &Dispatch) -> Result<Started, LoopError> {
        let snapshot = self.ports.store.load()?;
        let mut commit = Commit::default();
        let seq = if matches!(dispatch.command, Command::CallDecider { .. }) {
            let mut context = snapshot.context.clone().ok_or_else(|| {
                StoreError::Invalid("the run has no context to reserve a decision record".into())
            })?;
            context.records = context.records.saturating_add(1);
            let seq = context.records;
            commit.context = Some(context);
            Some(seq)
        } else {
            None
        };
        let started = Started {
            at: self.ports.clock.now(),
            job: self.job_of(dispatch, &snapshot),
            seq,
        };
        commit.started = Some((dispatch.attempt, started.clone()));
        self.ports.store.commit(&commit)?;
        Ok(started)
    }

    /// Feeds the outcome of an attempt back as an event, with the event id of the attempt.
    fn settle(
        &self,
        report: &mut Report,
        dispatch: &Dispatch,
        outcome: Outcome,
        kill_switch: KillSwitch,
    ) -> Result<(), LoopError> {
        let Outcome::Done {
            event,
            staged,
            error,
            unstored,
            shadow,
        } = outcome
        else {
            return Ok(());
        };
        if let Some(error) = error {
            report.failures.push(error);
        }
        report.unstored.extend(unstored);
        report.shadows.extend(shadow);
        let applying = Applying {
            id: EventId::new(format!("command-{}", dispatch.attempt)),
            event,
            staged,
            finished: Some(dispatch.attempt),
            fired: None,
        };
        self.apply(report, applying, kill_switch)
    }
}

/// The kill switch of `switch`, now. A switch that cannot be read counts as on, and logs
/// [`KillSwitch::UNREADABLE_ALERT`].
pub(crate) async fn read_switch<K: KillSwitchSource>(switch: &K) -> KillSwitch {
    match switch.read().await {
        Ok(kill_switch) => kill_switch,
        Err(error) => {
            tracing::error!(
                alert = KillSwitch::UNREADABLE_ALERT,
                %error,
                "the kill switch cannot be read: it counts as on"
            );
            KillSwitch::On
        }
    }
}

/// A state change, as `UpdateRunIndex` gives it.
struct Change {
    phase: Phase,
    revision: u64,
    changed_at: Timestamp,
}

/// The row of the run index of `change` of `run`. The repository and the issue come from the
/// intent of the run, in `context`, and the cost is what the run has spent so far.
/// The decision record that `event` carries, for a `DecisionMade`.
fn decision_of(event: &Event) -> Option<&DecisionRecord> {
    match event {
        Event::DecisionMade { record, .. } => Some(record),
        _ => None,
    }
}

fn index_row(run: &Run, context: Option<&RunContext>, change: Change) -> IndexRow {
    let intent = context.map(|context| &context.intent);
    IndexRow {
        run_id: run.run_id().clone(),
        repository: intent
            .and_then(|intent| intent.managed_repository().ok())
            .map(|repository| repository.normalized()),
        issue: intent.and_then(|intent| intent.issue.map(|issue| issue.number)),
        state: change.phase.name().to_owned(),
        phase: change.phase,
        changed_at: change.changed_at,
        cost: run.spent(),
        revision: change.revision,
    }
}

/// Whether the run waits for `dispatch`: its command is the pending command, sent, at this
/// attempt.
fn is_pending(snapshot: &Snapshot, dispatch: &Dispatch) -> bool {
    snapshot
        .run
        .as_ref()
        .and_then(krixis_core::run::Run::pending)
        .is_some_and(|pending| {
            pending.id == dispatch.attempt.command
                && pending.failures == dispatch.attempt.number
                && pending.status == PendingStatus::Sent
        })
}

/// Whether the pending command of the run is a `CallModel`, `CallDecider` or `WriteGitHub`, which
/// the loop checks the kill switch for again just before it runs.
fn checks_kill_switch(snapshot: &Snapshot) -> bool {
    snapshot
        .run
        .as_ref()
        .and_then(krixis_core::run::Run::pending)
        .is_some_and(|pending| pending.request.checks_kill_switch())
}

/// The bytes of the next request of `agent`, without its next task or tool results: the system
/// prompt, the tools and the messages so far.
fn request_bytes(agent: Agent, conversation: Option<&Conversation>) -> u64 {
    let tools: usize = Tool::of(agent)
        .iter()
        .map(|tool| serde_json::to_vec(&tool.definition()).map_or(usize::MAX, |json| json.len()))
        .fold(0, usize::saturating_add);
    let messages = conversation.map_or(0, |conversation| {
        serde_json::to_vec(conversation.messages()).map_or(usize::MAX, |json| json.len())
    });
    let total = system_prompt(agent)
        .len()
        .saturating_add(tools)
        .saturating_add(messages);
    u64::try_from(total).unwrap_or(u64::MAX)
}
