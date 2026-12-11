// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The driver of a local run: it starts the run, then wakes it at each alarm, as the run's
//! Durable Object does, until the patch is taken.

use core::time::Duration;
use std::path::{Path, PathBuf};

use krixis_agent::ReplayClient;
use krixis_core::gate::HardGateOutcome;
use krixis_core::id::{EventId, RunId};
use krixis_core::run::{ActivePhase, KillSwitch, Phase, Run, Start};
use krixis_decider::{Confidence, MockDecider};
use krixis_orchestrator::final_diff::{FinalDiff, final_diff};
use krixis_orchestrator::github::NoGitHub;
use krixis_orchestrator::layout;
use krixis_orchestrator::prefetch::NoRegistry;
use krixis_orchestrator::shadow::NoShadow;
use krixis_orchestrator::{
    ArtifactStore as _, AuditTrail as _, Clock as _, CommandError, FixedSwitch, Orchestrator,
    Ports, Report, RunIndex as _, RunStore as _, Sandbox, Verification, verify,
};

use crate::local::artifacts::DirArtifacts;
use crate::local::clock::SystemClock;
use crate::local::config::Inputs;
use crate::local::error::LocalError;
use crate::local::index::FileIndex;
use crate::local::store::FileStore;

/// The confidence of every answer of the mock decider: each answer meets its question.
pub const MOCK_CONFIDENCE: f64 = 0.95;

/// The id of the event that starts a local run. A local run has no webhook delivery.
const START_EVENT: &str = "local-start";

/// The most wakes of one local run. The limits of the run (budget, duration, retries, rounds)
/// stop it long before: this only fails closed on a loop that never ends.
const MAX_WAKES: u32 = 10_000;

/// Where a local run writes, under one directory:
///
/// ```text
/// <root>/
///   runs/<run_id>/...       the artifacts, in the R2 layout of section 8
///   audit/<run_id>/...      the audit trail: the decision records and the transition records
///   state/<run_id>.json     the run storage: the rows of the run's Durable Object
///   index/<run_id>.json     the run index: the row of D1, the same fields
/// ```
#[derive(Debug, Clone)]
pub struct OutputDir {
    root: PathBuf,
}

impl OutputDir {
    /// The output under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The artifacts of every run.
    #[must_use]
    pub fn artifacts(&self) -> DirArtifacts {
        DirArtifacts::new(&self.root)
    }

    /// The artifacts of `run`: `<root>/runs/<run_id>`.
    #[must_use]
    pub fn run_dir(&self, run: &RunId) -> PathBuf {
        self.root.join("runs").join(run.as_str())
    }

    /// The audit trail of `run`: `<root>/audit/<run_id>`.
    #[must_use]
    pub fn audit_dir(&self, run: &RunId) -> PathBuf {
        self.root.join("audit").join(run.as_str())
    }

    /// The file of an artifact key, such as a key of [`layout`].
    #[must_use]
    pub fn artifact(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    /// The run storage of `run`: `<root>/state/<run_id>.json`.
    #[must_use]
    pub fn state(&self, run: &RunId) -> PathBuf {
        self.root.join("state").join(format!("{run}.json"))
    }

    /// The run index.
    #[must_use]
    pub fn index(&self) -> FileIndex {
        FileIndex::new(self.root.join("index"))
    }
}

/// Where a local run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The run entered `HardGates`: the patch of `iteration` is stored under `key`, and the final
    /// diff gate read it. No hard gate ran.
    Patch {
        /// The `Coding` iteration.
        iteration: u32,
        /// The key of the patch: `runs/<run_id>/context/patch-<iteration>.patch`.
        key: String,
        /// The final diff gate on the patch, as the loop computed it.
        final_diff: FinalDiff,
    },
    /// The run reached a terminal state before a patch: `Escalated`, or `Closed`.
    Ended,
    /// The run waits for an event that a local run never sends, such as a human answer.
    Waiting,
}

/// What a local run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The run.
    pub run_id: RunId,
    /// Its state when the runner stopped.
    pub phase: Phase,
    /// Where it stopped.
    pub stop: Stop,
    /// The attempts of commands that failed on the way, and why.
    pub failures: Vec<CommandError>,
    /// What the verifier found in the audit trail of the run, against the head of the chain that
    /// the run storage holds (issue #17).
    pub trail: Verification,
    /// How many recorded responses [`ReplayClient`] served: the model calls of the run, in order.
    /// A call that found no response left is not counted. The evaluation harness (issue #34)
    /// reads the usage of these responses.
    pub model_calls: usize,
}

impl Outcome {
    /// Whether the run reached a patch that passes the final diff gate, with an intact audit
    /// trail.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.trail.is_intact()
            && matches!(
                &self.stop,
                Stop::Patch { final_diff, .. } if final_diff.outcome == HardGateOutcome::Pass
            )
    }
}

/// Runs `inputs` from triage to the patch, on `sandbox`, and writes the artifacts, the run storage
/// and the run index under `out`.
///
/// The loop is the one of the run's Durable Object, with its ports replaced: [`FileStore`],
/// [`DirArtifacts`], [`FileIndex`], [`ReplayClient`] over `inputs.responses`, [`MockDecider`] at
/// [`MOCK_CONFIDENCE`], [`SystemClock`], and the kill switch off. The runner wakes the run at
/// each alarm, one command per wake, and stops as soon as the run enters `HardGates`, before any
/// hard gate runs ([`Stop::Patch`]), or ends ([`Stop::Ended`]).
///
/// It runs on a tokio runtime of one thread: the ports have no `Send` bound, and the sandbox
/// agent supervises its commands from spawned tasks, which run while the runner awaits.
///
/// # Errors
///
/// Returns a [`LocalError`] when `out` already holds files of the run, when the runtime cannot
/// start, or when the loop cannot store what it did. A run that escalates is an [`Outcome`], not
/// an error.
pub fn run_local<X: Sandbox>(
    inputs: &Inputs,
    sandbox: &X,
    out: &OutputDir,
) -> Result<Outcome, LocalError> {
    let run_id = inputs.intent.run_id.clone();
    // The audit trail of an earlier run would hold other records under the same keys.
    for dir in [out.run_dir(&run_id), out.audit_dir(&run_id)] {
        if dir.exists() {
            return Err(LocalError::RunExists {
                run: run_id,
                path: dir,
            });
        }
    }
    let state = out.state(&run_id);
    if state.exists() {
        return Err(LocalError::RunExists {
            run: run_id,
            path: state,
        });
    }
    let store = FileStore::create(&state)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(LocalError::Runtime)?;
    let confidence = Confidence::try_from(MOCK_CONFIDENCE).map_err(LocalError::Confidence)?;
    let local = Local {
        inputs,
        store: &store,
        model: &ReplayClient::new(inputs.responses.clone()),
        sandbox,
        decider: &MockDecider::meeting(confidence),
        artifacts: &out.artifacts(),
        index: &out.index(),
    };
    runtime.block_on(local.run())
}

/// The ports of one local run.
struct Local<'a, X> {
    inputs: &'a Inputs,
    store: &'a FileStore,
    model: &'a ReplayClient,
    sandbox: &'a X,
    decider: &'a MockDecider,
    artifacts: &'a DirArtifacts,
    index: &'a FileIndex,
}

impl<X: Sandbox> Local<'_, X> {
    async fn run(&self) -> Result<Outcome, LocalError> {
        let mut settings = self.inputs.config.settings.clone();
        // One command per wake, so that the runner stops right after the patch: in one wake, the
        // loop would go on to the first hard gate.
        settings.max_commands_per_wake = 1;
        let orchestrator = Orchestrator::new(
            Ports {
                store: self.store,
                model: self.model,
                sandbox: self.sandbox,
                decider: self.decider,
                artifacts: self.artifacts,
                clock: &SystemClock,
                github: &NoGitHub,
                switch: &FixedSwitch(KillSwitch::Off),
                trail: self.artifacts,
                // The host seeds the workspace: the loop runs no crate prefetch.
                registry: &NoRegistry,
                // The local runner has no Workers AI binding: a gate that names a shadow decider logs
                // a failed shadow call, and decides as before.
                shadow: &NoShadow,
            },
            &settings,
        );
        let intent = self.inputs.intent.clone();
        let run_id = intent.run_id.clone();
        let start = Start {
            run_id: run_id.clone(),
            requester: self.inputs.config.requester.clone(),
            config: self.inputs.config.run,
        };
        tracing::info!(run = %run_id, "the local run starts");
        let mut report = orchestrator
            .start(EventId::new(START_EVENT), intent, start)
            .await?;
        let mut failures = Vec::new();
        let mut wakes: u32 = 0;
        loop {
            self.record(&report, &mut failures).await;
            let Some(phase) = report.phase else {
                return Err(LocalError::NotStarted {
                    dropped: report.dropped,
                });
            };
            let stop = if phase == Phase::Active(ActivePhase::HardGates) {
                Some(self.patch(&run_id).await?)
            } else if phase.is_terminal() {
                Some(Stop::Ended)
            } else if report.next_alarm.is_none() {
                Some(Stop::Waiting)
            } else {
                None
            };
            if let Some(stop) = stop {
                tracing::info!(run = %run_id, phase = phase.name(), "the local run stops");
                let records = self.artifacts.list(&run_id).await?;
                let trail = verify(&run_id, &records, Some(&self.store.load()?.chain));
                return Ok(Outcome {
                    run_id,
                    phase,
                    stop,
                    failures,
                    trail,
                    model_calls: self.model.requests().len(),
                });
            }
            if wakes == MAX_WAKES {
                return Err(LocalError::TooManyWakes(MAX_WAKES));
            }
            wakes = wakes.saturating_add(1);
            if let Some(due) = report.next_alarm {
                // An async sleep: the tasks of the sandbox agent run meanwhile.
                let wait = due.saturating_since(SystemClock.now());
                tokio::time::sleep(Duration::from_millis(wait.0)).await;
            }
            report = orchestrator.wake().await?;
        }
    }

    /// Writes the row of the latest state change of `report` to the run index, as the run's
    /// Durable Object does, and keeps the failures of `report`. The loop logs each failure of a
    /// command when it happens. A row that cannot be written is logged and does not stop the run:
    /// the index is a derived view, and the next state change writes the whole row again.
    async fn record(&self, report: &Report, failures: &mut Vec<CommandError>) {
        if let Some(row) = report.index_rows.last()
            && let Err(error) = self.index.record(row).await
        {
            tracing::warn!(run = %row.run_id, revision = row.revision, %error, "the row of the run index was not written");
        }
        failures.extend(report.failures.iter().cloned());
    }

    /// The patch of the last iteration, and the final diff gate on it.
    async fn patch(&self, run_id: &RunId) -> Result<Stop, LocalError> {
        let iteration = self.store.load()?.run.as_ref().map_or(0, Run::iterations);
        let key = layout::working_patch(run_id, iteration);
        let patch = self
            .artifacts
            .get(&key)
            .await?
            .ok_or_else(|| LocalError::MissingPatch { key: key.clone() })?;
        Ok(Stop::Patch {
            iteration,
            final_diff: final_diff(&patch, &self.inputs.intent),
            key,
        })
    }
}
