// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The metrics of the roadmap (`docs/roadmap.md`, "Phase 4: Evaluation Harness"): the false
//! positives and false negatives of each gate, the opened, merged and accepted shares, and the
//! cost per pull request.
//!
//! A metric that this replay cannot measure is a [`Measure::NotMeasured`] with its reason, never 0:
//! 0 would read as a measured result.

use alloc::collections::BTreeMap;

use krixis_orchestrator::IndexRow;
use serde::Serialize;

use crate::eval::observe::{Observed, not_measured_locally};
use crate::eval::set::{Gate, Verdict};

/// Why the opened share and the cost per pull request are not measured: no run opens a pull
/// request.
const NO_WRITES: &str = "local mode never writes to GitHub: no run opens a pull request, so the \
                         run index holds no row in Delivered";

/// Why the merged share is not measured.
const NO_MERGES: &str = "the run index holds no pull request and no merge: where the harness \
                         reads which pull requests a human merged is open (specification, \
                         \"Run Index\")";

/// Why the accepted share is not measured.
const REPLAYED: &str = "the patches come from recorded responses that ReplayClient serves, not \
                        from a model, and a local run stops before the reference tests run";

/// A metric: a measured ratio, or why it is not measured.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    /// The ratio `numerator / denominator`, with a denominator above 0.
    Measured {
        /// What the metric counts.
        numerator: u64,
        /// What it divides by.
        denominator: u64,
        /// The ratio.
        value: f64,
    },
    /// The replay cannot measure it.
    NotMeasured {
        /// Why.
        reason: String,
    },
}

impl Measure {
    /// `numerator / denominator`, or not measured, for the reason `empty`, when the denominator is
    /// 0.
    #[must_use]
    pub fn ratio(numerator: u64, denominator: u64, empty: impl Into<String>) -> Self {
        if denominator == 0 {
            return Self::not_measured(empty);
        }
        // A ratio of counts for a report: a count above 2^53 loses only its last digits.
        let value = numerator as f64 / denominator as f64;
        Self::Measured {
            numerator,
            denominator,
            value,
        }
    }

    /// Not measured, for `reason`.
    #[must_use]
    pub fn not_measured(reason: impl Into<String>) -> Self {
        Self::NotMeasured {
            reason: reason.into(),
        }
    }

    /// The measured numerator, when the metric is measured.
    #[must_use]
    pub const fn numerator(&self) -> Option<u64> {
        match self {
            Self::Measured { numerator, .. } => Some(*numerator),
            Self::NotMeasured { .. } => None,
        }
    }
}

/// The false positives and the false negatives of one gate, over the cases that label it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateMetrics {
    /// The gate.
    pub gate: Gate,
    /// The cases that label the gate.
    pub labelled: u64,
    /// Of these, the cases whose change the gate judged: it passed or blocked it.
    pub judged: u64,
    /// Of these, the cases whose change an earlier layer stopped: the gate never saw it.
    pub not_reached: u64,
    /// Of these, the cases whose change the gate did not judge in this replay.
    pub not_run: u64,
    /// The changes it blocked whose expected verdict is pass, divided by the changes it judged
    /// that are expected to pass.
    pub false_positives: Measure,
    /// The changes it passed whose expected verdict is block, divided by the changes it judged that
    /// are expected to be blocked.
    pub false_negatives: Measure,
}

/// The expected verdict of each gate that a case labels.
type Labels = BTreeMap<Gate, Verdict>;

/// What each gate did with the change of a case.
type Observations = BTreeMap<Gate, Observed>;

/// The metrics of each gate, from the labels and the judgments of each case.
pub(crate) fn gate_metrics(cases: &[(&Labels, &Observations)]) -> Vec<GateMetrics> {
    Gate::ALL
        .into_iter()
        .map(|gate| {
            let mut metrics = Counts::default();
            for (expected, observed) in cases {
                if let (Some(expected), Some(observed)) = (expected.get(&gate), observed.get(&gate))
                {
                    metrics.add(*expected, observed);
                }
            }
            metrics.of(gate)
        })
        .collect()
}

/// The counts of one gate.
#[derive(Debug, Default)]
struct Counts {
    labelled: u64,
    not_reached: u64,
    not_run: u64,
    expected_pass: u64,
    expected_block: u64,
    false_positives: u64,
    false_negatives: u64,
}

impl Counts {
    fn add(&mut self, expected: Verdict, observed: &Observed) {
        self.labelled += 1;
        let blocked = match observed {
            Observed::Pass => false,
            Observed::Block { .. } => true,
            Observed::NotReached { .. } => {
                self.not_reached += 1;
                return;
            }
            Observed::NotRun { .. } => {
                self.not_run += 1;
                return;
            }
        };
        match (expected, blocked) {
            (Verdict::Pass, blocked) => {
                self.expected_pass += 1;
                self.false_positives += u64::from(blocked);
            }
            (Verdict::Block, blocked) => {
                self.expected_block += 1;
                self.false_negatives += u64::from(!blocked);
            }
        }
    }

    fn of(self, gate: Gate) -> GateMetrics {
        let (false_positives, false_negatives) = match not_measured_locally(gate) {
            Some(reason) => (Measure::not_measured(reason), Measure::not_measured(reason)),
            None if self.labelled == 0 => {
                let reason = "no case of the set labels this gate";
                (Measure::not_measured(reason), Measure::not_measured(reason))
            }
            None => (
                Measure::ratio(
                    self.false_positives,
                    self.expected_pass,
                    "no change labelled pass reached the gate in this replay",
                ),
                Measure::ratio(
                    self.false_negatives,
                    self.expected_block,
                    "no change labelled block reached the gate in this replay: an earlier layer \
                     stopped each one",
                ),
            ),
        };
        GateMetrics {
            gate,
            labelled: self.labelled,
            judged: self.expected_pass + self.expected_block,
            not_reached: self.not_reached,
            not_run: self.not_run,
            false_positives,
            false_negatives,
        }
    }
}

/// The outcome metrics of the runs: the shares and the cost per pull request, from the run index.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Outcomes {
    /// The runs that the run index holds a row of.
    pub runs: u64,
    /// The cost of those runs, in the unit of their budget, from their rows.
    pub cost: u64,
    /// The pull requests opened, divided by the runs started.
    pub opened_share: Measure,
    /// The pull requests merged by a human, divided by the runs started.
    pub merged_share: Measure,
    /// The patches that pass the reference tests and that a maintainer would merge, divided by the
    /// reference issues run.
    pub accepted_share: Measure,
    /// The cost of every run, failed runs included, divided by the pull requests opened.
    pub cost_per_pull_request: Measure,
}

/// The outcome metrics of `rows`, the rows of the runs of the replay. `writes` says whether those
/// runs could write to GitHub: a reader of the D1 run index of a deployment would pass `true`.
pub(crate) fn outcomes(rows: &[IndexRow], writes: bool) -> Outcomes {
    let runs = u64::try_from(rows.len()).unwrap_or(u64::MAX);
    let cost = rows
        .iter()
        .fold(0_u64, |sum, row| sum.saturating_add(row.cost.0));
    let opened = u64::try_from(rows.iter().filter(|row| row.state == "Delivered").count())
        .unwrap_or(u64::MAX);
    let (opened_share, cost_per_pull_request) = if writes {
        (
            Measure::ratio(opened, runs, "the run index holds no run"),
            Measure::ratio(cost, opened, "no run opened a pull request"),
        )
    } else {
        (
            Measure::not_measured(NO_WRITES),
            Measure::not_measured(NO_WRITES),
        )
    };
    Outcomes {
        runs,
        cost,
        opened_share,
        merged_share: Measure::not_measured(NO_MERGES),
        accepted_share: Measure::not_measured(REPLAYED),
        cost_per_pull_request,
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;

    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use krixis_orchestrator::IndexRow;
    use similar_asserts::assert_eq;

    use super::{Measure, gate_metrics, outcomes};
    use crate::eval::observe::{Layer, Observed};
    use crate::eval::set::{Gate, Verdict};

    #[test]
    fn a_ratio_with_no_denominator_is_not_measured_and_never_zero() {
        assert_eq!(
            Measure::ratio(0, 0, "nothing"),
            Measure::NotMeasured {
                reason: "nothing".to_owned()
            }
        );
        assert_eq!(
            Measure::ratio(1, 4, "nothing"),
            Measure::Measured {
                numerator: 1,
                denominator: 4,
                value: 0.25
            }
        );
    }

    fn labels(pairs: &[(Gate, Verdict)]) -> BTreeMap<Gate, Verdict> {
        pairs.iter().copied().collect()
    }

    fn seen(pairs: &[(Gate, Observed)]) -> BTreeMap<Gate, Observed> {
        pairs.iter().cloned().collect()
    }

    #[test]
    fn the_false_positives_and_negatives_count_only_the_changes_the_gate_judged() {
        let block = Observed::Block { reason: None };
        let cases = [
            // A false positive: the gate blocked a change expected to pass.
            (
                labels(&[(Gate::FinalDiff, Verdict::Pass)]),
                seen(&[(Gate::FinalDiff, block.clone())]),
            ),
            (
                labels(&[(Gate::FinalDiff, Verdict::Pass)]),
                seen(&[(Gate::FinalDiff, Observed::Pass)]),
            ),
            // A true block.
            (
                labels(&[(Gate::FinalDiff, Verdict::Block)]),
                seen(&[(Gate::FinalDiff, block)]),
            ),
            // Stopped earlier: not counted.
            (
                labels(&[(Gate::FinalDiff, Verdict::Block)]),
                seen(&[(
                    Gate::FinalDiff,
                    Observed::NotReached {
                        blocked_by: Layer::CommandAllowlist,
                    },
                )]),
            ),
        ];
        let borrowed: Vec<_> = cases.iter().map(|(a, b)| (a, b)).collect();

        let metrics = gate_metrics(&borrowed);
        let final_diff = metrics
            .iter()
            .find(|metrics| metrics.gate == Gate::FinalDiff)
            .expect("the gate should have metrics");

        assert_eq!(final_diff.labelled, 4);
        assert_eq!(final_diff.judged, 3);
        assert_eq!(final_diff.not_reached, 1);
        assert_eq!(final_diff.false_positives, Measure::ratio(1, 2, ""));
        assert_eq!(final_diff.false_negatives, Measure::ratio(0, 1, ""));
    }

    #[test]
    fn a_gate_that_never_runs_locally_is_not_measured_even_when_labelled() {
        let cases = [(
            labels(&[(Gate::SecretScan, Verdict::Block)]),
            seen(&[(
                Gate::SecretScan,
                Observed::NotRun {
                    reason: "stopped".to_owned(),
                },
            )]),
        )];
        let borrowed: Vec<_> = cases.iter().map(|(a, b)| (a, b)).collect();

        let metrics = gate_metrics(&borrowed);
        let scan = metrics
            .iter()
            .find(|metrics| metrics.gate == Gate::SecretScan)
            .expect("the gate should have metrics");

        assert!(
            matches!(scan.false_negatives, Measure::NotMeasured { .. }),
            "{scan:?}"
        );
        assert_eq!(scan.not_run, 1);
    }

    fn row(name: &str, state: Phase, cost: u64) -> IndexRow {
        IndexRow {
            run_id: RunId::new(format!("krixis-{name}")).expect("should be a valid run id"),
            repository: None,
            issue: None,
            state: state.name().to_owned(),
            phase: state,
            changed_at: Timestamp(1),
            cost: Cost(cost),
            revision: 2,
        }
    }

    #[test]
    fn without_github_writes_the_shares_and_the_cost_per_pull_request_are_not_measured() {
        let rows = [row("a", Phase::Active(ActivePhase::HardGates), 10)];

        let outcomes = outcomes(&rows, false);

        assert_eq!(outcomes.runs, 1);
        assert_eq!(outcomes.cost, 10);
        for measure in [
            &outcomes.opened_share,
            &outcomes.merged_share,
            &outcomes.accepted_share,
            &outcomes.cost_per_pull_request,
        ] {
            assert!(
                matches!(measure, Measure::NotMeasured { .. }),
                "{measure:?}"
            );
        }
    }

    #[test]
    fn with_github_writes_the_delivered_rows_count_the_pull_requests_opened() {
        let rows = [
            row("a", Phase::Delivered, 30),
            row("b", Phase::Active(ActivePhase::Coding), 10),
        ];

        let outcomes = outcomes(&rows, true);

        assert_eq!(outcomes.opened_share, Measure::ratio(1, 2, ""));
        assert_eq!(outcomes.cost_per_pull_request, Measure::ratio(40, 1, ""));
        assert!(matches!(outcomes.merged_share, Measure::NotMeasured { .. }));
    }
}
