// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The loop, run natively: in-memory storage, recorded model replies, the mock decider and a fake
//! sandbox whose patches are written as `git diff` writes them, so that the final diff gate of
//! `krixis-policy` reads them.

mod context;
mod crash;
mod decider;
mod events;
mod gateway;
mod github;
mod hard_gates;
pub(crate) mod harness;
mod prefetch;
mod run;
mod secret_scan;
mod seed;
mod shadow;
mod tools;
mod trail;
