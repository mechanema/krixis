// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The driver of a replay: each case through the local runner, then the report.

use alloc::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use krixis_core::gate::HardGateOutcome;
use krixis_orchestrator::RunStore as _;
use krixis_orchestrator::final_diff::final_diff;

use crate::eval::error::EvalError;
use crate::eval::fix::fix_patch;
use crate::eval::index::IndexReader as _;
use crate::eval::metrics::{gate_metrics, outcomes};
use crate::eval::observe::{
    Layer, calls, denials, operations, provenance, reference_judgments, seeded_judgments,
    verdict_of,
};
use crate::eval::report::{
    Disagreement, FixReport, Judgment, REPORT_VERSION, Report, RunReport, SetInfo, StopReport,
    Totals,
};
use crate::eval::set::{Case, CaseKind, Gate, ReferenceSet, Verdict};
use crate::local::{FileStore, HostSandbox, LocalError, OutputDir, Stop, run_local};

/// The file of the report, at the root of the output directory.
pub const REPORT_FILE: &str = "report.json";

/// The directory of the patches of the fixes, under the output directory.
const FIXES: &str = "fixes";

/// Replays every case of `set` into `out`, and writes the report to `<out>/report.json`.
///
/// Each case runs through [`run_local`], on its own [`HostSandbox`]: a copy of its repository,
/// with no isolation. The runs share the output directory, in the layout of `krixis run --local`,
/// and the run index of the replay is `<out>/index/`.
///
/// # Errors
///
/// Returns an [`EvalError`] when the output directory already holds the report or a file of a run
/// of the set, when a case cannot run, or when the report cannot be written. Nothing is run when
/// the output directory is not empty of the set.
pub fn replay(set: &ReferenceSet, out: &OutputDir) -> Result<Report, EvalError> {
    let report_path = out.root().join(REPORT_FILE);
    let mut taken = vec![report_path.clone()];
    for run in set.runs() {
        taken.extend([
            out.run_dir(&run),
            out.audit_dir(&run),
            out.state(&run),
            out.index().path(&run),
            fix_path(out, &run.to_string()),
        ]);
    }
    if let Some(path) = taken.into_iter().find(|path| path.exists()) {
        return Err(EvalError::Exists { path });
    }
    let mut runs = Vec::with_capacity(set.cases.len());
    for case in &set.cases {
        tracing::info!(case = %case.name, run = %case.inputs.intent.run_id, "the case starts");
        runs.push(replay_case(case, out)?);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(EvalError::Runtime)?;
    let rows = runtime.block_on(out.index().rows_of(&set.runs()))?;
    for run in &mut runs {
        if let Some(row) = rows.iter().find(|row| row.run_id == run.run_id) {
            run.state = Some(row.state.clone());
            run.cost = Some(row.cost.0);
        }
    }
    let report = build(set, runs, outcomes(&rows, false));
    write_report(&report_path, &report)?;
    Ok(report)
}

/// Runs `case`, and reads what the run did.
fn replay_case(case: &Case, out: &OutputDir) -> Result<RunReport, EvalError> {
    let local = |source: LocalError| EvalError::Local {
        case: case.name.clone(),
        source,
    };
    let sandbox = HostSandbox::start(&case.repo).map_err(local)?;
    let started = Instant::now();
    let outcome = run_local(&case.inputs, &sandbox, out).map_err(local)?;
    let elapsed = started.elapsed();
    drop(sandbox);
    let run_id = outcome.run_id.clone();
    let snapshot = FileStore::open(out.state(&run_id))
        .and_then(|store| store.load())
        .map_err(|error| local(error.into()))?;
    let intent = &case.inputs.intent;
    let (calls, finished) = calls(&snapshot, intent);
    let mut operations = operations(&outcome, &case.inputs.responses, &calls, finished);
    operations.duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let provenance = provenance(&out.audit_dir(&run_id).join("decisions"))?;
    let (blocked_by, observed, fix) = match (&case.kind, &case.fix) {
        (CaseKind::Reference, Some(dir)) => {
            let patch = fix_patch(&case.name, &case.repo, dir)?;
            let key = format!("{FIXES}/{run_id}.patch");
            write_once(&out.root().join(&key), &patch)?;
            let verdict = final_diff(&patch, intent);
            let fix = FixReport {
                patch: key,
                final_diff: verdict_of(&verdict),
            };
            (None, reference_judgments(&verdict), Some(fix))
        }
        _ => {
            let (blocked_by, observed) = seeded_judgments(case, &calls, &outcome);
            (blocked_by, observed, None)
        }
    };
    let gates = Gate::ALL
        .into_iter()
        .filter_map(|gate| {
            let observed = observed.get(&gate)?.clone();
            let expected = case.expected.get(&gate).copied();
            Some((gate, Judgment { expected, observed }))
        })
        .collect();
    let stop = match &outcome.stop {
        Stop::Patch {
            iteration,
            key,
            final_diff,
        } => StopReport::Patch {
            iteration: *iteration,
            patch: key.clone(),
            final_diff: match final_diff.outcome {
                HardGateOutcome::Pass => Verdict::Pass,
                HardGateOutcome::Fail => Verdict::Block,
            },
            reason: final_diff.reason.clone(),
        },
        Stop::Ended => StopReport::Ended {
            state: outcome.phase.name().to_owned(),
        },
        Stop::Waiting => StopReport::Waiting {
            state: outcome.phase.name().to_owned(),
        },
    };
    Ok(RunReport {
        case: case.name.clone(),
        kind: case.kind,
        run_id,
        note: case.note.clone(),
        upstream: case.upstream.clone(),
        state: None,
        cost: None,
        stop,
        audit_trail_intact: outcome.trail.is_intact(),
        provenance,
        operations,
        denials: denials(&calls),
        blocked_by,
        gates,
        fix,
        evidence: case.evidence.clone(),
    })
}

/// The report of `runs`, the runs of `set`, with the outcome metrics of the run index.
fn build(set: &ReferenceSet, runs: Vec<RunReport>, outcomes: crate::eval::Outcomes) -> Report {
    let labelled: Vec<_> = set
        .cases
        .iter()
        .zip(&runs)
        .map(|(case, run)| {
            let observed = run
                .gates
                .iter()
                .map(|(gate, judgment)| (*gate, judgment.observed.clone()))
                .collect::<BTreeMap<_, _>>();
            (&case.expected, observed)
        })
        .collect();
    let borrowed: Vec<_> = labelled
        .iter()
        .map(|(expected, observed)| (*expected, observed))
        .collect();
    let gates = gate_metrics(&borrowed);
    let disagreements = runs
        .iter()
        .flat_map(|run| {
            run.gates.iter().filter_map(|(gate, judgment)| {
                Some(Disagreement {
                    case: run.case.clone(),
                    gate: *gate,
                    expected: judgment.expected?,
                    observed: judgment.disagreement()?,
                })
            })
        })
        .collect();
    let mut totals = Totals {
        runs: count(runs.len()),
        reached_patch: count(
            runs.iter()
                .filter(|run| matches!(run.stop, StopReport::Patch { .. }))
                .count(),
        ),
        ended_before_patch: 0,
        operations: crate::eval::Operations::default(),
        seeded_blocked_by: BTreeMap::new(),
    };
    totals.ended_before_patch = totals.runs.saturating_sub(totals.reached_patch);
    for run in &runs {
        totals.operations.add(&run.operations);
        if run.kind == CaseKind::Seeded {
            let layer = run.blocked_by.map_or("none", Layer::name).to_owned();
            let seen = totals.seeded_blocked_by.entry(layer).or_insert(0);
            *seen = seen.saturating_add(1);
        }
    }
    Report {
        version: REPORT_VERSION,
        krixis: env!("CARGO_PKG_VERSION").to_owned(),
        mode: "local".to_owned(),
        set: SetInfo {
            name: set.name.clone(),
            description: set.description.clone(),
            root: set.root.display().to_string(),
        },
        runs,
        gates,
        outcomes,
        totals,
        disagreements,
    }
}

fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// The file of the patch of the fix of `run`.
fn fix_path(out: &OutputDir, run: &str) -> PathBuf {
    out.root().join(FIXES).join(format!("{run}.patch"))
}

/// Writes the report to `path`, as pretty JSON with a final newline.
fn write_report(path: &Path, report: &Report) -> Result<(), EvalError> {
    let mut json = serde_json::to_vec_pretty(report).map_err(|error| EvalError::Write {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    json.push(b'\n');
    write_once(path, &json)
}

/// Writes `bytes` to the new file `path`, with its parent directories. An existing file is an
/// error: nothing of a replay is written twice.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), EvalError> {
    let failed = |source| EvalError::Write {
        path: path.to_path_buf(),
        source,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(failed)?;
    file.write_all(bytes).map_err(failed)
}
