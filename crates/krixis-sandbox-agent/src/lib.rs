// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! HTTP server that runs inside the sandbox Container of a run.
//!
//! The `workers-rs` `Container` has no `exec`: the agent runs commands and file operations for
//! the run's Durable Object, which reaches it through `get_tcp_port`. It exposes the seed of the
//! workspace, exec (argv, working directory, timeout, output limits), read, write, diff and the
//! secret scan. See [`protocol`].
//!
//! - [`workspace`] resolves every path to its real path, symbolic links included, and refuses the
//!   paths that lead outside the workspace.
//! - [`jobs`] runs each command as a job that the caller starts, then polls.
//! - [`diff`] computes the binary-safe patch of the workspace from a baseline.
//! - [`seed`] extracts the tarball of the target commit, which the control plane streams, into the
//!   empty workspace.
//! - [`crates`] unpacks the crates of the lockfile, which the control plane streams, into the
//!   crate directory outside the workspace, and points the Cargo home to it.
//! - [`probe`] holds the network probes of the binary, which check that the container has no
//!   direct egress.
//! - [`scan`] runs the secret scanner of the `SecretScan` hard gate on the lines that a patch adds,
//!   which [`added`] reads. Its argv and its configuration are fixed in the agent and the image.
//!
//! The sandbox holds no credential, and the agent adds none: a job gets an empty environment,
//! except the variables of [`jobs::INHERITED_ENV`].
//!
//! Without its default `server` feature, the crate holds only [`protocol`], which builds for
//! `wasm32-unknown-unknown`: `krixis-sandbox-client` uses it from the run's Durable Object.
//!
//! Target: native.

pub mod protocol;

#[cfg(feature = "server")]
pub mod added;
#[cfg(feature = "server")]
pub mod cli;
#[cfg(feature = "server")]
pub mod crates;
#[cfg(feature = "server")]
pub mod diff;
#[cfg(feature = "server")]
pub mod jobs;
#[cfg(feature = "server")]
pub mod probe;
#[cfg(feature = "server")]
pub mod scan;
#[cfg(feature = "server")]
pub mod seed;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "server")]
pub mod workspace;

/// The version of the agent.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
