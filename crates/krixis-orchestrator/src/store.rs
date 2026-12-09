// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The storage of a run, behind [`RunStore`].
//!
//! The run's Durable Object implements it over its SQLite storage (ADR-0001), and [`MemoryStore`]
//! keeps the same rows in memory for the tests and the local runner (issue #23).
//!
//! The trait is synchronous on purpose. The SQLite API of a Durable Object is synchronous, and a
//! commit that never awaits lets no other event in between its writes: reading the state, checking
//! it and committing the change happen in one turn of the event loop.

use alloc::collections::{BTreeMap, BTreeSet};
use core::cell::RefCell;
use core::fmt;

use krixis_agent::Conversation;
use krixis_core::id::{CommandId, EventId};
use krixis_core::run::{Agent, Command, Run, Timer};
use krixis_core::units::Timestamp;
use krixis_sandbox_agent::protocol::JobId;
use serde::{Deserialize, Serialize};

use crate::context::RunContext;
use crate::trail::{ChainHead, TrailEntry};

/// The storage of one run.
///
/// [`commit`](Self::commit) is one transaction: every change of a [`Commit`] is stored, or none is.
pub trait RunStore {
    /// Everything that the loop reads of the run.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when the storage fails or a row does not decode.
    fn load(&self) -> Result<Snapshot, StoreError>;

    /// Whether the event `id` was already applied, or dropped.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when the storage fails.
    fn is_applied(&self, id: &EventId) -> Result<bool, StoreError>;

    /// Stores every change of `commit`, in one transaction.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when the storage fails. Nothing of `commit` is stored then.
    fn commit(&self, commit: &Commit) -> Result<(), StoreError>;
}

/// A storage that failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A row does not encode or decode as JSON.
    #[error("cannot encode or decode a stored row")]
    Codec(#[from] serde_json::Error),
    /// The storage refused the operation.
    #[error("the storage failed: {0}")]
    Backend(String),
    /// A stored row, or a change of a commit, is not valid.
    #[error("invalid stored row: {0}")]
    Invalid(String),
}

/// Everything that the loop reads of a run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// The state of the run, once it exists.
    pub run: Option<Run>,
    /// The loop's own data about the run, once it exists.
    pub context: Option<RunContext>,
    /// The conversation of each agent that has one.
    pub conversations: Vec<Conversation>,
    /// The attempts of commands that wait for a result, in the order they were sent.
    pub dispatches: Vec<Dispatch>,
    /// The rows of the schedule table.
    pub schedule: Vec<Row>,
    /// The head of the hash chain of the run's audit trail (issue #17).
    pub chain: ChainHead,
    /// The outbox of the audit trail: the records stored with their commit and not yet appended,
    /// in the order of the chain.
    pub unflushed: Vec<TrailEntry>,
}

impl Snapshot {
    /// The conversation of `agent`, if it has one.
    #[must_use]
    pub fn conversation(&self, agent: Agent) -> Option<&Conversation> {
        self.conversations
            .iter()
            .find(|conversation| conversation.agent() == agent)
    }

    /// The earliest row of the schedule table: when the alarm is due.
    #[must_use]
    pub fn next_alarm(&self) -> Option<Timestamp> {
        self.schedule.iter().map(|row| row.due).min()
    }

    /// When the row of `slot` is due, if it is set.
    #[must_use]
    pub fn due(&self, slot: Slot) -> Option<Timestamp> {
        self.schedule
            .iter()
            .find(|row| row.slot == slot)
            .map(|row| row.due)
    }
}

/// One attempt of a command: its idempotency key, the [`CommandId`], and how many times it failed
/// before. A retry keeps the command id and counts one more attempt.
///
/// It displays as `<command>-<attempt>`, such as `9-0`: the event id of its outcome is
/// `command-9-0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Attempt {
    /// The command.
    pub command: CommandId,
    /// The attempt, counted from 0: the failures of the command before it.
    pub number: u32,
}

impl fmt::Display for Attempt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}-{}", self.command.0, self.number)
    }
}

/// An attempt of a command that waits for a result: the outbox of the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    /// The attempt.
    pub attempt: Attempt,
    /// The command, as the state machine sent it.
    pub command: Command,
    /// Set before the attempt runs. An attempt that started and has no stored result is never run
    /// again blindly: see [the crate documentation](crate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<Started>,
}

/// The marker of an attempt that started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    /// When it started.
    pub at: Timestamp,
    /// The job of a sandbox command, looked up by its id on resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobId>,
    /// The `seq` of the decision record that a `CallDecider` attempt writes. Each attempt reserves
    /// its own, so that an attempt lost in a crash never shares a key of R2 with the next one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// A row of the schedule table. A run has at most one row per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// A timer of the state machine, from `SetTimer` and `ClearTimer`.
    Timer(Timer),
    /// The loop's own row: a command waits to run, or a sandbox job waits to be polled.
    Wake,
}

impl Slot {
    /// Every slot.
    pub const ALL: [Self; 5] = [
        Self::Timer(Timer::Duration),
        Self::Timer(Timer::ClarificationDeadline),
        Self::Timer(Timer::Retry),
        Self::Timer(Timer::KillSwitch),
        Self::Wake,
    ];

    /// The name of the slot in the schedule table.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Timer(Timer::Duration) => "duration",
            Self::Timer(Timer::ClarificationDeadline) => "clarification_deadline",
            Self::Timer(Timer::Retry) => "retry",
            Self::Timer(Timer::KillSwitch) => "kill_switch",
            Self::Wake => "wake",
        }
    }

    /// The slot named `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.name() == name)
    }
}

/// A row of the schedule table: a slot and when it is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Row {
    /// The slot.
    pub slot: Slot,
    /// When it is due.
    pub due: Timestamp,
}

/// A change to the schedule table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScheduleChange {
    /// Adds the row, or replaces the row of the same slot.
    Set(Row),
    /// Removes the row of the slot, if any.
    Clear(Slot),
}

/// The changes of one transaction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Commit {
    /// The event that the commit applies or drops. Its id is never applied again.
    pub applied: Option<EventId>,
    /// The new state of the run.
    pub run: Option<Run>,
    /// The new context of the run.
    pub context: Option<RunContext>,
    /// The conversations that changed. Each replaces the stored conversation of its agent.
    pub conversations: Vec<Conversation>,
    /// The attempt whose outcome the commit applies: its dispatch is removed.
    pub finished: Option<Attempt>,
    /// The new attempts that wait for a result.
    pub dispatched: Vec<Dispatch>,
    /// The started marker of an attempt that is about to run.
    pub started: Option<(Attempt, Started)>,
    /// The changes to the schedule table, in order.
    pub schedule: Vec<ScheduleChange>,
    /// The new head of the hash chain, when the commit adds records to the audit trail.
    pub chain: Option<ChainHead>,
    /// The records that the commit adds to the outbox of the audit trail, in the order of the
    /// chain.
    pub appended: Vec<TrailEntry>,
    /// The keys of the records of the outbox that the audit trail holds now: they leave the outbox.
    pub flushed: Vec<String>,
}

/// The name of `agent` in the conversations table.
#[must_use]
pub const fn agent_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Architect => "architect",
        Agent::Coder => "coder",
        Agent::Critic => "critic",
    }
}

/// A [`RunStore`] in memory, for the tests and the local runner (issue #23).
///
/// It keeps every row as JSON, like the SQLite storage of the Durable Object, so that a test also
/// checks that each row survives its encoding. A commit applies to a copy first: when a change is
/// invalid, nothing of the commit is stored.
#[derive(Debug, Default)]
pub struct MemoryStore {
    rows: RefCell<Rows>,
}

/// The rows of a [`MemoryStore`], as JSON.
#[derive(Debug, Clone, Default)]
struct Rows {
    run: Option<String>,
    context: Option<String>,
    conversations: BTreeMap<&'static str, String>,
    dispatches: BTreeMap<Attempt, String>,
    schedule: BTreeMap<&'static str, Timestamp>,
    applied: BTreeSet<EventId>,
    chain: Option<String>,
    /// The outbox of the audit trail, in the order of the chain.
    trail: Vec<String>,
}

impl MemoryStore {
    /// An empty storage: no run yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl RunStore for MemoryStore {
    fn load(&self) -> Result<Snapshot, StoreError> {
        let rows = self.rows.borrow();
        let run = rows.run.as_deref().map(serde_json::from_str).transpose()?;
        let context = rows
            .context
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let conversations = rows
            .conversations
            .values()
            .map(|json| serde_json::from_str(json))
            .collect::<Result<_, _>>()?;
        let dispatches = rows
            .dispatches
            .values()
            .map(|json| serde_json::from_str(json))
            .collect::<Result<_, _>>()?;
        let schedule = rows
            .schedule
            .iter()
            .map(|(name, due)| {
                Slot::from_name(name)
                    .map(|slot| Row { slot, due: *due })
                    .ok_or_else(|| StoreError::Invalid(format!("unknown schedule slot {name:?}")))
            })
            .collect::<Result<_, _>>()?;
        let chain = rows
            .chain
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        let unflushed = rows
            .trail
            .iter()
            .map(|json| serde_json::from_str(json))
            .collect::<Result<_, _>>()?;
        Ok(Snapshot {
            run,
            context,
            conversations,
            dispatches,
            schedule,
            chain,
            unflushed,
        })
    }

    fn is_applied(&self, id: &EventId) -> Result<bool, StoreError> {
        Ok(self.rows.borrow().applied.contains(id))
    }

    fn commit(&self, commit: &Commit) -> Result<(), StoreError> {
        let mut rows = self.rows.borrow().clone();
        if let Some(id) = &commit.applied {
            rows.applied.insert(id.clone());
        }
        if let Some(run) = &commit.run {
            rows.run = Some(serde_json::to_string(run)?);
        }
        if let Some(context) = &commit.context {
            rows.context = Some(serde_json::to_string(context)?);
        }
        for conversation in &commit.conversations {
            rows.conversations.insert(
                agent_name(conversation.agent()),
                serde_json::to_string(conversation)?,
            );
        }
        if let Some(attempt) = &commit.finished {
            rows.dispatches.remove(attempt);
        }
        for dispatch in &commit.dispatched {
            rows.dispatches
                .insert(dispatch.attempt, serde_json::to_string(dispatch)?);
        }
        if let Some((attempt, started)) = &commit.started {
            let json = rows.dispatches.get(attempt).ok_or_else(|| {
                StoreError::Invalid(format!("no dispatch of attempt {attempt} to start"))
            })?;
            let mut dispatch: Dispatch = serde_json::from_str(json)?;
            dispatch.started = Some(started.clone());
            rows.dispatches
                .insert(*attempt, serde_json::to_string(&dispatch)?);
        }
        for change in &commit.schedule {
            match change {
                ScheduleChange::Set(row) => {
                    rows.schedule.insert(row.slot.name(), row.due);
                }
                ScheduleChange::Clear(slot) => {
                    rows.schedule.remove(slot.name());
                }
            }
        }
        if let Some(chain) = &commit.chain {
            rows.chain = Some(serde_json::to_string(chain)?);
        }
        for entry in &commit.appended {
            rows.trail.push(serde_json::to_string(entry)?);
        }
        if !commit.flushed.is_empty() {
            let mut kept = Vec::new();
            for json in rows.trail {
                let entry: TrailEntry = serde_json::from_str(&json)?;
                if !commit.flushed.contains(&entry.key) {
                    kept.push(json);
                }
            }
            rows.trail = kept;
        }
        *self.rows.borrow_mut() = rows;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::id::{CommandId, EventId};
    use krixis_core::run::{Agent, Command, Timer};
    use krixis_core::units::Timestamp;
    use similar_asserts::assert_eq;

    use super::{
        Attempt, Commit, Dispatch, MemoryStore, Row, RunStore as _, ScheduleChange, Slot, Started,
    };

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

    #[test]
    fn every_slot_has_a_name_that_reads_back() {
        for slot in Slot::ALL {
            assert_eq!(Slot::from_name(slot.name()), Some(slot));
        }
        assert_eq!(Slot::from_name("nap"), None);
    }

    #[test]
    fn a_commit_applies_every_change() {
        let store = MemoryStore::new();
        let wake = Row {
            slot: Slot::Wake,
            due: Timestamp(5),
        };
        let retry = Row {
            slot: Slot::Timer(Timer::Retry),
            due: Timestamp(3),
        };

        store
            .commit(&Commit {
                applied: Some(EventId::new("e1")),
                dispatched: vec![dispatch(1)],
                schedule: vec![ScheduleChange::Set(wake), ScheduleChange::Set(retry)],
                ..Commit::default()
            })
            .expect("the commit should apply");
        let snapshot = store.load().expect("the storage should load");

        assert!(
            store
                .is_applied(&EventId::new("e1"))
                .expect("the storage should answer"),
            "the event should be applied"
        );
        assert_eq!(snapshot.dispatches, vec![dispatch(1)]);
        assert_eq!(snapshot.next_alarm(), Some(Timestamp(3)));
        assert_eq!(snapshot.due(Slot::Wake), Some(Timestamp(5)));
    }

    #[test]
    fn an_invalid_commit_stores_nothing() {
        let store = MemoryStore::new();
        let started = Started {
            at: Timestamp(1),
            job: None,
            seq: None,
        };

        let result = store.commit(&Commit {
            applied: Some(EventId::new("e1")),
            started: Some((dispatch(9).attempt, started)),
            ..Commit::default()
        });

        assert!(result.is_err(), "a marker of no dispatch should fail");
        assert!(
            !store
                .is_applied(&EventId::new("e1"))
                .expect("the storage should answer"),
            "nothing of the failed commit should be stored"
        );
    }
}
