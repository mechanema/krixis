// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The storage of the run in the SQLite database of its Durable Object (ADR-0001).
//!
//! | Table            | Rows                                                                    |
//! | ---------------- | ----------------------------------------------------------------------- |
//! | `run`            | One row: the state of the run and the loop's context, as JSON.          |
//! | `applied_events` | The id of each event applied or dropped.                                |
//! | `conversations`  | The conversation of each agent, as JSON.                                |
//! | `commands`       | Each attempt of a command that waits for a result, with its marker.     |
//! | `schedule`       | The rows of the schedule table: a slot and its due time, in ms.         |
//! | `chain`          | One row: the head of the hash chain of the audit trail, as JSON (#17).  |
//! | `trail_outbox`   | The records of the audit trail not yet appended to R2, in chain order.  |
//!
//! The head of the chain stays here for as long as the object's storage: the object never
//! deletes it, so the verifier of the trail can check the records in R2 against it.
//!
//! A commit runs in `ctx.storage.transactionSync()`: the documentation of the SQLite storage API
//! says that `sql.exec()` cannot run `BEGIN TRANSACTION`, and that a callback of `transactionSync`
//! that throws rolls the transaction back. workers-rs v0.9.0 binds `transaction()` but not
//! `transactionSync()`, so the store calls it through `js_sys::Reflect`. Every statement of the
//! callback is synchronous, and the rows are encoded before it starts.
//!
//! Reference, checked on 2026-12-03:
//! <https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/>.

use krixis_core::id::EventId;
use krixis_core::units::Timestamp;
use krixis_orchestrator::{
    Attempt, Commit, Dispatch, Row, RunStore, ScheduleChange, Slot, Snapshot, StoreError,
    TrailEntry, agent_name,
};
use serde::de::DeserializeOwned;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};
use worker::js_sys::{Function, Reflect};
use worker::{SqlStorage, SqlStorageValue, Storage};

/// The schema of the run, created when the object starts. Each statement is idempotent.
const SCHEMA: [&str; 7] = [
    "CREATE TABLE IF NOT EXISTS run (id INTEGER PRIMARY KEY CHECK (id = 1), state TEXT, context TEXT)",
    "CREATE TABLE IF NOT EXISTS applied_events (id TEXT PRIMARY KEY)",
    "CREATE TABLE IF NOT EXISTS conversations (agent TEXT PRIMARY KEY, conversation TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS commands (command INTEGER NOT NULL, attempt INTEGER NOT NULL, \
     dispatch TEXT NOT NULL, PRIMARY KEY (command, attempt))",
    "CREATE TABLE IF NOT EXISTS schedule (slot TEXT PRIMARY KEY, due INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS chain (id INTEGER PRIMARY KEY CHECK (id = 1), head TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS trail_outbox (key TEXT PRIMARY KEY, position INTEGER NOT NULL, \
     body TEXT NOT NULL)",
];

/// One statement of a commit, with its bindings.
type Statement = (&'static str, Vec<SqlStorageValue>);

/// The SQLite storage of a run's Durable Object.
pub struct SqlStore {
    storage: Storage,
    sql: SqlStorage,
}

impl SqlStore {
    /// The store of the Durable Object whose storage is `storage`.
    pub fn new(storage: Storage) -> Self {
        let sql = storage.sql();
        Self { storage, sql }
    }

    /// Creates the tables that do not exist yet.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when SQLite refuses a statement.
    pub fn create_tables(&self) -> Result<(), StoreError> {
        for statement in SCHEMA {
            self.sql.exec(statement, None).map_err(backend)?;
        }
        Ok(())
    }

    /// The rows of `query`, each as its column values.
    fn rows(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Vec<SqlStorageValue>>, StoreError> {
        self.sql
            .exec(query, bindings)
            .map_err(backend)?
            .raw()
            .collect::<Result<Vec<_>, _>>()
            .map_err(backend)
    }

    /// The statements of `commit`, with every row encoded.
    fn statements(&self, commit: &Commit) -> Result<Vec<Statement>, StoreError> {
        let mut statements: Vec<Statement> = Vec::new();
        if let Some(id) = &commit.applied {
            statements.push((
                "INSERT OR IGNORE INTO applied_events (id) VALUES (?)",
                vec![id.as_str().into()],
            ));
        }
        if commit.run.is_some() || commit.context.is_some() {
            statements.push(("INSERT OR IGNORE INTO run (id) VALUES (1)", Vec::new()));
        }
        if let Some(run) = &commit.run {
            statements.push((
                "UPDATE run SET state = ? WHERE id = 1",
                vec![serde_json::to_string(run)?.into()],
            ));
        }
        if let Some(context) = &commit.context {
            statements.push((
                "UPDATE run SET context = ? WHERE id = 1",
                vec![serde_json::to_string(context)?.into()],
            ));
        }
        for conversation in &commit.conversations {
            statements.push((
                "INSERT OR REPLACE INTO conversations (agent, conversation) VALUES (?, ?)",
                vec![
                    agent_name(conversation.agent()).into(),
                    serde_json::to_string(conversation)?.into(),
                ],
            ));
        }
        if let Some(attempt) = &commit.finished {
            statements.push((
                "DELETE FROM commands WHERE command = ? AND attempt = ?",
                attempt_key(attempt)?,
            ));
        }
        for dispatch in &commit.dispatched {
            statements.push(insert_dispatch(dispatch)?);
        }
        if let Some((attempt, started)) = &commit.started {
            let mut dispatch = self.dispatch(attempt)?.ok_or_else(|| {
                StoreError::Invalid(format!("no dispatch of attempt {attempt} to start"))
            })?;
            dispatch.started = Some(started.clone());
            statements.push(insert_dispatch(&dispatch)?);
        }
        for change in &commit.schedule {
            statements.push(match change {
                ScheduleChange::Set(row) => (
                    "INSERT OR REPLACE INTO schedule (slot, due) VALUES (?, ?)",
                    vec![row.slot.name().into(), integer(row.due.0)?],
                ),
                ScheduleChange::Clear(slot) => (
                    "DELETE FROM schedule WHERE slot = ?",
                    vec![slot.name().into()],
                ),
            });
        }
        if let Some(chain) = &commit.chain {
            statements.push((
                "INSERT OR REPLACE INTO chain (id, head) VALUES (1, ?)",
                vec![serde_json::to_string(chain)?.into()],
            ));
            // The position of a record is its place in the chain, from 1. A key that is already in
            // the outbox fails the transaction: a record is built once.
            let first = chain
                .length
                .saturating_sub(u64::try_from(commit.appended.len()).unwrap_or(u64::MAX));
            for (position, entry) in (first.saturating_add(1)..).zip(&commit.appended) {
                statements.push((
                    "INSERT INTO trail_outbox (key, position, body) VALUES (?, ?, ?)",
                    vec![
                        entry.key.as_str().into(),
                        integer(position)?,
                        entry.body.as_str().into(),
                    ],
                ));
            }
        } else if !commit.appended.is_empty() {
            return Err(StoreError::Invalid(
                "records of the audit trail without the head of the chain".to_owned(),
            ));
        }
        for key in &commit.flushed {
            statements.push((
                "DELETE FROM trail_outbox WHERE key = ?",
                vec![key.as_str().into()],
            ));
        }
        Ok(statements)
    }

    /// The stored dispatch of `attempt`, if any.
    fn dispatch(&self, attempt: &Attempt) -> Result<Option<Dispatch>, StoreError> {
        let rows = self.rows(
            "SELECT dispatch FROM commands WHERE command = ? AND attempt = ?",
            attempt_key(attempt)?,
        )?;
        rows.first()
            .map(|row| json_column(row, 0))
            .transpose()
            .map(Option::flatten)
    }

    /// Runs `statements` in one `transactionSync`.
    fn transaction(&self, statements: Vec<Statement>) -> Result<(), StoreError> {
        let raw: &JsValue = self.storage.as_raw().as_ref();
        let transaction_sync: Function = Reflect::get(raw, &JsValue::from_str("transactionSync"))
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| {
                StoreError::Backend(
                    "ctx.storage.transactionSync is not a function: the class needs SQLite storage"
                        .to_owned(),
                )
            })?;
        let sql = self.sql.clone();
        let body = Closure::once_into_js(move || -> Result<JsValue, JsValue> {
            for (query, bindings) in statements {
                sql.exec(query, bindings)
                    .map_err(|error| JsValue::from_str(&error.to_string()))?;
            }
            Ok(JsValue::UNDEFINED)
        });
        transaction_sync.call1(raw, &body).map_err(js_error)?;
        Ok(())
    }
}

impl RunStore for SqlStore {
    fn load(&self) -> Result<Snapshot, StoreError> {
        let run_row = self.rows("SELECT state, context FROM run WHERE id = 1", Vec::new())?;
        let (run, context) = match run_row.first() {
            Some(row) => (json_column(row, 0)?, json_column(row, 1)?),
            None => (None, None),
        };
        let conversations = self
            .rows(
                "SELECT conversation FROM conversations ORDER BY agent",
                Vec::new(),
            )?
            .iter()
            .filter_map(|row| json_column(row, 0).transpose())
            .collect::<Result<_, _>>()?;
        let dispatches = self
            .rows(
                "SELECT dispatch FROM commands ORDER BY command, attempt",
                Vec::new(),
            )?
            .iter()
            .filter_map(|row| json_column(row, 0).transpose())
            .collect::<Result<_, _>>()?;
        let schedule = self
            .rows("SELECT slot, due FROM schedule ORDER BY slot", Vec::new())?
            .iter()
            .map(|row| schedule_row(row))
            .collect::<Result<_, _>>()?;
        let chain = self
            .rows("SELECT head FROM chain WHERE id = 1", Vec::new())?
            .first()
            .map(|row| json_column(row, 0))
            .transpose()?
            .flatten()
            .unwrap_or_default();
        let unflushed = self
            .rows(
                "SELECT key, body FROM trail_outbox ORDER BY position",
                Vec::new(),
            )?
            .iter()
            .map(|row| trail_entry(row))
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
        let rows = self.rows(
            "SELECT 1 FROM applied_events WHERE id = ?",
            vec![id.as_str().into()],
        )?;
        Ok(!rows.is_empty())
    }

    fn commit(&self, commit: &Commit) -> Result<(), StoreError> {
        let statements = self.statements(commit)?;
        if statements.is_empty() {
            return Ok(());
        }
        self.transaction(statements)
    }
}

fn insert_dispatch(dispatch: &Dispatch) -> Result<Statement, StoreError> {
    let mut bindings = attempt_key(&dispatch.attempt)?;
    bindings.push(serde_json::to_string(dispatch)?.into());
    Ok((
        "INSERT OR REPLACE INTO commands (command, attempt, dispatch) VALUES (?, ?, ?)",
        bindings,
    ))
}

fn attempt_key(attempt: &Attempt) -> Result<Vec<SqlStorageValue>, StoreError> {
    Ok(vec![
        integer(attempt.command.0)?,
        integer(u64::from(attempt.number))?,
    ])
}

/// An integer column, within the safe integers of JavaScript.
fn integer(value: u64) -> Result<SqlStorageValue, StoreError> {
    i64::try_from(value)
        .map_err(|_| StoreError::Invalid(format!("{value} does not fit a SQLite integer")))
        .and_then(|value| SqlStorageValue::try_from_i64(value).map_err(backend))
}

/// The JSON of column `index` of `row`, or `None` for `NULL`.
fn json_column<T: DeserializeOwned>(
    row: &[SqlStorageValue],
    index: usize,
) -> Result<Option<T>, StoreError> {
    match row.get(index) {
        Some(SqlStorageValue::String(json)) => Ok(Some(serde_json::from_str(json)?)),
        Some(SqlStorageValue::Null) | None => Ok(None),
        Some(other) => Err(StoreError::Invalid(format!(
            "expected JSON text, found {other:?}"
        ))),
    }
}

fn schedule_row(row: &[SqlStorageValue]) -> Result<Row, StoreError> {
    match row {
        [SqlStorageValue::String(name), SqlStorageValue::Integer(due)] => {
            let slot = Slot::from_name(name)
                .ok_or_else(|| StoreError::Invalid(format!("unknown schedule slot {name:?}")))?;
            let due = u64::try_from(*due)
                .map_err(|_| StoreError::Invalid(format!("negative due time {due}")))?;
            Ok(Row {
                slot,
                due: Timestamp(due),
            })
        }
        other => Err(StoreError::Invalid(format!(
            "invalid schedule row {other:?}"
        ))),
    }
}

fn trail_entry(row: &[SqlStorageValue]) -> Result<TrailEntry, StoreError> {
    match row {
        [SqlStorageValue::String(key), SqlStorageValue::String(body)] => Ok(TrailEntry {
            key: key.clone(),
            body: body.clone(),
        }),
        other => Err(StoreError::Invalid(format!(
            "invalid row of the trail outbox {other:?}"
        ))),
    }
}

fn backend(error: worker::Error) -> StoreError {
    StoreError::Backend(error.to_string())
}

fn js_error(error: JsValue) -> StoreError {
    StoreError::Backend(error.as_string().unwrap_or_else(|| format!("{error:?}")))
}
