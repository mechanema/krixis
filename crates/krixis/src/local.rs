// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The local runner: `krixis run --local` (issue #23, section 11 of the specification, "Local
//! Mode").
//!
//! It drives the loop of `krixis-orchestrator`, the same loop as the run's Durable Object, over
//! local implementations of each port:
//!
//! | Port            | Run's Durable Object       | Local runner                                           |
//! | --------------- | -------------------------- | ------------------------------------------------------ |
//! | Run storage     | SQLite of the object       | [`FileStore`]: `<out>/state/<run_id>.json`             |
//! | Artifacts       | R2                         | [`DirArtifacts`]: `<out>/runs/<run_id>/...`            |
//! | Run index       | D1                         | [`FileIndex`]: `<out>/index/<run_id>.json`             |
//! | Model           | AI Gateway                 | [`ReplayClient`]: recorded Anthropic Messages replies  |
//! | Decider         | A Decision Model provider  | [`MockDecider`]                                        |
//! | Sandbox         | The Container of the run   | [`HostSandbox`]: the agent in process, no isolation    |
//! | Clock           | `Date::now`                | [`SystemClock`]                                        |
//!
//! # Where a local run stops
//!
//! [`run_local`] stops when the run enters `HardGates`: the patch of the first `Coding` iteration
//! is stored under `runs/<run_id>/context/patch-<iteration>.patch`, and the final diff gate has
//! read it. No hard gate runs. The format, lint and test gates would need the toolchain of the
//! repository, and the secret scan needs gitleaks installed as the image installs it, owned by
//! root; neither is a dependency of the local runner. `patches/` stays empty: only `Publishing`
//! writes there, after every gate.
//!
//! # No GitHub write, no network call of the runner
//!
//! The configuration must set `github_writes` to `false` ([`LocalError::GitHubWrites`]): the state
//! machine then never sends `WriteGitHub`, and the GitHub port of the loop is
//! [`NoGitHub`](krixis_orchestrator::github::NoGitHub), which fails any write before a request. The model replies
//! are read from a file, the decider is the mock, and the sandbox agent is reached in process,
//! with no socket. The runner reads no credential and makes no network call.
//!
//! # No isolation
//!
//! [`HostSandbox`] gives no isolation. The commands of the agents that the policy checks allow run
//! on this machine, as the user of the runner, with its `PATH`, `HOME`, `CARGO_HOME` and
//! `RUSTUP_HOME`. They start in a temporary copy of the repository, but nothing stops them there:
//! the command allowlist checks no path in the arguments, so `cat` reads any file of the user, and
//! `cargo build`, `test` and `run` run the code of the repository, with the network of the
//! machine. What they print is kept in the run storage. In the Container, the same commands see
//! only the container, with no internet. A file of recorded responses is a script that runs on
//! the host: run only the ones you trust.
//!
//! [`ReplayClient`]: krixis_agent::ReplayClient
//! [`MockDecider`]: krixis_decider::MockDecider

mod artifacts;
mod clock;
mod config;
mod error;
mod index;
mod run;
mod sandbox;
mod seed;
mod store;

pub use artifacts::DirArtifacts;
pub use clock::SystemClock;
pub use config::{Inputs, LocalConfig};
pub use error::LocalError;
pub use index::FileIndex;
pub use run::{MOCK_CONFIDENCE, Outcome, OutputDir, Stop, run_local};
pub use sandbox::{HostSandbox, agent_config};
pub use seed::{SeedError, copy_repository};
pub use store::FileStore;
