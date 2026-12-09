// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The commands that the run state machine asks for: section 6, "Events and Commands".

use serde::{Deserialize, Serialize};

use super::event::Estimates;
use super::state::Phase;
use crate::gate::{Gate, HardGate};
use crate::id::{CommandId, ToolCallId};
use crate::units::{Cost, Timestamp};

/// An action that the state machine asks for. The run's Durable Object stores the commands with the
/// new state, in one transaction, then runs them.
///
/// The commands that carry an [`CommandId`] wait for a result: the Durable Object feeds it back as
/// an event that names the same id, or as [`Event::CommandFailed`]. The state machine sends at most
/// one of them at a time. The timer and run index commands return no event: the Durable Object
/// applies them to its own storage.
///
/// [`Event::CommandFailed`]: super::Event::CommandFailed
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// One model call of the Architect, the Coder or the Critic. Its result is `ModelReplied`.
    CallModel {
        /// The idempotency key of the call.
        id: CommandId,
        /// The agent whose step this is.
        agent: Agent,
    },
    /// One call of a decision gate. Its result is `DecisionMade`.
    CallDecider {
        /// The idempotency key of the call.
        id: CommandId,
        /// The gate to ask.
        request: DeciderRequest,
    },
    /// One tool call, one hard gate command, or the patch, through `krixis-sandbox-agent`. Its
    /// result is `SandboxReplied`.
    CallSandbox {
        /// The idempotency key of the call.
        id: CommandId,
        /// What the sandbox runs.
        request: SandboxRequest,
    },
    /// Write an artifact to R2. Its result is `WriteDone`.
    WriteArtifact {
        /// The idempotency key of the write.
        id: CommandId,
        /// The artifact to write.
        artifact: Artifact,
    },
    /// Post a comment, commit to the fork or open the pull request. Its result is `WriteDone`.
    WriteGitHub {
        /// The idempotency key of the write.
        id: CommandId,
        /// The write to make.
        write: GitHubWrite,
    },
    /// Add or replace the row of `timer` in the schedule table.
    SetTimer {
        /// The timer.
        timer: Timer,
        /// When the timer fires.
        due: Timestamp,
    },
    /// Remove the row of `timer` from the schedule table.
    ClearTimer {
        /// The timer.
        timer: Timer,
    },
    /// Write the run's row to the D1 run index. The state machine asks for it on each state change.
    UpdateRunIndex {
        /// The new state of the run.
        phase: Phase,
        /// The revision of the state: the number of state changes so far. The index never replaces
        /// a row with one of a lower or equal revision.
        revision: u64,
        /// When the run entered the state.
        changed_at: Timestamp,
    },
}

impl Command {
    /// The id of a command that waits for a result.
    #[must_use]
    pub const fn id(&self) -> Option<CommandId> {
        match self {
            Self::CallModel { id, .. }
            | Self::CallDecider { id, .. }
            | Self::CallSandbox { id, .. }
            | Self::WriteArtifact { id, .. }
            | Self::WriteGitHub { id, .. } => Some(*id),
            Self::SetTimer { .. } | Self::ClearTimer { .. } | Self::UpdateRunIndex { .. } => None,
        }
    }
}

/// A command that waits for a result, before the state machine gives it an id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// A [`Command::CallModel`].
    Model(Agent),
    /// A [`Command::CallDecider`].
    Decider(DeciderRequest),
    /// A [`Command::CallSandbox`].
    Sandbox(SandboxRequest),
    /// A [`Command::WriteArtifact`].
    Artifact(Artifact),
    /// A [`Command::WriteGitHub`].
    GitHub(GitHubWrite),
}

impl Request {
    /// The command that sends this request with the idempotency key `id`.
    #[must_use]
    pub fn command(&self, id: CommandId) -> Command {
        match self {
            Self::Model(agent) => Command::CallModel { id, agent: *agent },
            Self::Decider(request) => Command::CallDecider {
                id,
                request: request.clone(),
            },
            Self::Sandbox(request) => Command::CallSandbox {
                id,
                request: request.clone(),
            },
            Self::Artifact(artifact) => Command::WriteArtifact {
                id,
                artifact: *artifact,
            },
            Self::GitHub(write) => Command::WriteGitHub {
                id,
                write: write.clone(),
            },
        }
    }

    /// Whether the run checks the kill switch before it sends the request: before `CallModel`,
    /// `CallDecider` and `WriteGitHub` (section 6, "Kill Switch").
    #[must_use]
    pub const fn checks_kill_switch(&self) -> bool {
        matches!(self, Self::Model(_) | Self::Decider(_) | Self::GitHub(_))
    }

    /// The estimate that the run checks against the budget before it sends the request, if the
    /// request is metered: `CallModel`, `CallDecider` and `CallSandbox` (section 6, "Budget
    /// metering").
    #[must_use]
    pub const fn estimate(&self, estimates: &Estimates) -> Option<Cost> {
        match self {
            Self::Model(_) => Some(estimates.model_call),
            Self::Decider(_) => Some(estimates.decider_call),
            Self::Sandbox(_) => Some(estimates.sandbox_call),
            Self::Artifact(_) | Self::GitHub(_) => None,
        }
    }
}

/// An agent: a generative model in a tool-use loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    /// Writes `plan.json`, in `Planning`.
    Architect,
    /// Changes the code in the sandbox, in `Coding`.
    Coder,
    /// Reviews the patch, in `CriticReview`.
    Critic,
}

/// A call of a decision gate.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeciderRequest {
    /// The triage gate reads the intent, and every answer of the requester or a maintainer so far.
    Triage,
    /// The plan gate checks a plan.
    Plan {
        /// The plan attempt, counted from 1.
        attempt: u32,
    },
    /// The tool watchdog checks one tool call that the allowlist marks for review.
    ToolWatchdog {
        /// The tool call.
        call: ToolCallId,
    },
    /// The pull request review gate decides.
    PrReview {
        /// The security mark of the last triage decision record of the run.
        security_mark: bool,
    },
}

impl DeciderRequest {
    /// The gate that this call asks.
    #[must_use]
    pub const fn gate(&self) -> Gate {
        match self {
            Self::Triage => Gate::Triage,
            Self::Plan { .. } => Gate::Plan,
            Self::ToolWatchdog { .. } => Gate::ToolWatchdog,
            Self::PrReview { .. } => Gate::PrReview,
        }
    }
}

/// What a sandbox call runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxRequest {
    /// One tool call of an agent, after the policy checks.
    Tool {
        /// The tool call.
        call: ToolCallId,
    },
    /// The command of one hard gate of [`HardGate::SANDBOX`].
    HardGate(HardGate),
    /// The patch of the current `Coding` iteration against the base commit.
    Patch {
        /// The iteration, counted from 1.
        iteration: u32,
    },
}

/// An artifact that the state machine asks to write to R2 (section 8, "R2 Layout").
///
/// The run's Durable Object writes `intent.json` when it creates the run, and each decision record
/// that it feeds back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Artifact {
    /// The question of a `clarify` outcome, while GitHub writes are off.
    Question,
    /// `plans/<attempt>.json`.
    Plan {
        /// The plan attempt, counted from 1.
        attempt: u32,
    },
    /// `patches/<iteration>.patch`: the final patch, stored in `Publishing`.
    Patch {
        /// The `Coding` iteration of the patch, counted from 1.
        iteration: u32,
    },
}

/// A write to GitHub. The GitHub client checks `managed_repositories` and the daily write cap
/// first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubWrite {
    /// Post the question of a `clarify` outcome on the issue.
    Question,
    /// Create the blobs, the tree and the commit of the final patch on the fork, and point a branch
    /// at the commit.
    PushToFork,
    /// Open the pull request from the fork.
    OpenPullRequest {
        /// Whether the pull request is a draft.
        draft: bool,
    },
    /// Post a comment on the issue that says why the run ended in `Escalated` or `Closed`.
    Notice {
        /// The terminal state of the run.
        phase: Phase,
    },
}

/// A row of the schedule table. A run has at most one row of each timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Timer {
    /// Due when the remaining active time of the run runs out.
    Duration,
    /// Due when the question of `AwaitingHuman` has waited for the clarification deadline.
    ClarificationDeadline,
    /// Due when the pending command is sent again.
    Retry,
    /// Due when a held command checks the kill switch again.
    KillSwitch,
}

impl Timer {
    /// Every timer.
    pub const ALL: [Self; 4] = [
        Self::Duration,
        Self::ClarificationDeadline,
        Self::Retry,
        Self::KillSwitch,
    ];
}
