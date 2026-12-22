// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The daily write cap of a managed repository (issue #14): one Durable Object per repository,
//! named from it, that keeps the ledger of its writes in SQLite.
//!
//! | Table    | Rows                                                                    |
//! | -------- | ----------------------------------------------------------------------- |
//! | `writes` | One row per write that took a slot: its key, `<run_id>/<command id>`, and its UTC day. |
//!
//! - `POST /reserve` takes a JSON [`Reservation`] and answers a JSON [`Reserved`]: the rule of
//!   [`decide`], shared with the ledger in memory of the native tests.
//! - The run's Durable Object reaches it through [`DurableCap`], the [`WriteCap`] port of the
//!   check point. Any failure, or any answer that is not a 200 with a [`Reserved`], denies the
//!   write.
//! - The day comes in the reservation, from the clock of the run: the object reads no clock.
//! - When the cap is reached, the object logs an alert: one JSON line at error level, with the
//!   field `alert` set to [`CAP_REACHED_ALERT`]. Workers Logs indexes the fields of a JSON log
//!   line, so a query or a monitor can select it ([Workers Logs]).
//!
//! [Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/

use krixis_orchestrator::github::{
    CAP_REACHED_ALERT, CapError, Reservation, Reserved, WriteCap, decide,
};
use worker::js_sys::Uint8Array;
use worker::{
    DurableObject, Env, Method, ObjectNamespace, Request, RequestInit, Response, Result,
    SqlStorage, SqlStorageValue, State, console_error, durable_object,
};

/// The binding of the namespace of the ledgers.
pub const CAP_BINDING: &str = "WRITE_CAP";
/// The path of a reservation on the Durable Object.
pub const RESERVE_PATH: &str = "/reserve";

/// The schema of the ledger, created when the object starts. Each statement is idempotent.
const SCHEMA: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS writes (key TEXT PRIMARY KEY, day INTEGER NOT NULL)",
    "CREATE INDEX IF NOT EXISTS writes_day ON writes (day)",
];

/// The ledger of the daily write cap of one managed repository.
#[durable_object]
pub struct WriteCapObject {
    sql: SqlStorage,
}

impl DurableObject for WriteCapObject {
    fn new(state: State, _env: Env) -> Self {
        let sql = state.storage().sql();
        for statement in SCHEMA {
            if let Err(error) = sql.exec(statement, None) {
                console_error!("cannot create the ledger of the daily write cap: {error}");
            }
        }
        Self { sql }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.method() != Method::Post || req.path() != RESERVE_PATH {
            return Response::error("Not Found", 404);
        }
        // The only await of the handler, before the ledger is read.
        let Ok(reservation) = req.json::<Reservation>().await else {
            return Response::error("the body is not a reservation", 400);
        };
        match self.reserve(&reservation) {
            Ok(reserved) => {
                alert_if_reached(&reservation, reserved);
                Response::from_json(&reserved)
            }
            Err(error) => {
                console_error!(
                    "the ledger of {} cannot answer: {error}",
                    reservation.repository
                );
                Response::error(format!("the ledger cannot answer: {error}"), 500)
            }
        }
    }
}

impl WriteCapObject {
    /// Takes a slot for `reservation`, or says why not.
    ///
    /// The check and the count are atomic, and no other request of the object runs between them:
    ///
    /// - every statement is a synchronous `sql.exec`, and nothing is awaited from the first read
    ///   to the insert, so the input gate of the object delivers no other event in between: a
    ///   Durable Object runs one event's synchronous JavaScript at a time;
    /// - the writes made with no `await` in between, the delete of old slots and the insert, are
    ///   committed together, in one implicit transaction (write coalescing);
    /// - the output gate holds the answer until that transaction is stored, so a caller never
    ///   writes to GitHub on a slot that a crash would lose.
    ///
    /// Reference, checked on 2026-12-03: "Rules of Durable Objects", input gates, output gates
    /// and write coalescing,
    /// <https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/>.
    fn reserve(&self, reservation: &Reservation) -> Result<Reserved> {
        let day = integer(reservation.day.0)?;
        let key = SqlStorageValue::from(reservation.key.as_str().to_owned());
        self.sql.exec(
            "DELETE FROM writes WHERE day < ?",
            vec![integer(reservation.day.oldest_kept().0)?],
        )?;
        let existing = self
            .rows("SELECT day FROM writes WHERE key = ?", vec![key.clone()])?
            .first()
            .map(|row| column(row, "day"))
            .transpose()?;
        let count = self
            .rows(
                "SELECT COUNT(*) FROM writes WHERE day = ?",
                vec![day.clone()],
            )?
            .first()
            .map_or(Ok(0), |row| column(row, "count"))?;
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        let reserved = decide(
            existing.map(krixis_orchestrator::github::UtcDay),
            count,
            reservation.limit,
        );
        if matches!(reserved, Reserved::Counted { .. }) {
            self.sql.exec(
                "INSERT INTO writes (key, day) VALUES (?, ?)",
                vec![key, day],
            )?;
        }
        Ok(reserved)
    }

    /// The rows of `query`, each as its column values.
    fn rows(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Vec<SqlStorageValue>>> {
        self.sql.exec(query, bindings)?.raw().collect()
    }
}

/// The first column of `row`, a non-negative integer. workers-rs v0.9.0 reads every JavaScript
/// number that is a safe integer as [`SqlStorageValue::Integer`] (`worker/src/sql.rs`).
fn column(row: &[SqlStorageValue], what: &str) -> Result<u64> {
    match row.first() {
        Some(SqlStorageValue::Integer(value)) => u64::try_from(*value)
            .map_err(|_| worker::Error::RustError(format!("negative {what}: {value}"))),
        other => Err(worker::Error::RustError(format!(
            "expected an integer {what}, found {other:?}"
        ))),
    }
}

/// An integer binding, within the safe integers of JavaScript.
fn integer(value: u64) -> Result<SqlStorageValue> {
    i64::try_from(value)
        .map_err(|_| worker::Error::RustError(format!("{value} does not fit a SQLite integer")))
        .and_then(SqlStorageValue::try_from_i64)
}

/// Logs the alert of a reached cap: when a write takes the last slot of the day, and when the
/// cap denies one.
fn alert_if_reached(reservation: &Reservation, reserved: Reserved) {
    let (count, limit, what) = match reserved {
        Reserved::Counted { count, limit } if count >= limit => {
            (count, limit, "the last slot is taken")
        }
        Reserved::Full { count, limit } => (count, limit, "a write is denied"),
        Reserved::Counted { .. } | Reserved::AlreadyCounted { .. } => return,
    };
    let line = serde_json::json!({
        "alert": CAP_REACHED_ALERT,
        "message": format!("the daily write cap of the repository is reached: {what}"),
        "repository": reservation.repository,
        "day": reservation.day.to_string(),
        "count": count,
        "limit": limit,
        "key": reservation.key.as_str(),
    });
    console_error!("{line}");
}

/// The [`WriteCap`] port of the run's Durable Object: the ledger of each repository, in the
/// Durable Object named from it.
pub struct DurableCap {
    namespace: core::result::Result<ObjectNamespace, String>,
}

impl DurableCap {
    /// The ledgers of the namespace that `env` binds. A missing binding denies every write.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        Self {
            namespace: env
                .durable_object(CAP_BINDING)
                .map_err(|_| format!("the Durable Object binding {CAP_BINDING} is missing")),
        }
    }

    /// One reservation through the stub of the ledger: the namespace, the id from the name of
    /// the repository, its stub, then a `fetch` (workers-rs v0.9.0, `worker/src/durable.rs`).
    async fn send(&self, reservation: &Reservation) -> core::result::Result<Reserved, String> {
        let namespace = self.namespace.as_ref().map_err(Clone::clone)?;
        let stub = namespace
            .id_from_name(&reservation.repository)
            .and_then(|id| id.get_stub())
            .map_err(|error| format!("no stub for the ledger: {error}"))?;
        let body = serde_json::to_vec(reservation).map_err(|error| error.to_string())?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post);
        init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
        let url = format!("https://write-cap{RESERVE_PATH}");
        let request = Request::new_with_init(&url, &init).map_err(|error| error.to_string())?;
        let mut response = stub
            .fetch_with_request(request)
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status_code();
        let bytes = response.bytes().await.map_err(|error| error.to_string())?;
        if status != 200 {
            return Err(format!(
                "the ledger answered HTTP {status}: {}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(256)])
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("the answer is not a count: {error}"))
    }
}

impl WriteCap for DurableCap {
    async fn reserve(&self, reservation: &Reservation) -> core::result::Result<Reserved, CapError> {
        self.send(reservation).await.map_err(CapError)
    }
}
