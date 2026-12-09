// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Client of the sandbox agent, `krixis-sandbox-agent`, used from the run Durable Object.
//!
//! The run's Durable Object owns a Cloudflare Container. [`container::ensure_started`] starts it
//! with internet access off, and [`container::ContainerTransport`] reaches the agent through
//! `get_tcp_port`. [`SandboxClient`] speaks the [`protocol`] of the agent over any [`Transport`].
//!
//! # Long commands
//!
//! Each step of the Durable Object must fit in one alarm, so no call blocks until a command ends:
//!
//! 1. [`SandboxClient::exec`] starts a job under an id that the Durable Object chooses and stores
//!    first: the idempotency key of the command. Retrying the call after an eviction returns the
//!    same job instead of starting the command twice.
//! 2. The call may wait up to `wait_ms` for the job: a short command finishes in this one call.
//! 3. Otherwise the Durable Object records the job as in flight and sets an alarm. On the alarm,
//!    [`SandboxClient::job`] polls the job, again with a bounded wait. The result is fed back to
//!    the state machine as an event.
//! 4. A job that runs past its timeout is killed by the agent. An unknown job
//!    ([`ClientError::is_job_not_found`]) or a new boot id means the container restarted: the
//!    command failed, and the workspace is gone.
//!
//! # Features
//!
//! - `container`, on by default: the `container` module, the Container of the run's Durable
//!   Object, over the `worker` crate. The local runner (issue #23) turns it off: it brings its own
//!   [`Transport`], and builds natively without `worker`.
//!
//! Target: Wasm (`wasm32-unknown-unknown`), and native without the `container` feature.

pub mod client;
#[cfg(feature = "container")]
pub mod container;
pub mod transport;

pub use client::{ClientError, SandboxClient};
pub use krixis_sandbox_agent::protocol;
pub use transport::{
    BodyChunks, HttpRequest, HttpResponse, MAX_REPLY_BYTES, Method, Transport, TransportError,
    read_body,
};
