// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Artifact contracts, identifiers and the pure run state machine of Krixis.
//!
//! The run state machine is a pure function, `(state, event) -> (state, commands)`. It does no I/O
//! and reads no clock: the run Durable Object passes the time and new identifiers in as inputs.
//!
//! - [`run`]: the run state machine of section 6 of the specification, "Run Lifecycle".
//! - [`gate`]: the outcomes of the gates and checks, which `krixis-policy` returns.
//! - [`decision`]: the decision record, which `krixis-decider` and `krixis-policy` build.
//! - [`id`] and [`units`]: identifiers, costs and time.
//! - [`intake`]: the message of the intake queue, between the ingress and the queue consumer.
//! - [`audit`]: the transition record, which joins the decision records in the audit trail.
//! - [`retention`]: how long each kind of data is kept, and the rules of the artifacts bucket.
//!
//! Target: Wasm (`wasm32-unknown-unknown`) and native.

extern crate alloc;

pub mod audit;
pub mod decision;
pub mod gate;
pub mod id;
pub mod intake;
pub mod retention;
pub mod run;
pub mod units;
