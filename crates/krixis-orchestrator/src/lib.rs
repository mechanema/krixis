// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Run orchestrator of Krixis: the loop that drives the run state machine and the agent loop.
//!
//! The run's Durable Object (ADR-0001) and the local runner (issue #23) share this loop. It holds no
//! I/O of its own: each side brings the ports of [`Ports`] — storage, model client, sandbox, decider,
//! artifact store, clock, GitHub, the kill switch and the shadow decider — and the crate depends on
//! no `worker` crate.
//!
//! # The loop
//!
//! Section 4 of the specification, "Run Orchestrator". Each event goes through
//! [`Orchestrator::start`] (the intent), [`Orchestrator::deliver`] (the other events of the queue
//! consumer) or [`Orchestrator::wake`] (the alarm):
//!
//! 1. Load the state. Drop the event if its id was already applied.
//! 2. Run the transition of `krixis-core`.
//! 3. Store, in one [`RunStore::commit`]: the new state, the event id, the pending commands, the
//!    agent conversations ([`krixis_agent::Conversation`]) that the event changed, the loop's own
//!    [`RunContext`] and the changes to the schedule table.
//! 4. Run the commands, one at a time, from [`Orchestrator::wake`] only, and feed each result back as
//!    an event, through steps 1 to 3.
//!
//! The events that the loop makes itself carry a deterministic id: `command-<id>-<attempt>` for the
//! outcome of one attempt of a command, `timer-<timer>-<due>` for a timer row, and
//! `held-<id>-<attempt>-<now>` for an attempt held by the kill switch. An outcome that comes twice
//! is dropped like any other event.
//!
//! # The kill switch
//!
//! The loop reads the switch through [`Ports::switch`] when an event arrives and at the start of
//! each wake, and passes it to the state machine, which holds a `CallModel`, `CallDecider` or
//! `WriteGitHub` while it is on (issue #16). It reads it again just before it runs the attempt of
//! one of these commands: when the switch is on then, the attempt does not run, and the loop
//! applies `CommandHeld`, which holds the command and suspends the run. The attempt then has no
//! started marker, took no slot of the daily write cap and minted no token. A switch that cannot
//! be read counts as on.
//!
//! # Timers and the alarm
//!
//! Every timer is a row of the schedule table: the timers of the state machine
//! ([`Slot::Timer`], from `SetTimer` and `ClearTimer`), and one row of the loop, [`Slot::Wake`],
//! due when a command waits to run or a sandbox job waits to be polled. The single alarm of the
//! Durable Object is set to the earliest row: [`Orchestrator::next_alarm`].
//!
//! # The crash window
//!
//! The object can be evicted after a command ran and before its result was stored. Before it runs
//! an attempt, the loop stores a started marker ([`Started`]) for it: the Durable Object records the
//! work as in flight (section 4). Only [`Orchestrator::wake`] runs commands, and the host runs one
//! wake at a time, so a started attempt with no stored result at the start of a wake was left by a
//! wake that did not finish. It is never run again blindly:
//!
//! | Command                                                  | On resume                                               |
//! | -------------------------------------------------------- | ------------------------------------------------------- |
//! | `CallSandbox`, a command (tool or gate)                  | The job is looked up by its job id, `cmd-<command id>`. |
//! | `CallSandbox`, a file read or write, diff, secret scan   | Run again: idempotent, and the workspace is unchanged.  |
//! | `CallSandbox`, `retrieve_context`                        | Run again: a read of R2.                                |
//! | `WriteArtifact`                                          | Run again: R2 keys are written once, same content.      |
//! | `CallModel`, `CallDecider`, `WriteGitHub`                | Fed back as `CommandFailed`, with no cost.              |
//!
//! A tool call that is run again finds the key of its stored output written: the key comes from
//! the command id, which a retry keeps, and the output of a job, a read or a diff is the same.
//!
//! `CommandFailed` lets the retry rule of the state machine decide: a new attempt after a delay, or
//! `Escalated` when the retries run out. The state machine charges the estimate of a call that
//! reports no cost.
//!
//! So the loop never runs one attempt of a command twice, and only the retry rule of the state
//! machine sends a command again. A retry keeps the idempotency key of the command, its
//! [`CommandId`]: the job id of a sandbox command derives from it, so a retry finds the job that an
//! earlier attempt started instead of running the command twice.
//!
//! # Tool calls
//!
//! [`RunPolicy`] adapts `krixis-policy` to [`krixis_agent::PolicyCheck`]: the path checks of issue
//! #11 and the command allowlist of issue #12. A denied call never reaches the sandbox. A call that
//! the allowlist marks for review goes to the tool watchdog first. The final diff gate of issue #10
//! checks the patch of each `Coding` iteration: [`final_diff::final_diff`].
//!
//! # The secret scan
//!
//! The `SecretScan` hard gate of issue #9 runs no argv of the settings. The loop sends the patch of
//! the iteration, as stored in R2, to the sandbox agent, which runs gitleaks with an argv and a
//! configuration fixed in its image, on the lines that the patch adds. The scan and the final diff
//! gate read the same bytes, which the pull request will carry.
//!
//! # GitHub writes
//!
//! `WriteGitHub` goes through [`Ports::github`], behind the check point of issue #14:
//! `managed_repositories` and the daily write cap of [`Settings::github`].
//!
//! - The question and the notice are fixed text on the issue of the run, with the hidden marker of
//!   their command, so a retry finds the comment of an earlier attempt.
//! - `PushToFork` commits the final patch, as `Publishing` stored it and as the final diff gate
//!   read it, on the fork, on top of the base of the run (issue #7): the client applies the patch
//!   itself, to the files of the base commit, and checks each result against the blob ids of the
//!   patch. The date of the commit is stored before the first attempt.
//! - `OpenPullRequest` opens the pull request from the branch of the run on the fork to the
//!   branch of the base.
//!
//! The repository, the issue and the base of the run come from its intent, which the queue
//! consumer fills (issue #20): a run without them fails its writes with a clear error.
//!
//! # The fallback decider
//!
//! [`decider::MessagesTransport`] is the transport of `krixis_decider::FallbackDecider` over a
//! [`krixis_agent::ModelClient`] (issue #86): one Anthropic Messages request per decision, with the
//! JSON Schema of the rubric in `output_config.format`. The Worker sends it through
//! [`gateway::GatewayClient`], with the model of [`Settings::decider`], and fills
//! [`Settings::rubrics`] with [`Rubrics::compiled`].
//!
//! # The shadow deciders
//!
//! Issue #95. [`Settings::deciders`] names, per decision gate, the decider that decides and an
//! optional shadow decider: a model of the System One API, such as Clef on Workers AI, through the
//! `shadow` port of [`Ports`]. The shadow call runs in the same `CallDecider`, once the deciding
//! decider has answered. Its answers go to `runs/<run_id>/shadow/`, out of the audit trail, and
//! change no band, no verdict and no state of the run: its estimate is charged to the budget of
//! the run, and [`Report::shadows`] names each call. See [`shadow`].
//!
//! # The context of the agents
//!
//! Issue #22, section 11 of the specification, "Agent Context". A tool output above
//! [`Settings::output_limit`] is stored under `runs/<run_id>/context/output-<command>.txt`, and the
//! conversation holds its preview, cut at [`Settings::preview_limit`] around a marker that names
//! its id. The whole log of a hard gate that fails is stored under
//! `runs/<run_id>/logs/<command>-<gate>.log`, and the Coder gets its first [`FIRST_ERRORS`]
//! errors. `retrieve_context` reads either one back by byte range, through
//! [`ArtifactStore::get_range`], from the context of its own run only. A store that fails leaves
//! the preview, with a marker that says that the rest is not stored, and the [`Report`] names it
//! in [`Report::unstored`]: the host logs [`CONTEXT_ALERT`] for each.
//!
//! # The workspace
//!
//! A sandbox whose workspace starts empty ([`WorkspaceOrigin::Empty`], the Container of the run)
//! is seeded before the first sandbox call (issue #7): the loop resolves the base of the run once
//! and keeps it, the GitHub port opens the tarball of its target commit, a read that takes no slot
//! of the cap, and the sandbox port streams it to the agent, under
//! [`SandboxSettings::archive_max_bytes`]. The baseline must come from the boot of the agent that
//! seeded the workspace. A host that seeded its workspace itself ([`WorkspaceOrigin::Host`], the
//! local runner) reads nothing from GitHub.
//!
//! # The commands of the hard gates
//!
//! Issue #88, section 7 of the specification, "Gate File". Once the workspace is seeded, the loop
//! reads the gate file of the managed repository, [`hard_gates::HARD_GATES_PATH`], at the commit
//! of the base, through the GitHub port: never from the workspace, which the agent changes. Each
//! command must pass the command allowlist of `krixis-policy`, when the file is read and again
//! right before it runs. A repository with no gate file gets [`Settings::hard_gates`]; an invalid
//! file fails the command with its reason. The run keeps the result with its context, as
//! [`hard_gates::GateCommands`]. A host that seeded its workspace itself reads no gate file.
//!
//! # What is not built yet
//!
//! - A summary of the old turns of a conversation (issue #22): the conversation keeps every turn,
//!   with each tool output whole or as its preview.
//!
//! Target: Wasm (`wasm32-unknown-unknown`) and native.
//!
//! [`CommandId`]: krixis_core::id::CommandId

extern crate alloc;

mod agent_context;
mod comments;
mod context;
pub mod decider;
mod error;
mod execute;
pub mod final_diff;
pub mod gateway;
pub mod github;
pub mod hard_gates;
mod index;
mod intent;
pub mod layout;
pub mod lockfile;
mod orchestrator;
mod policy;
mod ports;
pub mod prefetch;
pub mod redact;
mod settings;
pub mod shadow;
mod store;
pub mod trail;

#[cfg(test)]
mod tests;

pub use agent_context::{CONTEXT_ALERT, ERROR_LINES, FIRST_ERRORS, Unstored};
pub use context::{CommandError, Finding, RunContext, SandboxBaseline};
pub use error::LoopError;
pub use index::{IndexError, IndexRow, MemoryIndex, RunIndex};
pub use intent::{Intent, IntentBase, IntentIssue, IntentOverride, IntentRepository};
pub use orchestrator::{Orchestrator, Ports, Report, TRAIL_ALERT, TRAIL_RETRY};
pub use policy::{Checked, RunPolicy};
pub use ports::{
    ArchiveError, ArchiveStream, ArtifactError, ArtifactStore, Clock, CrateRegistry, FixedSwitch,
    KillSwitchSource, RegistryError, Sandbox, SandboxError, Stored, StoredRange, SwitchError,
    WorkspaceOrigin,
};
pub use settings::{
    DEFAULT_DAILY_WRITE_CAP, DEFAULT_OUTPUT_LIMIT, DEFAULT_PREVIEW_LIMIT, GitHubWriteSettings,
    HardGateCommands, MAX_PATCH_BYTES, PrefetchSettings, Rubrics, SandboxSettings, Settings,
};
pub use store::{
    Attempt, Commit, Dispatch, MemoryStore, Row, RunStore, ScheduleChange, Slot, Snapshot, Started,
    StoreError, agent_name,
};
pub use trail::{
    AuditTrail, ChainHead, MemoryTrail, StoredRecord, TrailEntry, TrailError, Verification, verify,
};
