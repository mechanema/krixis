// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The storage of the run in a file, instead of the SQLite storage of the Durable Object.

use alloc::collections::BTreeSet;
use core::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use krixis_agent::Conversation;
use krixis_core::id::EventId;
use krixis_core::run::Run;
use krixis_orchestrator::{
    ChainHead, Commit, Dispatch, Row, RunContext, RunStore, ScheduleChange, Snapshot, StoreError,
    TrailEntry, agent_name,
};
use serde::{Deserialize, Serialize};

/// Every row of one run: the run state, the context of the loop, the conversations, the
/// attempts that wait for a result, the schedule table, the ids of the events applied, and the
/// head and the outbox of the audit trail.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    run: Option<Run>,
    context: Option<RunContext>,
    /// One per agent, in the order of their names.
    conversations: Vec<Conversation>,
    /// In the order of their attempts.
    dispatches: Vec<Dispatch>,
    /// One per slot, in the order of their names.
    schedule: Vec<Row>,
    applied: BTreeSet<EventId>,
    /// The head of the hash chain of the audit trail.
    #[serde(default)]
    chain: ChainHead,
    /// The records of the audit trail not yet appended, in the order of the chain.
    #[serde(default)]
    trail: Vec<TrailEntry>,
}

impl Rows {
    /// Applies every change of `commit`, as `MemoryStore` of `krixis-orchestrator` does.
    fn apply(&mut self, commit: &Commit) -> Result<(), StoreError> {
        if let Some(id) = &commit.applied {
            self.applied.insert(id.clone());
        }
        if let Some(run) = &commit.run {
            self.run = Some(run.clone());
        }
        if let Some(context) = &commit.context {
            self.context = Some(context.clone());
        }
        for conversation in &commit.conversations {
            self.conversations
                .retain(|stored| stored.agent() != conversation.agent());
            self.conversations.push(conversation.clone());
        }
        self.conversations
            .sort_by_key(|conversation| agent_name(conversation.agent()));
        if let Some(attempt) = &commit.finished {
            self.dispatches
                .retain(|dispatch| dispatch.attempt != *attempt);
        }
        for dispatch in &commit.dispatched {
            self.dispatches
                .retain(|stored| stored.attempt != dispatch.attempt);
            self.dispatches.push(dispatch.clone());
        }
        self.dispatches.sort_by_key(|dispatch| dispatch.attempt);
        if let Some((attempt, started)) = &commit.started {
            let dispatch = self
                .dispatches
                .iter_mut()
                .find(|dispatch| dispatch.attempt == *attempt)
                .ok_or_else(|| {
                    StoreError::Invalid(format!("no dispatch of attempt {attempt} to start"))
                })?;
            dispatch.started = Some(started.clone());
        }
        for change in &commit.schedule {
            match change {
                ScheduleChange::Set(row) => {
                    self.schedule.retain(|stored| stored.slot != row.slot);
                    self.schedule.push(*row);
                }
                ScheduleChange::Clear(slot) => self.schedule.retain(|stored| stored.slot != *slot),
            }
        }
        self.schedule.sort_by_key(|row| row.slot.name());
        if let Some(chain) = &commit.chain {
            self.chain = chain.clone();
        }
        self.trail.extend(commit.appended.iter().cloned());
        self.trail
            .retain(|entry| !commit.flushed.contains(&entry.key));
        Ok(())
    }
}

/// A [`RunStore`] in one JSON file, the storage of a local run.
///
/// [`commit`](RunStore::commit) is one transaction, as in the Durable Object: the changes apply to
/// a copy of the rows, the copy is written to a temporary file next to the storage, and the file
/// replaces the storage by a rename. A commit that fails leaves the file and the rows as they
/// were. A new [`FileStore::open`] of the file reads every row back, as a new instance of the
/// Durable Object does.
#[derive(Debug)]
pub struct FileStore {
    path: PathBuf,
    rows: RefCell<Rows>,
}

impl FileStore {
    /// Creates the storage of a new run, with no row, at `path`.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when `path` exists, or cannot be written.
    pub fn create(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let rows = Rows::default();
        let json = encode(&rows)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| backend(&path, &error))?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| backend(&path, &error))?;
        file.write_all(&json)
            .and_then(|()| file.sync_all())
            .map_err(|error| backend(&path, &error))?;
        Ok(Self {
            path,
            rows: RefCell::new(rows),
        })
    }

    /// Opens the storage that `path` holds.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when `path` cannot be read, or holds no valid rows.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let json = fs::read(&path).map_err(|error| backend(&path, &error))?;
        let rows = serde_json::from_slice(&json)?;
        Ok(Self {
            path,
            rows: RefCell::new(rows),
        })
    }

    /// The file of the storage.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `rows` to a temporary file next to the storage, then renames it over the storage.
    fn write(&self, rows: &Rows) -> Result<(), StoreError> {
        let json = encode(rows)?;
        let parent = self
            .path
            .parent()
            .ok_or_else(|| StoreError::Backend(format!("{:?} has no directory", self.path)))?;
        let mut temp = tempfile::Builder::new()
            .prefix(".krixis-")
            .tempfile_in(parent)
            .map_err(|error| backend(&self.path, &error))?;
        temp.write_all(&json)
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|error| backend(&self.path, &error))?;
        temp.persist(&self.path)
            .map_err(|error| backend(&self.path, &error.error))?;
        Ok(())
    }
}

impl RunStore for FileStore {
    fn load(&self) -> Result<Snapshot, StoreError> {
        let rows = self.rows.borrow();
        Ok(Snapshot {
            run: rows.run.clone(),
            context: rows.context.clone(),
            conversations: rows.conversations.clone(),
            dispatches: rows.dispatches.clone(),
            schedule: rows.schedule.clone(),
            chain: rows.chain.clone(),
            unflushed: rows.trail.clone(),
        })
    }

    fn is_applied(&self, id: &EventId) -> Result<bool, StoreError> {
        Ok(self.rows.borrow().applied.contains(id))
    }

    fn commit(&self, commit: &Commit) -> Result<(), StoreError> {
        let mut rows = self.rows.borrow().clone();
        rows.apply(commit)?;
        self.write(&rows)?;
        *self.rows.borrow_mut() = rows;
        Ok(())
    }
}

/// The rows as pretty JSON: the file is for people to read too.
fn encode(rows: &Rows) -> Result<Vec<u8>, StoreError> {
    let mut json = serde_json::to_vec_pretty(rows)?;
    json.push(b'\n');
    Ok(json)
}

/// An I/O error of the storage file.
fn backend(path: &Path, error: &io::Error) -> StoreError {
    StoreError::Backend(format!("{path:?}: {error}"))
}

#[cfg(test)]
mod tests {
    use krixis_core::id::{CommandId, EventId};
    use krixis_core::run::{Agent, Command, Timer};
    use krixis_core::units::Timestamp;
    use krixis_orchestrator::{
        Attempt, Commit, Dispatch, MemoryStore, Row, RunStore as _, ScheduleChange, Slot, Started,
    };
    use similar_asserts::assert_eq;

    use super::FileStore;

    fn dispatch(command: u64) -> Dispatch {
        Dispatch {
            attempt: Attempt {
                command: CommandId(command),
                number: 0,
            },
            command: Command::CallModel {
                id: CommandId(command),
                agent: Agent::Coder,
            },
            started: None,
        }
    }

    /// A few commits that touch every kind of row.
    fn commits() -> Vec<Commit> {
        let started = Started {
            at: Timestamp(4),
            job: None,
            seq: Some(1),
        };
        vec![
            Commit {
                applied: Some(EventId::new("e1")),
                dispatched: vec![dispatch(2), dispatch(1)],
                schedule: vec![
                    ScheduleChange::Set(Row {
                        slot: Slot::Wake,
                        due: Timestamp(5),
                    }),
                    ScheduleChange::Set(Row {
                        slot: Slot::Timer(Timer::Retry),
                        due: Timestamp(3),
                    }),
                ],
                ..Commit::default()
            },
            Commit {
                started: Some((dispatch(1).attempt, started)),
                ..Commit::default()
            },
            Commit {
                applied: Some(EventId::new("e2")),
                finished: Some(dispatch(2).attempt),
                schedule: vec![ScheduleChange::Clear(Slot::Timer(Timer::Retry))],
                ..Commit::default()
            },
        ]
    }

    #[test]
    fn it_stores_what_the_memory_store_stores() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let file = FileStore::create(directory.path().join("state/run.json"))
            .expect("should create the storage");
        let memory = MemoryStore::new();

        for commit in commits() {
            file.commit(&commit).expect("the file should commit");
            memory.commit(&commit).expect("the memory should commit");
        }

        assert_eq!(
            file.load().expect("should load"),
            memory.load().expect("should load")
        );
        for id in ["e1", "e2", "e3"] {
            assert_eq!(
                file.is_applied(&EventId::new(id)).expect("should answer"),
                memory.is_applied(&EventId::new(id)).expect("should answer"),
                "both stores should agree on event {id}"
            );
        }
    }

    #[test]
    fn a_new_instance_reads_every_row_from_the_file() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let path = directory.path().join("run.json");
        let file = FileStore::create(&path).expect("should create the storage");
        for commit in commits() {
            file.commit(&commit).expect("should commit");
        }

        let reopened = FileStore::open(&path).expect("should open the storage");

        assert_eq!(
            reopened.load().expect("should load"),
            file.load().expect("should load")
        );
        assert!(
            reopened
                .is_applied(&EventId::new("e2"))
                .expect("should answer"),
            "the applied events should be read back"
        );
    }

    #[test]
    fn an_invalid_commit_stores_nothing() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let path = directory.path().join("run.json");
        let file = FileStore::create(&path).expect("should create the storage");
        let before = std::fs::read(&path).expect("should read the file");

        let result = file.commit(&Commit {
            applied: Some(EventId::new("e1")),
            started: Some((
                dispatch(9).attempt,
                Started {
                    at: Timestamp(1),
                    job: None,
                    seq: None,
                },
            )),
            ..Commit::default()
        });

        assert!(result.is_err(), "a marker of no dispatch should fail");
        assert!(
            !file.is_applied(&EventId::new("e1")).expect("should answer"),
            "nothing of the failed commit should be stored"
        );
        assert_eq!(
            std::fs::read(&path).expect("should read the file"),
            before,
            "the file should be unchanged"
        );
    }

    #[test]
    fn the_storage_of_a_run_is_created_once() {
        let directory = tempfile::tempdir().expect("should create a directory");
        let path = directory.path().join("run.json");
        FileStore::create(&path).expect("should create the storage");

        let again = FileStore::create(&path);

        assert!(again.is_err(), "a second create should fail");
    }
}
