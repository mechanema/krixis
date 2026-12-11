// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The errors of the evaluation harness.
//!
//! A run that escalates, or a gate that disagrees with its label, is not an error: the
//! [`Report`](crate::eval::Report) holds it. The harness fails when it cannot read the reference
//! set, cannot run a case, or cannot write the report.

use std::io;
use std::path::PathBuf;

use krixis_core::id::RunId;
use krixis_orchestrator::{IndexError, SandboxError};

use crate::local::LocalError;

/// Why a replay could not run.
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    /// A file or a directory of the reference set could not be read.
    #[error("cannot read {path:?}")]
    Read {
        /// The file or the directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// A file of the reference set is not the JSON it should be.
    #[error("{path:?} is not valid")]
    Parse {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: serde_json::Error,
    },
    /// The reference set breaks one of its rules.
    #[error("{path:?}: {reason}")]
    Invalid {
        /// The file or the directory.
        path: PathBuf,
        /// The rule.
        reason: String,
    },
    /// Two cases name the same run.
    #[error("cases {first:?} and {second:?} both name run {run}: each case needs its own run_id")]
    DuplicateRun {
        /// The run.
        run: RunId,
        /// The first case.
        first: String,
        /// The second case.
        second: String,
    },
    /// The output directory already holds a report or a file of a run of the set.
    #[error("the output directory already holds {path:?}: choose another directory")]
    Exists {
        /// The file or directory that exists.
        path: PathBuf,
    },
    /// A case could not run: its inputs, its sandbox or its stores.
    #[error("case {case:?} could not run")]
    Local {
        /// The case.
        case: String,
        /// Why.
        #[source]
        source: LocalError,
    },
    /// The sandbox agent failed while it wrote the patch of the fix of a case.
    #[error("case {case:?}: the sandbox agent failed on the fix")]
    Fix {
        /// The case.
        case: String,
        /// Why.
        #[source]
        source: SandboxError,
    },
    /// The run index could not be read.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// A file of the output could not be written.
    #[error("cannot write {path:?}")]
    Write {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The async runtime could not start.
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),
}
