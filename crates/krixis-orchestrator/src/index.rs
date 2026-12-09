// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run index (issue #74): one row per run, written on each state change (`UpdateRunIndex`).
//!
//! The row is defined once, here, for both hosts: the run's Durable Object writes it to D1, and
//! the local runner (issue #23) to one JSON file per run. The loop builds the row of each state
//! change and hands it to the host in its [`Report`](crate::Report): the loop itself does no I/O
//! on the index.
//!
//! - **One row per run.** A write replaces the row of its run: an upsert keyed by `run_id`.
//! - **The latest change wins.** Each row carries the revision of the run, the number of its
//!   state changes so far ([`Run::revision`]). A write replaces a row only when its revision is
//!   higher ([`IndexRow::supersedes`]). The same row written twice changes nothing, and a row that
//!   lands after a newer one is ignored: in the Worker, the alarm and an event of the queue
//!   consumer can interleave, and both write.
//! - **A derived view.** When the index disagrees with the storage of the run, the storage wins
//!   (ADR-0001). A failed write does not fail the run: the host logs it, and the next state change
//!   writes the whole row again.
//!
//! [`MemoryIndex`] keeps the rows in memory, for the tests.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use krixis_core::id::RunId;
use krixis_core::run::Phase;
use krixis_core::units::{Cost, Timestamp};
use serde::{Deserialize, Serialize};

/// The row of one run in the run index.
///
/// [`Run::revision`]: krixis_core::run::Run::revision
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexRow {
    /// The run: the key of the row.
    pub run_id: RunId,
    /// The managed repository of the run, as `owner/name` in lowercase, or `None` when its intent
    /// names none, as in a local run. The metrics of the evaluation harness are computed per
    /// managed repository (issue #34).
    pub repository: Option<String>,
    /// The number of the issue of the run, or `None` when its intent names none.
    pub issue: Option<u64>,
    /// The name of [`phase`](Self::phase) in the specification, such as `HardGates`.
    pub state: String,
    /// The state, with the reason of an escalation or a close.
    pub phase: Phase,
    /// When the run entered its state: the time of the event that changed it, from the clock of
    /// the loop. The stuck-run detector reads it (issue #16).
    pub changed_at: Timestamp,
    /// The cost that the run had spent when it entered its state, in the unit of its budget.
    pub cost: Cost,
    /// The revision of the run when it entered its state: the number of its state changes so far.
    pub revision: u64,
}

impl IndexRow {
    /// Whether this row replaces `stored`, the row of the same run in the index: only when it is
    /// of a later change.
    #[must_use]
    pub const fn supersedes(&self, stored: &Self) -> bool {
        self.revision > stored.revision
    }

    /// Whether the stuck-run detector reads the run at `before`: its state is not terminal, and
    /// changed at or before `before`.
    #[must_use]
    pub fn is_quiet_since(&self, before: Timestamp) -> bool {
        !self.phase.is_terminal() && self.changed_at <= before
    }
}

/// The run index, as the host reads and writes it: D1 in the Worker, files in the local runner.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the D1 binding are not Send, and both hosts \
              await on one thread"
)]
pub trait RunIndex {
    /// Writes `row` in place of the row of its run, unless the index holds a row of the same run
    /// whose revision is equal or higher ([`IndexRow::supersedes`]): then it writes nothing.
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the index cannot be written.
    async fn record(&self, row: &IndexRow) -> Result<(), IndexError>;

    /// The runs whose state is not terminal and changed at or before `before`, the oldest change
    /// first: the runs that the stuck-run detector reports (issue #16).
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the index cannot be read.
    async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError>;
}

/// A run index that failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the run index failed: {0}")]
pub struct IndexError(pub String);

/// A [`RunIndex`] in memory, for the tests: the same rule as the D1 index.
#[derive(Debug, Default)]
pub struct MemoryIndex {
    rows: RefCell<BTreeMap<RunId, IndexRow>>,
}

impl MemoryIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The row of `run_id`, if it has one.
    #[must_use]
    pub fn row(&self, run_id: &RunId) -> Option<IndexRow> {
        self.rows.borrow().get(run_id).cloned()
    }
}

impl RunIndex for MemoryIndex {
    async fn record(&self, row: &IndexRow) -> Result<(), IndexError> {
        let mut rows = self.rows.borrow_mut();
        let replace = rows
            .get(&row.run_id)
            .is_none_or(|stored| row.supersedes(stored));
        if replace {
            rows.insert(row.run_id.clone(), row.clone());
        }
        Ok(())
    }

    async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError> {
        let rows = self.rows.borrow();
        let mut quiet: Vec<&IndexRow> = rows
            .values()
            .filter(|row| row.is_quiet_since(before))
            .collect();
        quiet.sort_by_key(|row| row.changed_at);
        Ok(quiet.into_iter().map(|row| row.run_id.clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::vec::Vec;

    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, CloseReason, EscalationReason, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use similar_asserts::assert_eq;

    use super::{IndexRow, MemoryIndex, RunIndex};

    fn run_id(name: &str) -> RunId {
        RunId::new(format!("krixis-{name}")).expect("should be a valid run id")
    }

    fn row(name: &str, phase: Phase, changed_at: u64, revision: u64) -> IndexRow {
        IndexRow {
            run_id: run_id(name),
            repository: Some("mechanema/krixis".to_owned()),
            issue: Some(74),
            state: phase.name().to_owned(),
            phase,
            changed_at: Timestamp(changed_at),
            cost: Cost(revision * 10),
            revision,
        }
    }

    fn record(index: &MemoryIndex, row: &IndexRow) {
        pollster::block_on(index.record(row)).expect("the memory index should not fail");
    }

    #[test]
    fn a_later_change_replaces_the_row_of_its_run() {
        let index = MemoryIndex::new();
        let triage = row("a", Phase::Active(ActivePhase::Triage), 1, 1);
        let planning = row("a", Phase::Active(ActivePhase::Planning), 2, 2);

        record(&index, &triage);
        record(&index, &planning);

        assert_eq!(index.row(&run_id("a")), Some(planning));
    }

    #[test]
    fn a_row_that_lands_after_a_newer_one_changes_nothing() {
        let index = MemoryIndex::new();
        let plan_gate = row("a", Phase::Active(ActivePhase::PlanGate), 5, 3);
        let closed = row("a", Phase::Closed(CloseReason::LabelRemoved), 6, 4);

        record(&index, &closed);
        record(&index, &plan_gate);

        assert_eq!(index.row(&run_id("a")), Some(closed));
    }

    #[test]
    fn the_same_row_written_twice_is_written_once() {
        let index = MemoryIndex::new();
        let first = row("a", Phase::Active(ActivePhase::Coding), 5, 3);
        // A replay of the same change, from another write of the host.
        let replay = IndexRow {
            cost: Cost(999),
            ..first.clone()
        };

        record(&index, &first);
        record(&index, &replay);

        assert_eq!(index.row(&run_id("a")), Some(first));
    }

    #[test]
    fn the_quiet_runs_are_not_terminal_and_changed_at_or_before_the_bound_oldest_first() {
        let index = MemoryIndex::new();
        for quiet in [
            row("late", Phase::Active(ActivePhase::Coding), 100, 1),
            row("waiting", Phase::AwaitingHuman, 50, 2),
            row("fresh", Phase::Active(ActivePhase::Coding), 101, 1),
            row("delivered", Phase::Delivered, 10, 9),
            row("stuck", Phase::Escalated(EscalationReason::Stuck), 10, 9),
            row("closed", Phase::Closed(CloseReason::Unanswered), 10, 9),
        ] {
            record(&index, &quiet);
        }

        let quiet = pollster::block_on(index.quiet_since(Timestamp(100)))
            .expect("the memory index should not fail");

        assert_eq!(quiet, Vec::from([run_id("waiting"), run_id("late")]));
    }
}
