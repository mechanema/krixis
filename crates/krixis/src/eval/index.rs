// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! How the harness reads the run index: the rows of the runs it replays.
//!
//! The metrics of the roadmap that come from the run index (the state of each run, its cost, the
//! pull requests opened) read it through [`IndexReader`]. A local replay reads the files of
//! [`FileIndex`]. A reader of the D1 run index can implement the same trait later: where it runs,
//! and how it reaches D1, are not decided (issue #34).

use krixis_core::id::RunId;
use krixis_orchestrator::{IndexError, IndexRow};

use crate::local::FileIndex;

/// Reads the rows of the run index.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the replay awaits on one thread, and a reader of D1 may \
              not be Send either"
)]
pub trait IndexReader {
    /// The rows of `runs` that the index holds, in the order of `runs`. A run with no row is left
    /// out: a run whose every write failed has none (specification, "Run Index").
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the index cannot be read.
    async fn rows_of(&self, runs: &[RunId]) -> Result<Vec<IndexRow>, IndexError>;
}

impl IndexReader for FileIndex {
    async fn rows_of(&self, runs: &[RunId]) -> Result<Vec<IndexRow>, IndexError> {
        let mut rows = Vec::with_capacity(runs.len());
        for run in runs {
            if let Some(row) = self
                .read(run)
                .map_err(|error| IndexError(error.to_string()))?
            {
                rows.push(row);
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use krixis_orchestrator::IndexRow;
    use similar_asserts::assert_eq;

    use super::IndexReader as _;
    use crate::local::FileIndex;

    fn run(name: &str) -> RunId {
        RunId::new(format!("krixis-{name}")).expect("should be a valid run id")
    }

    #[test]
    fn the_rows_of_the_runs_are_read_in_order_and_a_run_with_no_row_is_left_out() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path());
        let row = |name: &str, cost: u64| IndexRow {
            run_id: run(name),
            repository: None,
            issue: None,
            state: "HardGates".to_owned(),
            phase: Phase::Active(ActivePhase::HardGates),
            changed_at: Timestamp(1),
            cost: Cost(cost),
            revision: 5,
        };
        index.write(&row("a", 10)).expect("should write");
        index.write(&row("b", 20)).expect("should write");

        let rows = pollster::block_on(index.rows_of(&[run("b"), run("missing"), run("a")]))
            .expect("should read");

        assert_eq!(rows, vec![row("b", 20), row("a", 10)]);
    }
}
