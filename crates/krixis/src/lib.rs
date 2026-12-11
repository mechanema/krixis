// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Krixis command-line tool, local runner and evaluation harness.
//!
//! The binary is the command-line tool. This library holds the local runner of issue #23,
//! [`local`]: the loop of `krixis-orchestrator`, the one the run's Durable Object drives, on local
//! implementations of its ports, so that a run goes from triage to the patch on one machine,
//! without Cloudflare and without network. It also holds the evaluation harness of issue #34,
//! [`eval`], which replays a reference set through the local runner and reports the metrics of
//! the roadmap.
//!
//! Target: native only.

extern crate alloc;

pub mod eval;
pub mod local;
