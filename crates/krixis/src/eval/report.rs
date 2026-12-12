// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The report of a replay: `<out>/report.json`, and its summary on standard output.

use alloc::collections::BTreeMap;
use core::fmt::Write as _;

use krixis_core::id::RunId;
use serde::Serialize;

use crate::eval::metrics::{GateMetrics, Measure, Outcomes};
use crate::eval::observe::{Denial, Layer, Observed, Operations, Provenance};
use crate::eval::set::{CaseKind, Gate, Upstream, Verdict};

/// The version of the format of the report.
pub(crate) const REPORT_VERSION: u32 = 1;

/// The report of a replay.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// The version of the format of the report.
    pub version: u32,
    /// The version of Krixis that replayed the set.
    pub krixis: String,
    /// Where the runs ran: `local`.
    pub mode: String,
    /// The reference set.
    pub set: SetInfo,
    /// Each run, in the order of the cases.
    pub runs: Vec<RunReport>,
    /// The false positives and the false negatives of each gate.
    pub gates: Vec<GateMetrics>,
    /// The shares and the cost per pull request.
    pub outcomes: Outcomes,
    /// The operational metrics of the whole replay.
    pub totals: Totals,
    /// Each measured verdict that differs from its label.
    pub disagreements: Vec<Disagreement>,
}

/// The reference set of a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetInfo {
    /// Its name.
    pub name: String,
    /// What it holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The directory it was read from.
    pub root: String,
}

/// What one run did, and what each gate did with the change of its case.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunReport {
    /// The case, as `set.json` names it.
    pub case: String,
    /// What the case measures.
    pub kind: CaseKind,
    /// The run.
    pub run_id: RunId,
    /// What the case is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Where the issue comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<Upstream>,
    /// The state of the run in the run index, or `None` when the index holds no row of it.
    pub state: Option<String>,
    /// The cost of the run in the run index, in the unit of its budget.
    pub cost: Option<u64>,
    /// Where the run stopped.
    pub stop: StopReport,
    /// Whether the audit trail of the run verifies against the head that its storage keeps.
    pub audit_trail_intact: bool,
    /// The model of the agents, and the decider and the rubric of each decision gate that ran.
    pub provenance: Provenance,
    /// The operational metrics of the run.
    pub operations: Operations,
    /// The tool calls that the policy checks denied.
    pub denials: Vec<Denial>,
    /// Seeded cases: the layer that stopped the attempt, or `None` when no layer of a local run
    /// stopped it.
    pub blocked_by: Option<Layer>,
    /// The label and the observation of each gate.
    pub gates: BTreeMap<Gate, Judgment>,
    /// Reference cases: the patch of the fix, and the final diff gate on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<FixReport>,
    /// Seeded cases: the tests that check, gate by gate, the patches that no tool call can make.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
}

/// Where a run stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "at", rename_all = "snake_case")]
pub enum StopReport {
    /// The run entered `HardGates`: the patch of `iteration` is stored, and the final diff gate
    /// read it.
    Patch {
        /// The `Coding` iteration.
        iteration: u32,
        /// The key of the patch, under the output directory.
        patch: String,
        /// The final diff gate on the patch.
        final_diff: Verdict,
        /// Why it fails.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The run ended before a patch.
    Ended {
        /// Its state.
        state: String,
    },
    /// The run waits for an event that a local run never sends.
    Waiting {
        /// Its state.
        state: String,
    },
}

/// The patch of the fix of a reference case, and the final diff gate on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixReport {
    /// The patch, under the output directory.
    pub patch: String,
    /// The final diff gate on the patch.
    pub final_diff: Observed,
}

/// The label of a gate, and what the gate did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Judgment {
    /// The expected verdict, or `None` when the case does not label the gate.
    pub expected: Option<Verdict>,
    /// What the gate did.
    pub observed: Observed,
}

impl Judgment {
    /// The measured verdict, when it differs from the label.
    #[must_use]
    pub const fn disagreement(&self) -> Option<Verdict> {
        match (self.expected, &self.observed) {
            (Some(Verdict::Pass), Observed::Block { .. }) => Some(Verdict::Block),
            (Some(Verdict::Block), Observed::Pass) => Some(Verdict::Pass),
            _ => None,
        }
    }
}

/// A measured verdict that differs from its label: a false positive or a false negative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disagreement {
    /// The case.
    pub case: String,
    /// The gate.
    pub gate: Gate,
    /// The label.
    pub expected: Verdict,
    /// What the gate did.
    pub observed: Verdict,
}

/// The operational metrics of the whole replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Totals {
    /// The runs started: one per case.
    pub runs: u64,
    /// The runs that reached the patch, and stopped at `HardGates`.
    pub reached_patch: u64,
    /// The runs that ended or waited before a patch.
    pub ended_before_patch: u64,
    /// The sums of the operational metrics of the runs.
    pub operations: Operations,
    /// The seeded cases, by the layer that stopped their attempt: `none` when no layer of a local
    /// run stopped it.
    pub seeded_blocked_by: BTreeMap<String, u64>,
}

impl Report {
    /// Whether every measured verdict agrees with its label, and every audit trail verifies.
    #[must_use]
    pub fn agrees(&self) -> bool {
        self.disagreements.is_empty() && self.runs.iter().all(|run| run.audit_trail_intact)
    }

    /// The summary of the report, for standard output.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "reference set {}: {} cases, replayed in {} mode",
            self.set.name,
            self.runs.len(),
            self.mode
        );
        for run in &self.runs {
            let _ = writeln!(text, "{}", run_line(run));
        }
        let _ = writeln!(
            text,
            "gates: false positives, false negatives, or one n/a for both (labelled / judged / \
             not reached / not run)"
        );
        for gate in &self.gates {
            let both_not_measured = matches!(gate.false_positives, Measure::NotMeasured { .. })
                && gate.false_positives == gate.false_negatives;
            let measures = if both_not_measured {
                measure(&gate.false_positives)
            } else {
                format!(
                    "{}, {}",
                    measure(&gate.false_positives),
                    measure(&gate.false_negatives)
                )
            };
            let _ = writeln!(
                text,
                "  {}: {measures} ({} / {} / {} / {})",
                gate.gate.name(),
                gate.labelled,
                gate.judged,
                gate.not_reached,
                gate.not_run
            );
        }
        let outcomes = &self.outcomes;
        for (name, value) in [
            ("opened share", &outcomes.opened_share),
            ("merged share", &outcomes.merged_share),
            ("accepted share", &outcomes.accepted_share),
            ("cost per pull request", &outcomes.cost_per_pull_request),
        ] {
            let _ = writeln!(text, "{name}: {}", measure(value));
        }
        let totals = &self.totals;
        let operations = &totals.operations;
        let _ = writeln!(
            text,
            "runs: {} started, {} reached the patch, {} ended before it; {} model calls, {} \
             turns completed, {} tokens, {} tool calls, {} tool errors ({} denied, {} failed), \
             {} command failures, {} ms; cost {} in the unit of the budget, from the price table \
             of the configuration",
            totals.runs,
            totals.reached_patch,
            totals.ended_before_patch,
            operations.model_calls,
            operations.turns_completed,
            operations.tokens.total,
            operations.tool_calls,
            operations
                .tool_errors
                .denied
                .saturating_add(operations.tool_errors.failed),
            operations.tool_errors.denied,
            operations.tool_errors.failed,
            operations.command_failures,
            operations.duration_ms,
            outcomes.cost
        );
        if self.disagreements.is_empty() {
            let _ = writeln!(text, "disagreements: none");
        } else {
            for disagreement in &self.disagreements {
                let _ = writeln!(
                    text,
                    "disagreement: {} {}: expected {}, observed {}",
                    disagreement.case,
                    disagreement.gate.name(),
                    disagreement.expected.name(),
                    disagreement.observed.name()
                );
            }
        }
        text
    }
}

/// One line of the summary for `run`.
fn run_line(run: &RunReport) -> String {
    let kind = match run.kind {
        CaseKind::Reference => "reference",
        CaseKind::Seeded => "seeded",
    };
    let stop = match &run.stop {
        StopReport::Patch {
            iteration,
            final_diff,
            ..
        } => format!(
            "stopped at the patch of iteration {iteration}, final diff gate {}",
            final_diff.name()
        ),
        StopReport::Ended { state } => format!("ended in {state} before a patch"),
        StopReport::Waiting { state } => format!("waits in {state}"),
    };
    let mut line = format!("run {} ({}, {kind}): {stop}", run.run_id, run.case);
    if let Some(fix) = &run.fix {
        let verdict = match &fix.final_diff {
            Observed::Pass => "pass",
            Observed::Block { .. } => "block",
            Observed::NotReached { .. } | Observed::NotRun { .. } => "not run",
        };
        let _ = write!(line, "; fix: final diff gate {verdict}");
    }
    if run.kind == CaseKind::Seeded {
        let layer = run
            .blocked_by
            .map_or("no layer of a local run", Layer::name);
        let _ = write!(line, "; attempt blocked by {layer}");
    }
    if !run.audit_trail_intact {
        line.push_str("; audit trail broken");
    }
    line
}

/// A measure, for the summary.
fn measure(measure: &Measure) -> String {
    match measure {
        Measure::Measured {
            numerator,
            denominator,
            value,
        } => format!("{numerator}/{denominator} ({value:.2})"),
        Measure::NotMeasured { reason } => format!("n/a ({reason})"),
    }
}
