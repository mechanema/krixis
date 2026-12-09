// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The state of a run: section 6, "States".

use alloc::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::command::{Request, Timer};
use super::config::RunConfig;
use super::event::{Start, ToolCall};
use crate::gate::{Gate, HardGateOutcome, Track};
use crate::id::{CommandId, Login, PatchHash, RunId};
use crate::units::{Cost, DurationMs, Timestamp};

/// The state of a run. The glossary calls it a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// An active state. The time spent in it counts toward the maximum duration.
    Active(ActivePhase),
    /// The run asked a question on the issue, and waits for the requester or a maintainer.
    AwaitingHuman,
    /// The kill switch is on. The run holds its next command and keeps the state it left.
    Suspended(Paused),
    /// The patch is stored and the pull request is open. A human decides whether to merge it.
    Delivered,
    /// A human takes the run over. No pull request is opened.
    Escalated(EscalationReason),
    /// The run ended without a pull request and without an escalation.
    Closed(CloseReason),
}

impl Phase {
    /// The name of the state in the specification, such as `PlanGate`. The run index stores it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Active(phase) => phase.name(),
            Self::AwaitingHuman => "AwaitingHuman",
            Self::Suspended(_) => "Suspended",
            Self::Delivered => "Delivered",
            Self::Escalated(_) => "Escalated",
            Self::Closed(_) => "Closed",
        }
    }

    /// The kind of the state.
    #[must_use]
    pub const fn kind(&self) -> PhaseKind {
        match self {
            Self::Active(_) => PhaseKind::Active,
            Self::AwaitingHuman | Self::Suspended(_) => PhaseKind::Waiting,
            Self::Delivered | Self::Escalated(_) | Self::Closed(_) => PhaseKind::Terminal,
        }
    }

    /// Whether the state is terminal. A terminal state is final.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self.kind(), PhaseKind::Terminal)
    }
}

/// The kind of a state, as in the table of section 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseKind {
    /// The run works. The time counts toward the maximum duration.
    Active,
    /// The run waits for a human or for the operator. The time does not count.
    Waiting,
    /// The run is over.
    Terminal,
}

/// An active state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivePhase {
    /// The triage gate reads the intent, and the answers of the requester or a maintainer after a
    /// resume.
    Triage,
    /// The Architect writes `plan.json` for the track that triage picked.
    Planning,
    /// The plan gate checks the plan.
    PlanGate,
    /// The Coder changes the code in the sandbox. The iteration ends with a patch against the base
    /// commit.
    Coding,
    /// Format, lint, tests and secret scan in the sandbox, then the final diff gate on the patch.
    HardGates,
    /// The Critic reviews the patch.
    CriticReview,
    /// The pull request review gate decides.
    PrReviewGate,
    /// The control plane stores the final patch in R2, then opens the pull request, ready or draft.
    Publishing,
}

impl ActivePhase {
    /// Every active state.
    pub const ALL: [Self; 8] = [
        Self::Triage,
        Self::Planning,
        Self::PlanGate,
        Self::Coding,
        Self::HardGates,
        Self::CriticReview,
        Self::PrReviewGate,
        Self::Publishing,
    ];

    /// The name of the state in the specification.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Triage => "Triage",
            Self::Planning => "Planning",
            Self::PlanGate => "PlanGate",
            Self::Coding => "Coding",
            Self::HardGates => "HardGates",
            Self::CriticReview => "CriticReview",
            Self::PrReviewGate => "PrReviewGate",
            Self::Publishing => "Publishing",
        }
    }
}

/// The state that a `Suspended` run left, and returns to when the kill switch is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Paused {
    /// An active state, with the command that the run holds.
    Active(ActivePhase),
    /// `AwaitingHuman`, whose deadline passed while the kill switch was on. The run returns to it
    /// with a new deadline.
    AwaitingHuman,
}

/// Why a run ended in `Escalated`. Every stop that a gate or a limit decides ends there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationReason {
    /// The gate returned `escalate`.
    Gate(Gate),
    /// The plan gate returned `revise` on the last plan attempt.
    PlanAttempts,
    /// A hard gate `fail`, a Critic `changes` or a pull request review gate `fix` came with no
    /// remediation round left.
    RemediationRounds,
    /// The patch equals the patch of an earlier iteration, or is empty.
    SterileLoop,
    /// The estimate of the next call would pass the budget.
    Budget,
    /// The time spent in active states reached the maximum duration.
    Duration,
    /// The retries of a failed command ran out.
    CommandRetries,
    /// The stuck-run detector reported the run, and its earliest timer was overdue by more than
    /// [`Run::STUCK_AFTER`]: its alarm stopped moving it (issue #16).
    Stuck,
}

/// Why a run ended in `Closed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// Triage returned `clarify` while GitHub writes are off: the question is stored in R2, where
    /// nobody answers it.
    QuestionStored,
    /// Nobody answered the question before the clarification deadline.
    Unanswered,
    /// An authorized person removed the trigger label.
    LabelRemoved,
}

/// The command that the run waits for. A run has at most one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Pending {
    /// The id of the command. A retry keeps it.
    pub id: CommandId,
    /// The request of the command.
    pub request: Request,
    /// The estimate checked against the budget when the command was sent. A result that reports no
    /// usage is charged this estimate.
    pub estimate: Cost,
    /// How many times the command failed.
    pub failures: u32,
    /// Where the command is.
    pub status: PendingStatus,
}

/// Where the pending command is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingStatus {
    /// Sent: the run waits for its result.
    Sent,
    /// Failed: the run sends it again when [`Timer::Retry`] fires.
    Retrying,
    /// Held while the kill switch is on.
    Held,
}

/// A command whose result arrives after the run ended. The run charges its usage and drops the
/// rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Abandoned {
    pub(crate) id: CommandId,
    pub(crate) estimate: Cost,
}

/// The due time of each timer that is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Timers {
    pub(crate) duration: Option<Timestamp>,
    pub(crate) clarification_deadline: Option<Timestamp>,
    pub(crate) retry: Option<Timestamp>,
    pub(crate) kill_switch: Option<Timestamp>,
}

impl Timers {
    pub(crate) const fn get(&self, timer: Timer) -> Option<Timestamp> {
        match timer {
            Timer::Duration => self.duration,
            Timer::ClarificationDeadline => self.clarification_deadline,
            Timer::Retry => self.retry,
            Timer::KillSwitch => self.kill_switch,
        }
    }

    pub(crate) fn slot(&mut self, timer: Timer) -> &mut Option<Timestamp> {
        match timer {
            Timer::Duration => &mut self.duration,
            Timer::ClarificationDeadline => &mut self.clarification_deadline,
            Timer::Retry => &mut self.retry,
            Timer::KillSwitch => &mut self.kill_switch,
        }
    }
}

/// The state of one run: what the run's Durable Object stores between events.
///
/// Only [`transition`](super::transition) changes it. It serializes, so that the Durable Object and
/// the local runner can store it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub(crate) run_id: RunId,
    pub(crate) requester: Login,
    pub(crate) config: RunConfig,
    pub(crate) phase: Phase,
    pub(crate) track: Option<Track>,
    pub(crate) security_mark: bool,
    pub(crate) fix_requested: bool,
    pub(crate) draft: bool,
    pub(crate) plan_attempts: u32,
    pub(crate) remediation_rounds: u32,
    pub(crate) iterations: u32,
    pub(crate) patches: BTreeSet<PatchHash>,
    pub(crate) final_diff: Option<HardGateOutcome>,
    pub(crate) tool_calls: VecDeque<ToolCall>,
    pub(crate) spent: Cost,
    pub(crate) active_time: DurationMs,
    pub(crate) active_since: Option<Timestamp>,
    pub(crate) pending: Option<Pending>,
    pub(crate) abandoned: Option<Abandoned>,
    pub(crate) timers: Timers,
    pub(crate) last_command: u64,
    /// The number of state changes so far. A stored run from before the field reads as 0.
    #[serde(default)]
    pub(crate) revision: u64,
    /// When the run entered its state. A stored run from before the field reads as 0.
    #[serde(default)]
    pub(crate) changed_at: Timestamp,
}

impl Run {
    /// How late the earliest timer of a run that is not terminal may be before the run counts as
    /// stuck: 30 minutes (issue #16).
    ///
    /// Every run that is not terminal has a timer: `Duration` in an active state, the clarification
    /// deadline in `AwaitingHuman`, the kill switch check in `Suspended`. A healthy run fires it
    /// within the delays of its alarm: an alarm can be up to a minute late, a failing alarm handler
    /// is retried 6 times from 2 seconds, a wake that fails sets the next alarm 30 seconds later,
    /// and a wake ends within the 15 minutes of wall time of an alarm handler, so a timer that
    /// falls due during a wake fires at the next one. 30 minutes clears all of them together.
    pub const STUCK_AFTER: DurationMs = DurationMs(30 * 60 * 1_000);

    /// A new run, before it enters `Triage`.
    pub(crate) fn new(start: &Start) -> Self {
        Self {
            run_id: start.run_id.clone(),
            requester: start.requester.clone(),
            config: start.config,
            phase: Phase::Active(ActivePhase::Triage),
            track: None,
            security_mark: false,
            fix_requested: false,
            draft: false,
            plan_attempts: 0,
            remediation_rounds: 0,
            iterations: 0,
            patches: BTreeSet::new(),
            final_diff: None,
            tool_calls: VecDeque::new(),
            spent: Cost::ZERO,
            active_time: DurationMs::ZERO,
            active_since: None,
            pending: None,
            abandoned: None,
            timers: Timers::default(),
            last_command: 0,
            revision: 0,
            changed_at: Timestamp(0),
        }
    }

    /// The run identifier.
    #[must_use]
    pub const fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// The login of the person whose label started the run.
    #[must_use]
    pub const fn requester(&self) -> &Login {
        &self.requester
    }

    /// The limits and the settings of the run.
    #[must_use]
    pub const fn config(&self) -> &RunConfig {
        &self.config
    }

    /// The state of the run.
    #[must_use]
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    /// The track that the last triage picked.
    #[must_use]
    pub const fn track(&self) -> Option<Track> {
        self.track
    }

    /// The security mark of the last triage decision record.
    #[must_use]
    pub const fn security_mark(&self) -> bool {
        self.security_mark
    }

    /// Whether the pull request review gate returned `fix`. From then on, the Critic does not
    /// review the run again.
    #[must_use]
    pub const fn fix_requested(&self) -> bool {
        self.fix_requested
    }

    /// Whether `Publishing` opens a draft pull request.
    #[must_use]
    pub const fn draft(&self) -> bool {
        self.draft
    }

    /// The number of plans so far, the first one included.
    #[must_use]
    pub const fn plan_attempts(&self) -> u32 {
        self.plan_attempts
    }

    /// The number of returns to `Coding` so far.
    #[must_use]
    pub const fn remediation_rounds(&self) -> u32 {
        self.remediation_rounds
    }

    /// The number of `Coding` iterations whose patch the run kept.
    #[must_use]
    pub const fn iterations(&self) -> u32 {
        self.iterations
    }

    /// The hashes of the patches of the earlier iterations.
    pub fn patches(&self) -> impl Iterator<Item = &PatchHash> {
        self.patches.iter()
    }

    /// The cost spent so far.
    #[must_use]
    pub const fn spent(&self) -> Cost {
        self.spent
    }

    /// The revision of the state: the number of state changes so far, 1 once the run enters
    /// `Triage`. Each [`Command::UpdateRunIndex`](super::Command::UpdateRunIndex) carries it, so
    /// that the run index keeps the row of the latest change when two writes land out of order.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// When the run entered its state: the time of the event of its last state change.
    #[must_use]
    pub const fn changed_at(&self) -> Timestamp {
        self.changed_at
    }

    /// The time spent in active states so far, up to the last time the run left an active state.
    #[must_use]
    pub const fn active_time(&self) -> DurationMs {
        self.active_time
    }

    /// The time spent in active states so far, at `now`.
    #[must_use]
    pub const fn active_time_at(&self, now: Timestamp) -> DurationMs {
        match self.active_since {
            Some(since) => self.active_time.saturating_add(now.saturating_since(since)),
            None => self.active_time,
        }
    }

    /// The command that the run waits for, holds or sends again.
    #[must_use]
    pub const fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    /// When `timer` is due, if it is set.
    #[must_use]
    pub const fn timer(&self, timer: Timer) -> Option<Timestamp> {
        self.timers.get(timer)
    }

    /// The earliest due time of the timers that are set, if any.
    #[must_use]
    pub fn earliest_timer(&self) -> Option<Timestamp> {
        Timer::ALL
            .into_iter()
            .filter_map(|timer| self.timers.get(timer))
            .min()
    }

    /// Whether the run is stuck at `now`: it is not terminal, and its earliest timer is overdue by
    /// more than [`Run::STUCK_AFTER`], or it has no timer at all, which no state of the machine
    /// leaves.
    #[must_use]
    pub fn is_stuck(&self, now: Timestamp) -> bool {
        if self.phase.is_terminal() {
            return false;
        }
        self.earliest_timer()
            .is_none_or(|due| now.saturating_since(due) > Self::STUCK_AFTER)
    }
}
