// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run state machine: section 6, "Run Lifecycle", of the specification.
//!
//! [`transition`] is a pure function, `(state, event) -> (state, commands)` (ADR-0001). It does no
//! I/O and reads no clock: the run's Durable Object passes the time, the kill switch and the cost
//! estimates in with each event, as an [`Input`]. The Durable Object and the local runner share it.
//!
//! # How a run moves
//!
//! Each active state sends commands one at a time. A command that waits for a result carries a
//! [`CommandId`], its idempotency key, and its result comes back as an event that names it:
//! [`Event::ModelReplied`], [`Event::DecisionMade`], [`Event::SandboxReplied`],
//! [`Event::WriteDone`] or [`Event::CommandFailed`]. The run keeps that command as its [`Pending`]
//! command until the result arrives.
//!
//! | State          | Commands, in order                                                    |
//! | -------------- | --------------------------------------------------------------------- |
//! | `Triage`       | `CallDecider`. On `clarify`: `WriteGitHub` or `WriteArtifact`.        |
//! | `Planning`     | `CallModel` and its tool calls, then `WriteArtifact` (the plan).      |
//! | `PlanGate`     | `CallDecider`.                                                        |
//! | `Coding`       | `CallModel` and its tool calls, then `CallSandbox` (the patch).       |
//! | `HardGates`    | `CallSandbox` for each sandbox gate, then the final diff outcome.     |
//! | `CriticReview` | `CallModel` and its tool calls.                                       |
//! | `PrReviewGate` | `CallDecider`.                                                        |
//! | `Publishing`   | `WriteArtifact` (the patch), then `WriteGitHub` (fork, pull request). |
//!
//! A tool call that the policy checks allow runs with `CallSandbox`. One they mark for review asks
//! the tool watchdog with `CallDecider` first. One they deny runs nothing: the agent gets the
//! denial as the tool result.
//!
//! # Checks before a command
//!
//! - The kill switch, before `CallModel`, `CallDecider` and `WriteGitHub`. When it is on, the run
//!   holds the command and moves to `Suspended`. A [`Timer::KillSwitch`] row checks the switch
//!   again; when it is off, the run returns to the state it left and sends the command. The run's
//!   Durable Object reads the switch again just before it runs each of these commands: when it
//!   finds it on, it runs nothing and applies [`Event::CommandHeld`], which holds the command the
//!   same way (issue #16).
//! - The budget, before `CallModel`, `CallDecider` and `CallSandbox`. When the cost spent plus the
//!   estimate of the call passes the budget, the run escalates without making the call. After the
//!   call, it charges the cost that the call reports, or the estimate when the call reports none.
//!
//! The other limits are checked when a gate returns: plan attempts, remediation rounds and the
//! sterile loop. The [`Timer::Duration`] row escalates the run when its active time reaches the
//! maximum. A failed command is sent again with the same id after a delay, until its retries run
//! out.
//!
//! # Stuck runs
//!
//! The stuck-run detector reports a run with [`Event::StuckReported`]. The run escalates only when
//! [`Run::is_stuck`] holds at the time of the event: it is not terminal, and its earliest timer is
//! overdue by more than [`Run::STUCK_AFTER`] (issue #16).
//!
//! # Events that change nothing
//!
//! Section 6 ignores some events instead of rejecting them, and [`transition`] returns `Ok` with no
//! new state for them:
//!
//! - [`Event::HumanReplied`] outside `AwaitingHuman`;
//! - [`Event::LabelRemoved`] in a terminal state;
//! - [`Event::StuckReported`] for a run that is not stuck, or terminal;
//! - in a terminal state, the result of the command that was in flight when the run ended: the run
//!   charges its usage and drops the rest.
//!
//! Every other event that has no transition returns a [`TransitionError`]: an event before the run
//! exists, a result of a command that the run does not wait for, a result that does not match its
//! command, a timer that is not set, or a comment that claims the requester rule from another
//! author.
//!
//! # Terminal states
//!
//! A terminal state is final: no event moves a run out of it. Once GitHub writes are on, an
//! `Escalated` or `Closed` run still posts a comment that says why. While the kill switch is on, it
//! holds that comment and stays terminal.

mod command;
mod config;
mod error;
mod event;
mod machine;
mod state;

pub use command::{
    Agent, Artifact, Command, DeciderRequest, GitHubWrite, Request, SandboxRequest, Timer,
};
pub use config::{Limits, Retries, RunConfig};
pub use error::TransitionError;
pub use event::{
    AgentStep, Estimates, Event, EventKind, Input, KillSwitch, PatchInfo, Resumer, SandboxReply,
    Start, ToolCall,
};
pub use machine::{Transition, transition};
pub use state::{
    ActivePhase, CloseReason, EscalationReason, Paused, Pending, PendingStatus, Phase, PhaseKind,
    Run,
};

#[cfg(doc)]
use crate::id::CommandId;
