// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run index in files, instead of D1: the same row ([`IndexRow`]) and the same rule as the
//! D1 run index of the Worker.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use krixis_core::id::RunId;
use krixis_core::units::Timestamp;
use krixis_orchestrator::{IndexError, IndexRow, RunIndex};

use crate::local::error::LocalError;

/// The run index: one row per run, `<dir>/<run_id>.json`, replaced by the row of each later state
/// change. A row whose revision is not higher than the stored one changes nothing
/// ([`IndexRow::supersedes`]). It is a derived view, as D1 is: the run storage wins when they
/// disagree.
#[derive(Debug, Clone)]
pub struct FileIndex {
    dir: PathBuf,
}

impl FileIndex {
    /// The index in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The file of the row of `run`.
    #[must_use]
    pub fn path(&self, run: &RunId) -> PathBuf {
        self.dir.join(format!("{run}.json"))
    }

    /// Writes `row` in place of the row of its run, unless the stored row is of the same or a later
    /// change. Each write replaces the file whole, by a rename.
    ///
    /// # Errors
    ///
    /// Returns a [`LocalError`] when the stored row cannot be read, or the new one written.
    pub fn write(&self, row: &IndexRow) -> Result<(), LocalError> {
        if let Some(stored) = self.read(&row.run_id)?
            && !row.supersedes(&stored)
        {
            return Ok(());
        }
        let path = self.path(&row.run_id);
        let failed = |source: io::Error| LocalError::Write {
            path: path.clone(),
            source,
        };
        let mut json = serde_json::to_vec_pretty(row).map_err(|error| failed(error.into()))?;
        json.push(b'\n');
        fs::create_dir_all(&self.dir).map_err(failed)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".krixis-")
            .tempfile_in(&self.dir)
            .map_err(failed)?;
        temp.write_all(&json).map_err(failed)?;
        temp.persist(&path).map_err(|error| failed(error.error))?;
        Ok(())
    }

    /// The row of `run`, if it has one.
    ///
    /// # Errors
    ///
    /// Returns a [`LocalError`] when the row cannot be read or does not parse.
    pub fn read(&self, run: &RunId) -> Result<Option<IndexRow>, LocalError> {
        Self::read_file(self.path(run))
    }

    /// Every row of the index. A directory that does not exist holds no row.
    ///
    /// # Errors
    ///
    /// Returns a [`LocalError`] when the directory or a row cannot be read, or a row does not
    /// parse.
    pub fn rows(&self) -> Result<Vec<IndexRow>, LocalError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(LocalError::Read {
                    path: self.dir.clone(),
                    source,
                });
            }
        };
        let mut rows = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|source| LocalError::Read {
                    path: self.dir.clone(),
                    source,
                })?
                .path();
            let is_row = path
                .extension()
                .is_some_and(|extension| extension == "json")
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'));
            if is_row && let Some(row) = Self::read_file(path)? {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// The directory of the index.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read_file(path: PathBuf) -> Result<Option<IndexRow>, LocalError> {
        match fs::read(&path) {
            Ok(json) => serde_json::from_slice(&json)
                .map(Some)
                .map_err(|source| LocalError::Parse { path, source }),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(LocalError::Read { path, source }),
        }
    }
}

impl RunIndex for FileIndex {
    async fn record(&self, row: &IndexRow) -> Result<(), IndexError> {
        self.write(row)
            .map_err(|error| IndexError(error.to_string()))
    }

    async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError> {
        let mut quiet: Vec<IndexRow> = self
            .rows()
            .map_err(|error| IndexError(error.to_string()))?
            .into_iter()
            .filter(|row| row.is_quiet_since(before))
            .collect();
        quiet.sort_by_key(|row| row.changed_at);
        Ok(quiet.into_iter().map(|row| row.run_id).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, EscalationReason, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use krixis_orchestrator::{IndexRow, RunIndex as _};
    use similar_asserts::assert_eq;

    use super::FileIndex;

    fn row(name: &str, phase: Phase, changed_at: u64, revision: u64) -> IndexRow {
        IndexRow {
            run_id: RunId::new(format!("krixis-{name}")).expect("should be a valid run id"),
            repository: None,
            issue: None,
            state: phase.name().to_owned(),
            phase,
            changed_at: Timestamp(changed_at),
            cost: Cost(revision),
            revision,
        }
    }

    #[test]
    fn each_later_state_change_replaces_the_row_of_the_run() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path().join("index"));
        let triage = row("a", Phase::Active(ActivePhase::Triage), 1, 1);
        let escalated = row("a", Phase::Escalated(EscalationReason::SterileLoop), 2, 2);

        index.write(&triage).expect("should write");
        index.write(&escalated).expect("should write");
        let stored = index
            .read(&triage.run_id)
            .expect("should read")
            .expect("the run should have a row");

        assert_eq!(stored, escalated);
        assert_eq!(stored.state, "Escalated");
    }

    #[test]
    fn a_row_of_an_earlier_or_the_same_change_changes_nothing() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path());
        let coding = row("a", Phase::Active(ActivePhase::Coding), 5, 4);

        index.write(&coding).expect("should write");
        index
            .write(&row("a", Phase::Active(ActivePhase::Planning), 3, 2))
            .expect("should write");
        index
            .write(&IndexRow {
                cost: Cost(999),
                ..coding.clone()
            })
            .expect("should write");

        assert_eq!(
            index.read(&coding.run_id).expect("should read"),
            Some(coding)
        );
    }

    #[test]
    fn a_run_with_no_row_reads_as_none() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path());
        let run = RunId::new("krixis-a").expect("should be a valid run id");

        assert_eq!(index.read(&run).expect("should read"), None);
    }

    #[test]
    fn the_quiet_runs_are_read_from_the_rows_and_nothing_else() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path());
        for row in [
            row("late", Phase::Active(ActivePhase::Coding), 90, 3),
            row("older", Phase::AwaitingHuman, 10, 2),
            row("fresh", Phase::Active(ActivePhase::Coding), 200, 3),
            row("delivered", Phase::Delivered, 10, 9),
        ] {
            index.write(&row).expect("should write");
        }
        fs::write(directory.path().join(".krixis-temp"), b"partial").expect("should write");

        let quiet = pollster::block_on(index.quiet_since(Timestamp(100))).expect("should read");

        assert_eq!(
            quiet,
            vec![
                RunId::new("krixis-older").expect("should be a valid run id"),
                RunId::new("krixis-late").expect("should be a valid run id"),
            ]
        );
    }

    #[test]
    fn an_index_with_no_directory_holds_no_quiet_run() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let index = FileIndex::new(directory.path().join("missing"));

        let quiet = pollster::block_on(index.quiet_since(Timestamp(100))).expect("should read");

        assert!(quiet.is_empty());
    }
}
