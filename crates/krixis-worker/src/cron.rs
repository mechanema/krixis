// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The cron jobs of Krixis (issue #16), in this Worker: it holds the key of the factory's GitHub
//! App, the `RUN` and `WRITE_CAP` bindings, and the D1 run index, `RUN_INDEX`. The ingress never
//! holds the factory's key (ADR-0003).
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
//! reports. Each 15 minutes it reads, from the D1 run index ([`D1Index`], issue #74), the runs
//! that are not terminal and whose state has not changed for [`Run::STUCK_AFTER`], and posts
//! `StuckReported` to each. The report also re-arms the alarm of the object, which heals a run
//! whose alarm was lost. An escalated run logs the alert [`STUCK_ALERT`] (see `run.rs`).
//!
//! The index is a derived view: a run whose row was never written, because every write of its
//! row failed, is not read. A tick whose index cannot be read logs one error line, and reports no
//! run.

use krixis_core::id::RunId;
use krixis_core::run::Run;
use krixis_core::units::Timestamp;
use krixis_orchestrator::{IndexError, RunIndex};
use serde_json::json;
use worker::{Env, console_error, console_log};

use crate::index::D1Index;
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
            let sweep =
                sweep_stuck(&D1Index::from_env(env), &DurableRuns::from_env(env), now).await;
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

/// Posts `StuckReported` to each quiet run of `index` at `now`: each run that is not terminal and
/// whose state changed [`Run::STUCK_AFTER`] or more before `now`.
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
        Sweep::NoIndex(error) => console_error!(
            "{}",
            json!({
                "krixis": "cron",
                "job": "stuck_runs",
                "message": "the run index cannot be read: no run is reported",
                "error": error.to_string(),
            })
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
    use krixis_core::units::{Cost, Timestamp};
    use krixis_orchestrator::{IndexError, IndexRow, MemoryIndex, RunIndex};
    use similar_asserts::assert_eq;

    use super::{AUDIT_CRON, STUCK_RUNS_CRON, Sweep, stuck_delivery, sweep_stuck};
    use crate::intake::RunDelivery;
    use crate::run::Delivery;

    const NOW: Timestamp = Timestamp(10_000_000_000);
    const MINUTE: u64 = 60 * 1_000;

    fn run_id(name: &str) -> RunId {
        RunId::new(format!("krixis-{name}")).expect("a valid run id")
    }

    /// An index whose runs entered `phase` `minutes_ago` minutes before [`NOW`].
    fn index(rows: &[(&str, Phase, u64)]) -> MemoryIndex {
        let index = MemoryIndex::new();
        for (name, phase, minutes_ago) in rows {
            let row = IndexRow {
                run_id: run_id(name),
                repository: None,
                issue: None,
                state: phase.name().to_owned(),
                phase: *phase,
                changed_at: Timestamp(NOW.0 - minutes_ago * MINUTE),
                cost: Cost::ZERO,
                revision: 1,
            };
            pollster::block_on(index.record(&row)).expect("the memory index should not fail");
        }
        index
    }

    /// An index that cannot be read, as a missing D1 binding.
    struct DownIndex;

    impl RunIndex for DownIndex {
        async fn record(&self, _row: &IndexRow) -> Result<(), IndexError> {
            Err(IndexError("the D1 binding RUN_INDEX is missing".to_owned()))
        }

        async fn quiet_since(&self, _before: Timestamp) -> Result<Vec<RunId>, IndexError> {
            Err(IndexError("the D1 binding RUN_INDEX is missing".to_owned()))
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
    fn a_run_is_reported_once_its_state_is_30_minutes_old_and_not_terminal() {
        let index = index(&[
            ("fresh", Phase::Active(ActivePhase::Coding), 29),
            ("quiet", Phase::Active(ActivePhase::Coding), 30),
            ("old", Phase::Delivered, 600),
            ("closed", Phase::Closed(CloseReason::LabelRemoved), 600),
        ]);
        let runs = FakeRuns {
            status: 200,
            down: None,
            posted: RefCell::new(Vec::new()),
        };

        let sweep = pollster::block_on(sweep_stuck(&index, &runs, NOW));

        assert_eq!(
            sweep,
            Sweep::Done {
                reported: Vec::from([run_id("quiet")]),
                failed: Vec::new(),
            }
        );
    }

    #[test]
    fn each_quiet_run_gets_a_report_that_its_object_reads_as_an_event() {
        let index = index(&[
            ("a", Phase::Active(ActivePhase::Planning), 45),
            ("b", Phase::Delivered, 45),
        ]);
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
        let index = index(&[
            ("a", Phase::Active(ActivePhase::Planning), 46),
            ("b", Phase::Active(ActivePhase::Coding), 45),
        ]);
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
    fn an_index_that_cannot_be_read_reports_no_run() {
        let runs = FakeRuns {
            status: 200,
            down: None,
            posted: RefCell::new(Vec::new()),
        };

        let sweep = pollster::block_on(sweep_stuck(&DownIndex, &runs, NOW));

        assert_eq!(
            sweep,
            Sweep::NoIndex(IndexError("the D1 binding RUN_INDEX is missing".to_owned()))
        );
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
