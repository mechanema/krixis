// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The cron jobs of Krixis (issue #16), in this Worker: it already holds the key of the factory's
//! GitHub App, the `RUN` and `WRITE_CAP` bindings, and will hold the D1 run index. The ingress
//! never holds the factory's key (ADR-0003).
//!
//! | Cron                 | Job                                                                |
//! | -------------------- | ------------------------------------------------------------------ |
//! | [`STUCK_RUNS_CRON`]  | The stuck-run detector: pokes each quiet run with `StuckReported`. |
//! | [`AUDIT_CRON`]       | The write audit job: see [`crate::audit`].                         |
//!
//! `triggers.crons` of `wrangler.jsonc` lists the same two expressions, and a test keeps them in
//! step: the platform passes the expression that fired, character for character, and the handler
//! runs the job it names. Times are UTC.
//!
//! # The stuck-run detector
//!
//! A run is stuck when it is not terminal and its earliest timer is overdue by more than
//! [`Run::STUCK_AFTER`]. The run's Durable Object decides, from its own state: the detector only
//! reports. Each 15 minutes it reads, from the run index, the runs that are not terminal and whose
//! state has not changed for [`Run::STUCK_AFTER`], and posts `StuckReported` to each. The report
//! also re-arms the alarm of the object, which heals a run whose alarm was lost. An escalated run
//! logs the alert [`STUCK_ALERT`] (see `run.rs`).
//!
//! The D1 run index does not exist yet: `UpdateRunIndex` only logs. Until it does, the index of
//! this Worker is [`NoRunIndex`], and the job logs one line that says so at each tick.

use krixis_core::id::RunId;
use krixis_core::run::{Phase, Run};
use krixis_core::units::Timestamp;
use serde_json::json;
use thiserror::Error;
use worker::{Env, console_error, console_log};

use crate::intake::{DurableRuns, RunDelivery};

/// The cron of the stuck-run detector: every 15 minutes. A run whose alarm was lost is poked
/// within 45 minutes of its last change of state.
pub const STUCK_RUNS_CRON: &str = "*/15 * * * *";
/// The cron of the write audit job: at minute 7 of each hour.
pub const AUDIT_CRON: &str = "7 * * * *";
/// The alert of a run escalated as stuck.
pub const STUCK_ALERT: &str = "krixis.run.stuck";

/// Runs the job that `cron` names, at `now`: the scheduled time of the trigger.
pub async fn run(cron: &str, now: Timestamp, env: &Env) {
    match cron {
        STUCK_RUNS_CRON => {
            let sweep = sweep_stuck(&NoRunIndex, &DurableRuns::from_env(env), now).await;
            log_sweep(&sweep);
        }
        AUDIT_CRON => crate::audit::run(now, env).await,
        other => console_error!(
            "{}",
            json!({
                "krixis": "cron",
                "message": "no job runs on this cron: wrangler.jsonc and src/cron.rs differ",
                "cron": other,
            })
        ),
    }
}

/// One row of the run index: the run, its state, and when it entered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
    /// The run.
    pub run_id: RunId,
    /// Its state.
    pub phase: Phase,
    /// When it entered that state.
    pub changed_at: Timestamp,
}

/// The run index that the detector reads: the D1 run index, once it exists.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of a D1 binding are not Send"
)]
pub trait RunIndex {
    /// The runs that are not terminal and whose state changed at or before `before`.
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the index cannot be read.
    async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError>;
}

/// A run index that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IndexError {
    /// The D1 run index is not built yet.
    #[error("the D1 run index does not exist yet: the stuck-run detector reads no run")]
    Missing,
    /// The query failed.
    #[error("the run index cannot be read: {0}")]
    Failed(String),
}

/// The run index of the Worker until the D1 run index exists.
pub struct NoRunIndex;

impl RunIndex for NoRunIndex {
    async fn quiet_since(&self, _before: Timestamp) -> Result<Vec<RunId>, IndexError> {
        Err(IndexError::Missing)
    }
}

/// The runs of `rows` that the detector pokes at `now`: not terminal, and in the same state for
/// [`Run::STUCK_AFTER`] or more. The D1 index runs the same filter as a query.
#[must_use]
pub fn quiet_runs(rows: &[IndexRow], now: Timestamp) -> Vec<RunId> {
    rows.iter()
        .filter(|row| {
            !row.phase.is_terminal() && now.saturating_since(row.changed_at) >= Run::STUCK_AFTER
        })
        .map(|row| row.run_id.clone())
        .collect()
}

/// What one tick of the detector did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sweep {
    /// The index could not be read: no run was poked.
    NoIndex(IndexError),
    /// The runs poked, and those whose object did not take the report.
    Done {
        /// The runs whose object took the report.
        reported: Vec<RunId>,
        /// The runs whose object did not take it, and why.
        failed: Vec<(RunId, String)>,
    },
}

/// Posts `StuckReported` to each quiet run of `index` at `now`.
pub async fn sweep_stuck<I: RunIndex, D: RunDelivery>(
    index: &I,
    runs: &D,
    now: Timestamp,
) -> Sweep {
    let before = Timestamp(now.0.saturating_sub(Run::STUCK_AFTER.0));
    let quiet = match index.quiet_since(before).await {
        Ok(quiet) => quiet,
        Err(error) => return Sweep::NoIndex(error),
    };
    let mut reported = Vec::new();
    let mut failed = Vec::new();
    for run_id in quiet {
        match runs.deliver(&run_id, stuck_delivery(&run_id, now)).await {
            Ok(200) => reported.push(run_id),
            Ok(status) => failed.push((run_id, format!("the run answered {status}"))),
            Err(error) => failed.push((run_id, error)),
        }
    }
    Sweep::Done { reported, failed }
}

/// The delivery of `StuckReported` to `run_id`, as `POST /events` of its object reads it. The
/// event id names the tick: a second post of the same tick is dropped.
#[must_use]
pub fn stuck_delivery(run_id: &RunId, now: Timestamp) -> Vec<u8> {
    json!({
        "kind": "event",
        "id": format!("stuck-{run_id}-{now}"),
        "event": "stuck_reported",
    })
    .to_string()
    .into_bytes()
}

/// Logs one JSON line for a tick of the detector.
fn log_sweep(sweep: &Sweep) {
    match sweep {
        Sweep::NoIndex(error) => console_log!(
            "{}",
            json!({"krixis": "cron", "job": "stuck_runs", "message": error.to_string()})
        ),
        Sweep::Done { reported, failed } => {
            let line = json!({
                "krixis": "cron",
                "job": "stuck_runs",
                "reported": reported.iter().map(RunId::as_str).collect::<Vec<_>>(),
                "failed": failed
                    .iter()
                    .map(|(run_id, error)| json!({"run": run_id.as_str(), "error": error}))
                    .collect::<Vec<_>>(),
            });
            if failed.is_empty() {
                console_log!("{line}");
            } else {
                console_error!("{line}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use krixis_core::id::{EventId, RunId};
    use krixis_core::run::{ActivePhase, CloseReason, Event, Phase};
    use krixis_core::units::Timestamp;
    use similar_asserts::assert_eq;

    use super::{
        AUDIT_CRON, IndexError, IndexRow, NoRunIndex, RunIndex, STUCK_RUNS_CRON, Sweep, quiet_runs,
        stuck_delivery, sweep_stuck,
    };
    use crate::intake::RunDelivery;
    use crate::run::Delivery;

    const NOW: Timestamp = Timestamp(10_000_000_000);
    const MINUTE: u64 = 60 * 1_000;

    fn run_id(name: &str) -> RunId {
        RunId::new(format!("krixis-{name}")).expect("a valid run id")
    }

    fn row(name: &str, phase: Phase, minutes_ago: u64) -> IndexRow {
        IndexRow {
            run_id: run_id(name),
            phase,
            changed_at: Timestamp(NOW.0 - minutes_ago * MINUTE),
        }
    }

    /// The index of the tests: [`quiet_runs`] over its rows.
    struct MemoryIndex(Vec<IndexRow>);

    impl RunIndex for MemoryIndex {
        async fn quiet_since(&self, before: Timestamp) -> Result<Vec<RunId>, IndexError> {
            let now = Timestamp(before.0 + krixis_core::run::Run::STUCK_AFTER.0);
            Ok(quiet_runs(&self.0, now))
        }
    }

    /// Keeps each delivery, and answers `status`, or fails for the run `down`.
    struct FakeRuns {
        status: u16,
        down: Option<RunId>,
        posted: RefCell<Vec<(RunId, Vec<u8>)>>,
    }

    impl RunDelivery for FakeRuns {
        async fn deliver(&self, run_id: &RunId, body: Vec<u8>) -> Result<u16, String> {
            if self.down.as_ref() == Some(run_id) {
                return Err("the object is unreachable".to_owned());
            }
            self.posted.borrow_mut().push((run_id.clone(), body));
            Ok(self.status)
        }
    }

    #[test]
    fn a_run_is_quiet_once_its_state_is_30_minutes_old_and_not_terminal() {
        let rows = [
            row("fresh", Phase::Active(ActivePhase::Coding), 29),
            row("quiet", Phase::Active(ActivePhase::Coding), 30),
            row("old", Phase::Delivered, 600),
            row("closed", Phase::Closed(CloseReason::LabelRemoved), 600),
        ];

        assert_eq!(quiet_runs(&rows, NOW), Vec::from([run_id("quiet")]));
    }

    #[test]
    fn each_quiet_run_gets_a_report_that_its_object_reads_as_an_event() {
        let index = MemoryIndex(Vec::from([
            row("a", Phase::Active(ActivePhase::Planning), 45),
            row("b", Phase::Delivered, 45),
        ]));
        let runs = FakeRuns {
            status: 200,
            down: None,
            posted: RefCell::new(Vec::new()),
        };

        let sweep = pollster::block_on(sweep_stuck(&index, &runs, NOW));

        assert_eq!(
            sweep,
            Sweep::Done {
                reported: Vec::from([run_id("a")]),
                failed: Vec::new(),
            }
        );
        let posted = runs.posted.borrow();
        let delivery: Delivery =
            serde_json::from_slice(&posted[0].1).expect("the object should read the delivery");
        let Delivery::Event { id, event } = delivery else {
            panic!("should be an event: {delivery:?}");
        };
        assert_eq!(id, EventId::new(format!("stuck-krixis-a-{NOW}")));
        assert_eq!(event, Event::StuckReported);
    }

    #[test]
    fn a_run_that_does_not_take_the_report_is_listed_and_the_others_go_on() {
        let index = MemoryIndex(Vec::from([
            row("a", Phase::Active(ActivePhase::Planning), 45),
            row("b", Phase::Active(ActivePhase::Coding), 45),
        ]));
        let runs = FakeRuns {
            status: 500,
            down: Some(run_id("a")),
            posted: RefCell::new(Vec::new()),
        };

        let sweep = pollster::block_on(sweep_stuck(&index, &runs, NOW));

        assert_eq!(
            sweep,
            Sweep::Done {
                reported: Vec::new(),
                failed: Vec::from([
                    (run_id("a"), "the object is unreachable".to_owned()),
                    (run_id("b"), "the run answered 500".to_owned()),
                ]),
            }
        );
    }

    #[test]
    fn without_the_run_index_no_run_is_poked() {
        let runs = FakeRuns {
            status: 200,
            down: None,
            posted: RefCell::new(Vec::new()),
        };

        let sweep = pollster::block_on(sweep_stuck(&NoRunIndex, &runs, NOW));

        assert_eq!(sweep, Sweep::NoIndex(IndexError::Missing));
        assert!(runs.posted.borrow().is_empty());
    }

    #[test]
    fn the_same_tick_names_the_same_event() {
        assert_eq!(
            stuck_delivery(&run_id("a"), NOW),
            stuck_delivery(&run_id("a"), NOW)
        );
    }

    #[test]
    fn the_crons_of_wrangler_are_the_jobs_of_the_code() {
        let wrangler = include_str!("../wrangler.jsonc");

        assert!(
            wrangler.contains(&format!(
                "\"crons\": [\"{STUCK_RUNS_CRON}\", \"{AUDIT_CRON}\"]"
            )),
            "triggers.crons of wrangler.jsonc should be [{STUCK_RUNS_CRON:?}, {AUDIT_CRON:?}]"
        );
    }
}
