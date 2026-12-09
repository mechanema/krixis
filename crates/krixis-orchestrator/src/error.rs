// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The errors of the loop.
//!
//! A command that fails is not an error of the loop: the run gets `CommandFailed`, and its retry
//! rule decides. An event that the state machine rejects is dropped and reported. The loop fails
//! only when it cannot store what it did, or when its caller breaks a precondition.

use krixis_core::id::RunId;
use krixis_decider::CanonicalJsonError;

use crate::ports::ArtifactError;
use crate::store::StoreError;

/// Why the loop stopped. Nothing after the last stored commit happened: the host calls the loop
/// again, and it goes on from the stored state.
#[derive(Debug, thiserror::Error)]
pub enum LoopError {
    /// The storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// `intent.json` could not be written. The intent is not applied: the queue consumer delivers
    /// it again.
    #[error("cannot store intent.json")]
    Intent(#[source] ArtifactError),
    /// The intent names another run than its start.
    #[error("the intent is for run {intent}, the start for run {start}")]
    RunMismatch {
        /// The run of the intent.
        intent: RunId,
        /// The run of the start.
        start: RunId,
    },
    /// `IntentReceived` reached [`Orchestrator::deliver`](crate::Orchestrator::deliver): a run
    /// starts with [`Orchestrator::start`](crate::Orchestrator::start), which also stores its
    /// intent.
    #[error("a run starts with Orchestrator::start, which stores its intent")]
    StartWithoutIntent,
    /// A record of the audit trail has no canonical JSON (issue #17). The event is not applied: a
    /// state change is never stored without its record.
    #[error("a record of the audit trail has no canonical JSON")]
    Audit(#[source] CanonicalJsonError),
}
