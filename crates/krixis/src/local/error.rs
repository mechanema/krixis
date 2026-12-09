// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The errors of the local runner.
//!
//! A run that escalates or closes is not an error: [`run_local`](crate::local::run_local) returns
//! its [`Outcome`](crate::local::Outcome). The runner fails when it cannot read its inputs, cannot
//! prepare the sandbox, or the loop cannot store what it did.

use std::io;
use std::path::PathBuf;

use krixis_core::id::RunId;
use krixis_decider::ValueError;
use krixis_orchestrator::{ArtifactError, LoopError, StoreError, TrailError};
use krixis_sandbox_agent::server::ServeError;

use crate::local::seed::SeedError;

/// Why a local run could not run.
#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    /// An input file could not be read.
    #[error("cannot read {path:?}")]
    Read {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// An input file is not the JSON it should be.
    #[error("{path:?} is not valid")]
    Parse {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: serde_json::Error,
    },
    /// The configuration turns GitHub writes on. Local mode never writes to GitHub.
    #[error("the configuration sets run.github_writes to true: local mode never writes to GitHub")]
    GitHubWrites,
    /// The output directory already holds files of this run. Artifacts are written once, so a
    /// second run would keep the first one's.
    #[error(
        "the output directory already holds {path:?} for run {run}: choose another directory, or \
         another run_id"
    )]
    RunExists {
        /// The run.
        run: RunId,
        /// The file or directory that exists.
        path: PathBuf,
    },
    /// The workspace could not be seeded from the repository.
    #[error("cannot copy the repository {repo:?} into the workspace")]
    Seed {
        /// The repository.
        repo: PathBuf,
        /// Why.
        #[source]
        source: SeedError,
    },
    /// The sandbox agent could not start on the workspace.
    #[error("cannot start the sandbox agent")]
    Agent(#[source] ServeError),
    /// A directory or a file of the runner could not be created or written.
    #[error("cannot write {path:?}")]
    Write {
        /// The file or directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The run storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The artifact store failed.
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    /// The audit trail could not be read back.
    #[error(transparent)]
    Trail(#[from] TrailError),
    /// The loop could not store what it did.
    #[error(transparent)]
    Loop(#[from] LoopError),
    /// The state machine created no run from the intent.
    #[error("the run did not start: {}", dropped.join("; "))]
    NotStarted {
        /// Why the loop dropped the start.
        dropped: Vec<String>,
    },
    /// The run entered `HardGates`, and the patch of its iteration is not stored.
    #[error("the run is in HardGates, and its patch {key} is not stored")]
    MissingPatch {
        /// The key of the patch.
        key: String,
    },
    /// The confidence of the mock decider is not a confidence.
    #[error("invalid confidence of the mock decider")]
    Confidence(#[source] ValueError),
    /// The async runtime could not start.
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),
    /// The run did not stop within the wakes the runner allows: a loop that never ends.
    #[error("the run did not stop within {0} wakes")]
    TooManyWakes(u32),
}
