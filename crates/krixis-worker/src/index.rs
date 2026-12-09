// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The D1 run index (issue #74): the [`RunIndex`] of the run's Durable Object and of the
//! stuck-run detector.
//!
//! The database is bound as [`RUN_INDEX_BINDING`] in this Worker only. Its schema is the SQL
//! migrations of [`MIGRATIONS_DIR`], which Wrangler applies (`wrangler d1 migrations apply`): the
//! table `run_index`, one row per run, with the fields of [`IndexRow`] as its [`COLUMNS`].
//!
//! - [`UPSERT`] writes a row: an insert, or an update of the row of its run when its revision is
//!   higher. The same row written twice changes nothing, and an older row never replaces a newer
//!   one: the rule of [`IndexRow::supersedes`], in SQL.
//! - [`QUIET`] reads the runs that the detector reports: not terminal, and in the same state since
//!   a time. The index `run_index_quiet` serves it.
//!
//! Each number is bound as a JavaScript number, a double: the `D1Type::Integer` of workers-rs
//! 0.9.0 holds an `i32`, too small for a time in milliseconds. D1 writes a number as REAL, and
//! the `STRICT` table stores it in its `INTEGER` column as an integer ([D1: type conversion]). A
//! double holds every integer up to 2^53 - 1 exactly, the limit that D1 documents; [`exact_number`]
//! refuses any larger one rather than round it.
//!
//! [D1: type conversion]: https://developers.cloudflare.com/d1/worker-api/#type-conversion

use krixis_core::id::RunId;
use krixis_core::units::Timestamp;
use krixis_orchestrator::{IndexError, IndexRow, RunIndex};
use serde::Deserialize;
use wasm_bindgen::JsValue;
use worker::{D1Database, Env};

/// The binding of the D1 database of the run index.
pub const RUN_INDEX_BINDING: &str = "RUN_INDEX";
/// The name of the D1 database, as Wrangler creates it.
pub const DATABASE_NAME: &str = "krixis-run-index";
/// The directory of the SQL migrations of the database, next to `wrangler.jsonc`.
pub const MIGRATIONS_DIR: &str = "migrations";

/// The columns of the table `run_index`, in the order of the parameters of [`UPSERT`].
pub const COLUMNS: [&str; 9] = [
    "run_id",
    "repository",
    "issue",
    "state",
    "phase",
    "terminal",
    "changed_at",
    "cost",
    "revision",
];

/// Writes one row: `?1` to `?9` are the [`COLUMNS`], in order.
pub const UPSERT: &str = "INSERT INTO run_index \
     (run_id, repository, issue, state, phase, terminal, changed_at, cost, revision) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
     ON CONFLICT (run_id) DO UPDATE SET \
     repository = excluded.repository, issue = excluded.issue, state = excluded.state, \
     phase = excluded.phase, terminal = excluded.terminal, changed_at = excluded.changed_at, \
     cost = excluded.cost, revision = excluded.revision \
     WHERE excluded.revision > run_index.revision";

/// The runs that are not terminal and changed at or before `?1`, the oldest change first.
pub const QUIET: &str = "SELECT run_id FROM run_index \
     WHERE terminal = 0 AND changed_at <= ?1 ORDER BY changed_at";

/// The largest integer that a double holds exactly, with every integer below it: 2^53 - 1.
const MAX_EXACT: u64 = (1 << 53) - 1;

/// The run index of the Worker: the D1 database bound as [`RUN_INDEX_BINDING`].
pub struct D1Index {
    database: Result<D1Database, String>,
}

impl D1Index {
    /// The index of `env`. A missing binding is an error at each call: a write is logged, and the
    /// detector reads no run.
    pub fn from_env(env: &Env) -> Self {
        Self {
            database: env
                .d1(RUN_INDEX_BINDING)
                .map_err(|error| format!("the D1 binding {RUN_INDEX_BINDING} is missing: {error}")),
        }
    }

    fn database(&self) -> Result<&D1Database, IndexError> {
        self.database
            .as_ref()
            .map_err(|error| IndexError(error.clone()))
    }
}

impl RunIndex for D1Index {
    async fn record(&self, row: &IndexRow) -> Result<(), IndexError> {
        let values: Vec<JsValue> = parameters(row)?.iter().map(Parameter::to_js).collect();
        self.database()?
            .prepare(UPSERT)
            .bind(&values)
            .map_err(failed)?
            .run()
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError> {
        let before = Parameter::Number(exact_number(before.0)?).to_js();
        let rows: Vec<QuietRow> = self
            .database()?
            .prepare(QUIET)
            .bind(&[before])
            .map_err(failed)?
            .all()
            .await
            .map_err(failed)?
            .results()
            .map_err(failed)?;
        rows.into_iter()
            .map(|row| {
                RunId::new(row.run_id)
                    .map_err(|error| IndexError(format!("a stored run id is invalid: {error}")))
            })
            .collect()
    }
}

/// A row of [`QUIET`].
#[derive(Deserialize)]
struct QuietRow {
    run_id: String,
}

/// A parameter of a statement, before it becomes a JavaScript value.
#[derive(Debug, Clone, PartialEq)]
pub enum Parameter {
    /// SQL `NULL`.
    Null,
    /// A text.
    Text(String),
    /// A number, which SQLite stores as an integer when it has no fraction.
    Number(f64),
}

impl Parameter {
    fn to_js(&self) -> JsValue {
        match self {
            Self::Null => JsValue::NULL,
            Self::Text(text) => JsValue::from_str(text),
            Self::Number(number) => JsValue::from_f64(*number),
        }
    }
}

/// The parameters of [`UPSERT`] for `row`, in the order of [`COLUMNS`].
///
/// # Errors
///
/// Returns an [`IndexError`] when a number of the row is above 2^53 - 1, or the phase does not
/// encode.
pub fn parameters(row: &IndexRow) -> Result<[Parameter; 9], IndexError> {
    let phase = serde_json::to_string(&row.phase)
        .map_err(|error| IndexError(format!("the phase does not encode: {error}")))?;
    Ok([
        Parameter::Text(row.run_id.as_str().to_owned()),
        row.repository
            .as_ref()
            .map_or(Parameter::Null, |repository| {
                Parameter::Text(repository.clone())
            }),
        match row.issue {
            Some(issue) => Parameter::Number(exact_number(issue)?),
            None => Parameter::Null,
        },
        Parameter::Text(row.state.clone()),
        Parameter::Text(phase),
        Parameter::Number(if row.phase.is_terminal() { 1.0 } else { 0.0 }),
        Parameter::Number(exact_number(row.changed_at.0)?),
        Parameter::Number(exact_number(row.cost.0)?),
        Parameter::Number(exact_number(row.revision)?),
    ])
}

/// `value` as a double, which holds it exactly up to 2^53 - 1.
///
/// # Errors
///
/// Returns an [`IndexError`] above 2^53 - 1: a double would round it.
pub fn exact_number(value: u64) -> Result<f64, IndexError> {
    if value > MAX_EXACT {
        return Err(IndexError(format!(
            "{value} is above 2^53 - 1: D1 would store it rounded"
        )));
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "checked above: a double holds every integer up to 2^53 - 1 exactly"
    )]
    Ok(value as f64)
}

fn failed(error: worker::Error) -> IndexError {
    IndexError(error.to_string())
}

#[cfg(test)]
mod tests {
    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, EscalationReason, Phase};
    use krixis_core::units::{Cost, Timestamp};
    use krixis_orchestrator::IndexRow;
    use similar_asserts::assert_eq;

    use super::{
        COLUMNS, DATABASE_NAME, MIGRATIONS_DIR, Parameter, QUIET, RUN_INDEX_BINDING, UPSERT,
        exact_number, parameters,
    };

    const WRANGLER: &str = include_str!("../wrangler.jsonc");
    const MIGRATION: &str = include_str!("../migrations/0001_create_run_index.sql");

    fn row(phase: Phase) -> IndexRow {
        IndexRow {
            run_id: RunId::new("krixis-a").expect("should be a valid run id"),
            repository: Some("mechanema/krixis".to_owned()),
            issue: Some(74),
            state: phase.name().to_owned(),
            phase,
            changed_at: Timestamp(1_765_264_000_000),
            cost: Cost(1_200),
            revision: 3,
        }
    }

    /// The text of the statement `CREATE TABLE run_index (...)` of the migration.
    fn create_table() -> &'static str {
        let start = MIGRATION
            .find("CREATE TABLE run_index (")
            .expect("the migration should create the table run_index");
        let end = MIGRATION[start..]
            .find(") STRICT;")
            .expect("the table should be STRICT, so D1 stores each bound number as an integer");
        &MIGRATION[start..start + end]
    }

    #[test]
    fn the_binding_of_wrangler_is_the_binding_of_the_code() {
        let binding = format!(
            "\"d1_databases\": [\n    {{\n      \"binding\": \"{RUN_INDEX_BINDING}\",\n      \
             \"database_name\": \"{DATABASE_NAME}\",\n      \"migrations_dir\": \"{MIGRATIONS_DIR}\"\n    }}\n  ]"
        );

        assert!(
            WRANGLER.contains(&binding),
            "wrangler.jsonc should bind {DATABASE_NAME} as {RUN_INDEX_BINDING}, with its \
             migrations in {MIGRATIONS_DIR}"
        );
    }

    #[test]
    fn only_this_worker_binds_the_run_index() {
        let ingress = include_str!("../../krixis-ingress/wrangler.jsonc");

        assert!(
            !ingress.contains(RUN_INDEX_BINDING) && !ingress.contains(DATABASE_NAME),
            "krixis-ingress should not bind the run index"
        );
    }

    #[test]
    fn the_migration_creates_every_column_that_the_code_writes() {
        let table = create_table();
        let declared: Vec<&str> = table
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("--") && !line.starts_with("CREATE"))
            .filter_map(|line| line.split_whitespace().next())
            .collect();

        assert_eq!(declared, COLUMNS.to_vec());
        assert!(
            table.contains("run_id TEXT NOT NULL PRIMARY KEY"),
            "run_id should be the key of the upsert"
        );
        assert!(
            MIGRATION.contains("CREATE INDEX run_index_quiet ON run_index (terminal, changed_at);"),
            "the query of the detector should have its index"
        );
    }

    #[test]
    fn the_upsert_names_every_column_and_keeps_the_latest_revision() {
        let insert = format!("(run_id, {}) VALUES", COLUMNS[1..].join(", "));
        assert!(UPSERT.contains(&insert), "{UPSERT}");
        for column in &COLUMNS[1..] {
            assert!(
                UPSERT.contains(&format!("{column} = excluded.{column}")),
                "the upsert should update {column}"
            );
        }
        assert!(
            UPSERT.ends_with("WHERE excluded.revision > run_index.revision"),
            "a row should replace only an older one"
        );
        assert!(
            QUIET.contains("terminal = 0 AND changed_at <= ?1"),
            "{QUIET}"
        );
    }

    #[test]
    fn a_row_binds_its_fields_in_the_order_of_the_columns() {
        let row = row(Phase::Escalated(EscalationReason::Stuck));

        let bound = parameters(&row).expect("the row should bind");

        assert_eq!(
            bound,
            [
                Parameter::Text("krixis-a".to_owned()),
                Parameter::Text("mechanema/krixis".to_owned()),
                Parameter::Number(74.0),
                Parameter::Text("Escalated".to_owned()),
                Parameter::Text("{\"escalated\":\"stuck\"}".to_owned()),
                Parameter::Number(1.0),
                Parameter::Number(1_765_264_000_000.0),
                Parameter::Number(1_200.0),
                Parameter::Number(3.0),
            ]
        );
    }

    #[test]
    fn a_row_with_no_repository_and_no_issue_binds_null() {
        let row = IndexRow {
            repository: None,
            issue: None,
            ..row(Phase::Active(ActivePhase::Coding))
        };

        let bound = parameters(&row).expect("the row should bind");

        assert_eq!(bound[1], Parameter::Null);
        assert_eq!(bound[2], Parameter::Null);
        assert_eq!(bound[5], Parameter::Number(0.0), "Coding is not terminal");
    }

    #[test]
    fn a_number_above_2_pow_53_minus_1_is_refused_rather_than_rounded() {
        let largest = (1_u64 << 53) - 1;

        assert_eq!(
            exact_number(largest).map(|number| number.to_string()),
            Ok("9007199254740991".to_owned())
        );
        assert!(exact_number(largest + 1).is_err());
        let row = IndexRow {
            cost: Cost(u64::MAX),
            ..row(Phase::Delivered)
        };
        assert!(
            parameters(&row).is_err(),
            "the write should fail, not round"
        );
    }
}
