// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run Durable Object, one per `run_id`, and the sandbox Container it owns.
//!
//! The object runs the loop of `krixis-orchestrator` ([ADR-0001]): this module only builds its
//! ports — the SQLite storage of the object, AI Gateway, the Container, R2, the clock and the
//! GitHub App — and routes the events and the alarm to it.
//!
//! - `POST /events` applies one event of the queue consumer (issue #20): a JSON [`Delivery`]. It
//!   runs no command: it stores the event, then sets the alarm.
//! - The alarm is the only handler that runs commands, one wake at a time. It catches its own
//!   errors and always sets a new alarm, so a run does not stop after the 6 retries that the
//!   platform gives a failing alarm handler.
//! - The single alarm of the object is set to the earliest row of the schedule table.
//!
//! The object is not a public endpoint. For local development, `POST /sandbox/smoke` runs fixed
//! probes against the sandbox, among them the crate prefetch of a fixed lockfile and the build and
//! tests of a fixed Rust library against it; `src/lib.rs` routes to it, and to `POST /events`,
//! only when `KRIXIS_DEV_ROUTES` is `enabled`.
//!
//! # Configuration
//!
//! | Binding                 | Kind     | Holds                                                         |
//! | ----------------------- | -------- | ------------------------------------------------------------- |
//! | `AI_GATEWAY_TOKEN`      | Secret   | The AI Gateway token: the only credential of model calls.     |
//! | `AI_GATEWAY_ACCOUNT_ID` | Variable | The Cloudflare account of the gateway.                        |
//! | `AI_GATEWAY_ID`         | Variable | The gateway.                                                  |
//! | `KRIXIS_RUN_SETTINGS`   | Variable | The settings of the loop, as JSON text: model, prices, gates, |
//! |                         |          | `github`: `managed_repositories` and the daily write cap,     |
//! |                         |          | `decider`: the model of the fallback decider, and `deciders`: |
//! |                         |          | the shadow decider of each gate (issue #95). No `rubrics`.    |
//! | `AI`                    | AI       | Workers AI: the Clef models of the shadow deciders.           |
//! | `KILL_SWITCH`           | KV       | The global kill switch, key `state`: only `off` lets runs     |
//! |                         |          | call. The namespace that `krixis-ingress` binds too.          |
//! | `ARTIFACTS`             | R2       | The run artifacts, under `runs/<run_id>/`.                    |
//! | `RUN_INDEX`             | D1       | The run index: one row per run (see [`crate::index`]).        |
//!
//! The GitHub App has its own bindings, read by [`crate::github`]: `GITHUB_APP_PRIVATE_KEY`
//! (secret), `GITHUB_APP_CLIENT_ID` and `KRIXIS_FORK_OWNER` (variables), and `WRITE_CAP`, the
//! Durable Objects of the daily write cap ([`crate::cap`]). The loop posts the question and the
//! notice through that port (issue #14); the intent of a run names its repository and its issue
//! once the queue consumer fills them (issue #20).
//!
//! The Anthropic key never reaches the Worker: AI Gateway holds it (BYOK). A missing gateway
//! setting fails each model call with `CommandFailed`, and missing settings fail the event.
//!
//! The decision gates call the fallback decider through the same gateway ([`DeciderPort`], issue
//! #86): one Messages API call per decision, with the model, the token limit and the effort of
//! `decider`. Settings with no `decider`, or a gateway that is not configured, fail each decision
//! call with `CommandFailed` and the reason. The rubrics of the gates are the rubrics of the
//! repository, compiled into the Worker ([`Rubrics::compiled`]): settings that set `rubrics` fail
//! the event.
//!
//! A gate whose settings name a shadow decider under `deciders` also asks its questions to Clef or
//! Clef-flash through the Workers AI binding ([`ShadowPort`], issue #95), once the fallback decider
//! has answered. The answers go to `runs/<run_id>/shadow/`, and decide nothing. The object logs one
//! JSON line per shadow call, [`SHADOW_LOG`]: the gate, the `seq`, the model, the outcome and the
//! charge, never a byte of the context. A shadow call that fails fails nothing.
//!
//! The loop reads the kill switch through [`KvSwitch`] (issue #16): with each event, at the start
//! of each wake, and again just before each model, Decision Model and GitHub call. It fails
//! closed: a switch that cannot be read counts as on.
//!
//! The crate prefetch fetches the crates of the lockfile from `static.crates.io` through
//! [`StaticCrates`] (issue #51), and logs one JSON line per download: the run, the host, the
//! crate, the version, the outcome and the size, never a byte of the body.
//!
//! # The run index
//!
//! After each event and each wake, the object writes the row of its latest state change to the
//! D1 run index ([`D1Index`], issue #74), after it sets the alarm. The write is an upsert keyed by
//! `run_id`, which keeps the row of the highest revision: a write of the alarm and a write of an
//! event can land in either order. A write that fails logs one JSON error line and does not fail
//! the event or the wake: the index is a derived view, and the storage of the object wins
//! (ADR-0001). The next state change writes the whole row again.
//!
//! [ADR-0001]: https://github.com/mechanema/krixis/blob/main/docs/adr/0001-orchestrator-durable-object.md

use core::cell::Cell;
use core::time::Duration;

use krixis_core::id::{EventId, RunId};
use krixis_core::run::{EscalationReason, Event, Phase, Start};
use krixis_core::units::Timestamp;
use krixis_orchestrator::prefetch::{CrateFetch, LOCKFILE, Prefetch, Prefetched};
use krixis_orchestrator::shadow::{SHADOW_LOG, ShadowCall, ShadowOutcome};
use krixis_orchestrator::{
    CONTEXT_ALERT, IndexError, IndexRow, Intent, LoopError, Orchestrator, Ports, PrefetchSettings,
    Report, Rubrics, RunIndex as _, Settings, TRAIL_ALERT,
};
use krixis_sandbox_client::container::{self, AGENT_BINARY, ContainerTransport};
use krixis_sandbox_client::protocol::{
    Content, DiffRequest, ExecRequest, JobEnd, JobId, JobState, JobStatus, PROBE_UNREACHED,
    ReadRequest, WriteRequest,
};
use krixis_sandbox_client::{ClientError, SandboxClient};
use serde::{Deserialize, Serialize};
use worker::{
    Date, Delay, DurableObject, Env, Method, Request, Response, Result, State, console_error,
    console_log, durable_object,
};

use crate::cron::STUCK_ALERT;
use crate::github::GitHubPort;
use crate::index::D1Index;
use crate::ports::{
    ARTIFACTS_BINDING, ContainerSandbox, DeciderPort, ModelPort, R2Artifacts, StaticCrates,
    WorkerClock,
};
use crate::shadow::ShadowPort;
use crate::storage::SqlStore;
use crate::switch::KvSwitch;

/// The path of the smoke probes on the Durable Object.
pub const SMOKE_PATH: &str = "/sandbox/smoke";
/// The path of the events on the Durable Object.
pub const EVENTS_PATH: &str = "/events";
/// The header of a development route that names the run of the Durable Object, for its logs.
pub const RUN_HEADER: &str = "x-krixis-run";
/// The variable that holds the settings of the loop, as JSON text.
pub(crate) const SETTINGS_VAR: &str = "KRIXIS_RUN_SETTINGS";
/// The delay before the next alarm when a wake fails: the next wake goes on from the stored
/// state.
const RETRY_AFTER_FAILURE_MS: u64 = 30_000;

/// How many times the Durable Object asks the agent whether it is up, after a start.
const READY_ATTEMPTS: u32 = 100;
/// The delay between two of these attempts.
const READY_DELAY: Duration = Duration::from_millis(200);
/// How long one request waits for a job to end.
const JOB_WAIT_MS: u64 = 10_000;
/// The time that a probe of the smoke checks may run, except the cargo commands.
const PROBE_TIMEOUT_MS: u64 = 30_000;
/// The time that a cargo command of the smoke checks may run. Under the emulation of
/// `linux/amd64` on an arm64 host, a build of the fixture takes tens of seconds (issue #82).
const CARGO_TIMEOUT_MS: u64 = 300_000;
/// A public address for the TCP probe. Under `wrangler dev`, a TCP connection to any address
/// opens, internet access or not: the egress sidecar of the container accepts it (issue #52).
const EGRESS_PROBE_ADDRESS: &str = "1.1.1.1:443";
/// A public address for the HTTP probe: an answer comes back only with internet access.
const EGRESS_HTTP_PROBE_ADDRESS: &str = "1.1.1.1:80";
/// The file that the smoke probes write and read back.
const SMOKE_FILE: &str = "smoke/hello.txt";
/// The time that the smoke probes give the crate prefetch.
const SMOKE_PREFETCH_MS: u64 = 60_000;
/// The lockfile of the smoke probes (issue #51), as Cargo 1.100.1 wrote it for
/// [`SMOKE_MANIFEST`] (issue #82): one small crate of crates.io, whose checksum is the one of the
/// lockfile of this repository, and the fixture, which has no source.
const SMOKE_LOCKFILE: &str = "# This file is automatically @generated by Cargo.\n\
# It is not intended for manual editing.\n\
version = 4\n\
\n\
[[package]]\n\
name = \"itoa\"\n\
version = \"1.0.19\"\n\
source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
checksum = \"3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4\"\n\
\n\
[[package]]\n\
name = \"krixis-smoke\"\n\
version = \"0.1.0\"\n\
dependencies = [\n \"itoa\",\n]\n";
/// The manifest of the Rust fixture of the smoke probes (issue #82): a library at the root of the
/// workspace, whose one dependency is the crate of [`SMOKE_LOCKFILE`].
const SMOKE_MANIFEST: &str = "[package]\n\
name = \"krixis-smoke\"\n\
version = \"0.1.0\"\n\
edition = \"2024\"\n\
publish = false\n\
\n\
[dependencies]\n\
itoa = \"=1.0.19\"\n";
/// The library of the Rust fixture, with one test. rustfmt and Clippy of Rust 1.100.1 accept it.
const SMOKE_LIBRARY: &str = r#"//! The fixture of the smoke probes of Krixis (issue #82): a library with one dependency from
//! crates.io, which the crate prefetch puts in the sandbox.

/// Formats `value` in decimal with `itoa`.
#[must_use]
pub fn decimal(value: u64) -> String {
    itoa::Buffer::new().format(value).to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_with_the_prefetched_crate() {
        assert_eq!(super::decimal(82), "82");
    }
}
"#;
/// The files of the Rust fixture, which the probes write to the workspace before the baseline, as
/// the seed of a run does. The `.gitignore` keeps the build output out of the patch.
const SMOKE_FIXTURE: [(&str, &str); 4] = [
    (LOCKFILE, SMOKE_LOCKFILE),
    ("Cargo.toml", SMOKE_MANIFEST),
    ("src/lib.rs", SMOKE_LIBRARY),
    (".gitignore", "/target\n"),
];
/// The probe of the Rust toolchain (issue #82): where `PATH` finds cargo, rustc, the subcommands of
/// the format and lint gates and the linker, their versions, and the owner and the mode of the
/// toolchain. It exits with 1 when an entry of `/usr/local/rust`, the directory of the toolchain in
/// `crates/krixis-sandbox-agent/Dockerfile`, does not belong to root, or when its group or others
/// can write it.
const SMOKE_TOOLCHAIN_PROBE: &str = r#"set -e
echo "PATH=$PATH"
for program in cargo rustc cargo-fmt cargo-clippy cc; do command -v "$program"; done
rustc --version
cargo --version
cargo fmt --version
cargo clippy --version
cc --version | head -n 1
stat -c '%U:%G %a %n' /usr/local/rust /usr/local/rust/bin /usr/local/rust/bin/cargo /usr/local/rust/bin/rustc
unsafe=$(find /usr/local/rust ! -type l \( ! -user root -o ! -group root -o -perm /022 \) | wc -l)
echo "entries of /usr/local/rust that are not root's, or that others can write: $unsafe"
test "$unsafe" -eq 0"#;
/// The build of the fixture, offline, with the lockfile as it is.
const CARGO_BUILD: [&str; 4] = ["cargo", "build", "--offline", "--locked"];
/// The tests of the fixture, offline, with the lockfile as it is.
const CARGO_TEST: [&str; 4] = ["cargo", "test", "--offline", "--locked"];
/// A format check of the kind the format hard gate runs, whose argv comes from the gate file of the
/// repository or from the settings (issue #88): it needs rustfmt.
const CARGO_FMT: [&str; 5] = ["cargo", "fmt", "--all", "--", "--check"];
/// Clippy with warnings as errors, offline, of the kind the lint hard gate runs: it needs clippy.
const CARGO_CLIPPY: [&str; 7] = [
    "cargo",
    "clippy",
    "--offline",
    "--locked",
    "--",
    "-D",
    "warnings",
];
/// The probe of the crate directory: the Cargo configuration that the agent wrote, then the
/// directory that it names, and the crate of [`SMOKE_LOCKFILE`] in it.
const SMOKE_CRATES_PROBE: &str = r#"cat "$CARGO_HOME/config.toml"; dir=$(sed -n 's/^directory = "\(.*\)"$/\1/p' "$CARGO_HOME/config.toml"); ls -A "$dir" "$dir/itoa-1.0.19"; cat "$dir/itoa-1.0.19/.cargo-checksum.json""#;

/// An event that the queue consumer delivers to the run.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delivery {
    /// The intent: it creates the run.
    Start {
        /// The event id: the delivery id of the webhook.
        id: EventId,
        /// The intent of the run, boxed: it is much larger than the other variant.
        intent: Box<Intent>,
        /// The limits and the settings of the run.
        start: Start,
    },
    /// Any other event, such as `HumanReplied` or `LabelRemoved`.
    Event {
        /// The event id: the delivery id of the webhook.
        id: EventId,
        /// The event.
        event: Event,
    },
}

/// The run Durable Object.
#[durable_object]
pub struct RunObject {
    state: State,
    env: Env,
    /// Whether a wake runs in this instance: the host of the loop runs one wake at a time.
    waking: Cell<bool>,
}

impl DurableObject for RunObject {
    fn new(state: State, env: Env) -> Self {
        if let Err(error) = SqlStore::new(state.storage()).create_tables() {
            console_error!("cannot create the tables of the run: {error}");
        }
        Self {
            state,
            env,
            waking: Cell::new(false),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.method() != Method::Post {
            return Response::error("Not Found", 404);
        }
        match req.path().as_str() {
            SMOKE_PATH => match self.smoke(smoke_run(&req)).await {
                Ok(report) => Response::from_json(&report),
                Err(err) => Response::error(format!("sandbox smoke check failed: {err}"), 502),
            },
            EVENTS_PATH => {
                let Ok(delivery) = req.json::<Delivery>().await else {
                    return Response::error("the body is not an event delivery", 400);
                };
                match self.receive(delivery).await {
                    Ok(report) => Response::from_json(&summary(&report)),
                    Err(error) => {
                        console_error!("the event was not applied: {error}");
                        Response::error(format!("the event was not applied: {error}"), 500)
                    }
                }
            }
            _ => Response::error("Not Found", 404),
        }
    }

    async fn alarm(&self) -> Result<Response> {
        if self.waking.replace(true) {
            // The wake that runs sets the next alarm when it ends.
            return Response::ok("a wake runs");
        }
        let woken = self.wake().await;
        self.waking.set(false);
        let next = match &woken {
            Ok(report) => {
                log(report);
                report.next_alarm
            }
            Err(error) => {
                console_error!("the wake stopped: {error}");
                Some(
                    Timestamp(Date::now().as_millis())
                        .saturating_add(krixis_core::units::DurationMs(RETRY_AFTER_FAILURE_MS)),
                )
            }
        };
        // The handler catches its own errors: a failing alarm handler is retried 6 times only.
        if let Err(error) = self.set_alarm(next).await {
            console_error!("cannot set the next alarm: {error}");
        }
        if let Ok(report) = &woken {
            self.write_index(report).await;
        }
        Response::ok("")
    }
}

impl RunObject {
    /// Applies one delivery, then sets the alarm to the earliest row of the schedule table.
    async fn receive(&self, delivery: Delivery) -> core::result::Result<Report, String> {
        let settings = self.settings()?;
        let switch = KvSwitch::from_env(&self.env);
        let store = SqlStore::new(self.state.storage());
        let model = ModelPort::from_env(&self.env);
        let sandbox = ContainerSandbox::new(&self.state);
        let artifacts = self.artifacts()?;
        let decider = DeciderPort::from_env(&self.env, settings.decider.as_ref());
        let shadow = ShadowPort::from_env(&self.env);
        let github = GitHubPort::from_env(&self.env, &settings.github);
        let orchestrator = Orchestrator::new(
            Ports {
                store: &store,
                model: &model,
                sandbox: &sandbox,
                decider: &decider,
                artifacts: &artifacts,
                clock: &WorkerClock,
                github: &github,
                switch: &switch,
                trail: &artifacts,
                registry: &StaticCrates,
                shadow: &shadow,
            },
            &settings,
        );
        let report = match delivery {
            Delivery::Start { id, intent, start } => orchestrator.start(id, *intent, start).await,
            Delivery::Event { id, event } => orchestrator.deliver(id, event).await,
        }
        .map_err(|error: LoopError| error.to_string())?;
        log(&report);
        let alarm = self.set_alarm(report.next_alarm).await;
        // Written even when the alarm cannot be set: the event is stored either way.
        self.write_index(&report).await;
        alarm.map_err(|error| error.to_string())?;
        Ok(report)
    }

    /// Writes the row of the latest state change of `report` to the run index, if the call
    /// changed the state. A failed write logs one JSON error line, and nothing else: the next
    /// state change writes the whole row again.
    async fn write_index(&self, report: &Report) {
        let Some(row) = report.index_rows.last() else {
            return;
        };
        if let Err(error) = D1Index::from_env(&self.env).record(row).await {
            console_error!("{}", index_failure(row, &error));
        }
    }

    /// One wake of the loop: the due timers, the attempts that started, the commands that wait.
    async fn wake(&self) -> core::result::Result<Report, String> {
        let settings = self.settings()?;
        let store = SqlStore::new(self.state.storage());
        let model = ModelPort::from_env(&self.env);
        let sandbox = ContainerSandbox::new(&self.state);
        let artifacts = self.artifacts()?;
        let decider = DeciderPort::from_env(&self.env, settings.decider.as_ref());
        let shadow = ShadowPort::from_env(&self.env);
        let github = GitHubPort::from_env(&self.env, &settings.github);
        let switch = KvSwitch::from_env(&self.env);
        let orchestrator = Orchestrator::new(
            Ports {
                store: &store,
                model: &model,
                sandbox: &sandbox,
                decider: &decider,
                artifacts: &artifacts,
                clock: &WorkerClock,
                github: &github,
                switch: &switch,
                trail: &artifacts,
                registry: &StaticCrates,
                shadow: &shadow,
            },
            &settings,
        );
        orchestrator.wake().await.map_err(|error| error.to_string())
    }

    /// Sets the single alarm of the object to `due`, or deletes it.
    async fn set_alarm(&self, due: Option<Timestamp>) -> Result<()> {
        let storage = self.state.storage();
        match due {
            Some(due) => {
                let due = i64::try_from(due.0)
                    .map_err(|_| worker::Error::RustError(format!("due time {due} too large")))?;
                storage.set_alarm(due).await
            }
            None => storage.delete_alarm().await,
        }
    }

    /// The settings of the loop, from their variable, with the compiled rubrics.
    fn settings(&self) -> core::result::Result<Settings, String> {
        let text = self
            .env
            .var(SETTINGS_VAR)
            .map_err(|_| format!("the variable {SETTINGS_VAR} is not set"))?
            .to_string();
        run_settings(&text)
    }

    fn artifacts(&self) -> core::result::Result<R2Artifacts, String> {
        self.env
            .bucket(ARTIFACTS_BINDING)
            .map(R2Artifacts::new)
            .map_err(|error| format!("the R2 binding {ARTIFACTS_BINDING} is missing: {error}"))
    }
}

/// The settings of the loop in `text`, the JSON of [`SETTINGS_VAR`], with the rubrics that the
/// build compiled from `rubrics/<gate>.yaml` ([`Rubrics::compiled`], issue #86).
///
/// The rubrics of the repository are the only rubrics of a deployed run: settings that carry their
/// own `rubrics` are refused, not overwritten, so that a hand-written rubric never looks applied.
fn run_settings(text: &str) -> core::result::Result<Settings, String> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("{SETTINGS_VAR} is invalid: {error}"))?;
    if value.get("rubrics").is_some() {
        return Err(format!(
            "{SETTINGS_VAR} sets `rubrics`: the Worker reads the rubrics of the repository, \
             compiled from rubrics/<gate>.yaml; remove the key"
        ));
    }
    let mut settings: Settings = serde_json::from_value(value)
        .map_err(|error| format!("{SETTINGS_VAR} is invalid: {error}"))?;
    settings.rubrics = Rubrics::compiled()
        .map_err(|error| format!("the compiled rubrics do not load: {error}"))?;
    Ok(settings)
}

/// The log line of a row that the run index did not take: one JSON line at error level.
fn index_failure(row: &IndexRow, error: &IndexError) -> serde_json::Value {
    serde_json::json!({
        "krixis": "run_index",
        "message": "the row of the run was not written to the run index: the next state change \
                    writes it again",
        "run": row.run_id.as_str(),
        "state": row.state,
        "revision": row.revision,
        "error": error.to_string(),
    })
}

/// The alert of a call of the loop that escalated the run as stuck (issue #16), if it did: one JSON
/// line, as the alert of the daily write cap.
fn stuck_alert(report: &Report) -> Option<serde_json::Value> {
    report
        .phase_changes
        .contains(&Phase::Escalated(EscalationReason::Stuck))
        .then(|| {
            serde_json::json!({
                "alert": STUCK_ALERT,
                "message": "the run is escalated as stuck: one of its timers was overdue by more \
                            than 30 minutes",
                "run": report.run_id.as_ref().map(RunId::as_str),
            })
        })
}

/// One JSON line per record of the audit trail that a call could not append (issue #17): the
/// alert [`TRAIL_ALERT`]. The record stays in the outbox of the run, and a later wake appends it.
fn trail_alerts(report: &Report) -> Vec<serde_json::Value> {
    report
        .trail_errors
        .iter()
        .map(|error| {
            serde_json::json!({
                "alert": TRAIL_ALERT,
                "message": "a record of the audit trail is not in R2 yet: the run appends it \
                            again",
                "run": report.run_id.as_ref().map(RunId::as_str),
                "error": error,
            })
        })
        .collect()
}

/// One JSON line per tool output or hard gate log that R2 did not take (issue #22): the alert
/// [`CONTEXT_ALERT`]. It names the key and the size, never a byte of the content. The model read
/// the preview, and the run went on.
fn context_alerts(report: &Report) -> Vec<serde_json::Value> {
    report
        .unstored
        .iter()
        .map(|unstored| {
            serde_json::json!({
                "alert": CONTEXT_ALERT,
                "message": "a tool output or a hard gate log is not in R2: the model read its \
                            preview only",
                "run": report.run_id.as_ref().map(RunId::as_str),
                "key": unstored.key,
                "bytes": unstored.bytes,
                "error": unstored.error,
            })
        })
        .collect()
}

/// One JSON line per download of a crate of the crate prefetch (issue #51): the run, the host,
/// the crate, the version, the outcome and the size of the body, never a byte of it.
fn crate_fetches(run: Option<&RunId>, fetches: &[CrateFetch]) -> Vec<serde_json::Value> {
    fetches
        .iter()
        .map(|fetch| {
            serde_json::json!({
                "krixis": "crate_fetch",
                "run": run.map(RunId::as_str),
                "host": fetch.host,
                "crate": fetch.name,
                "version": fetch.version,
                "outcome": fetch.outcome.name(),
                "status": fetch.outcome.status(),
                "bytes": fetch.bytes,
            })
        })
        .collect()
}

/// One JSON line per call of a shadow decider (issue #95): [`SHADOW_LOG`], with the run, the gate,
/// the `seq` of its decision record, the model, the outcome and the charge. A stored call names its
/// key and the model version of the reply; a failed one, its reason. Never a byte of the context.
fn shadow_lines(run: Option<&RunId>, calls: &[ShadowCall]) -> Vec<serde_json::Value> {
    calls
        .iter()
        .map(|call| {
            let mut line = serde_json::json!({
                "krixis": SHADOW_LOG,
                "run": run.map(RunId::as_str),
                "gate": call.gate,
                "seq": call.seq,
                "model": call.model.model_id(),
                "outcome": call.outcome.name(),
                "charged": call.charged,
            });
            match &call.outcome {
                ShadowOutcome::Stored { key, model_version } => {
                    line["key"] = serde_json::json!(key);
                    line["model_version"] = serde_json::json!(model_version);
                }
                ShadowOutcome::Unstored { key, error } => {
                    line["key"] = serde_json::json!(key);
                    line["error"] = serde_json::json!(error);
                }
                ShadowOutcome::Refused(reason) | ShadowOutcome::Failed(reason) => {
                    line["error"] = serde_json::json!(reason);
                }
                ShadowOutcome::Held => {}
            }
            line
        })
        .collect()
}

/// What the answer to a delivery says.
#[derive(Debug, Serialize)]
struct Summary {
    phase: Option<&'static str>,
    next_alarm: Option<u64>,
    dropped: Vec<String>,
}

fn summary(report: &Report) -> Summary {
    Summary {
        phase: report.phase.map(|phase| phase.name()),
        next_alarm: report.next_alarm.map(|due| due.0),
        dropped: report.dropped.clone(),
    }
}

/// Logs what a call of the loop did: each state change, the alert [`STUCK_ALERT`] of a run
/// escalated as stuck, the alert [`TRAIL_ALERT`] of a record of the audit trail not appended, and
/// the alert [`CONTEXT_ALERT`] of a tool output not stored. A row of the run index that a report
/// asks for again is no change, and logs nothing. The row is written apart, by the object.
fn log(report: &Report) {
    for phase in &report.phase_changes {
        console_log!("the run is now {}", phase.name());
    }
    if let Some(alert) = stuck_alert(report) {
        console_error!("{alert}");
    }
    for alert in trail_alerts(report) {
        console_error!("{alert}");
    }
    for alert in context_alerts(report) {
        console_error!("{alert}");
    }
    for line in crate_fetches(report.run_id.as_ref(), &report.crate_fetches) {
        console_log!("{line}");
    }
    for line in shadow_lines(report.run_id.as_ref(), &report.shadows) {
        console_log!("{line}");
    }
    for dropped in &report.dropped {
        console_log!("{dropped}");
    }
    for failure in &report.failures {
        console_error!(
            "attempt {} of command {} failed: {}",
            failure.attempt,
            failure.command,
            failure.message
        );
    }
}

impl RunObject {
    /// The client of the sandbox agent: starts the container with internet access off if it
    /// does not run, then waits for the agent.
    async fn sandbox(&self) -> core::result::Result<Sandbox, ClientError> {
        let container = self.state.container().ok_or_else(|| {
            ClientError::Container(
                "no container is configured for the run Durable Object".to_owned(),
            )
        })?;
        let started = container::ensure_started(&container)?;
        let client = SandboxClient::new(ContainerTransport::connect(&container)?);
        let health = client
            .wait_ready(READY_ATTEMPTS, || Delay::from(READY_DELAY))
            .await?;
        Ok(Sandbox {
            client,
            started,
            boot_id: health.boot_id,
        })
    }

    /// Fixed probes: the crate prefetch of a fixed lockfile and the crate directory, file write
    /// and read, a command, the Rust toolchain and the build of a fixture, the egress checks and
    /// the patch. No part of a probe comes from the request: `run` only names the run in the logs.
    async fn smoke(&self, run: Option<RunId>) -> core::result::Result<SmokeReport, ClientError> {
        let sandbox = self.sandbox().await?;
        let client = &sandbox.client;
        // As in a run: the repository, its lockfile among its files, is in the workspace before
        // the prefetch and the baseline.
        for (path, text) in SMOKE_FIXTURE {
            client
                .write(&WriteRequest {
                    path: path.to_owned(),
                    content: Content::text(text),
                })
                .await?;
        }
        let prefetch = self.smoke_prefetch(run.as_ref(), &sandbox.boot_id).await;
        let baseline = client.baseline().await?;
        let content = Content::text("written by the run Durable Object\n");
        let written = client
            .write(&WriteRequest {
                path: SMOKE_FILE.to_owned(),
                content: content.clone(),
            })
            .await?;
        let read = client
            .read(&ReadRequest {
                path: SMOKE_FILE.to_owned(),
                max_bytes: None,
            })
            .await?;
        // A new id per call: the same id would return the job of the previous call.
        let suffix = Date::now().as_millis();
        let command = run_job(
            client,
            job_id("smoke-command", suffix)?,
            &["sh", "-c", "id -un; pwd; ls -A"],
            PROBE_TIMEOUT_MS,
        )
        .await?;
        let rust = smoke_rust(client, suffix).await?;
        // After the build: the container must still be offline.
        let egress = run_job(
            client,
            job_id("smoke-egress", suffix)?,
            &[
                AGENT_BINARY,
                "probe-tcp",
                EGRESS_PROBE_ADDRESS,
                "--timeout-ms",
                "3000",
            ],
            PROBE_TIMEOUT_MS,
        )
        .await?;
        let egress_http = run_job(
            client,
            job_id("smoke-egress-http", suffix)?,
            &[
                AGENT_BINARY,
                "probe-http",
                EGRESS_HTTP_PROBE_ADDRESS,
                "--timeout-ms",
                "3000",
            ],
            PROBE_TIMEOUT_MS,
        )
        .await?;
        let patch = client.diff(&DiffRequest::default()).await?;
        let crates = run_job(
            client,
            job_id("smoke-crates", suffix)?,
            &["sh", "-c", SMOKE_CRATES_PROBE],
            PROBE_TIMEOUT_MS,
        )
        .await?;
        Ok(SmokeReport {
            container_started_now: sandbox.started,
            boot_id: sandbox.boot_id,
            prefetch,
            crates,
            baseline_tree: baseline.tree,
            written_path: written.path,
            read_back_matches: read.content == content,
            command,
            rust,
            egress_blocked: egress_blocked(&egress_http),
            egress_probe: egress,
            egress_http_probe: egress_http,
            patch: String::from_utf8_lossy(&patch).into_owned(),
        })
    }
}

impl RunObject {
    /// The crate prefetch of [`SMOKE_LOCKFILE`], through the ports of a run: crates.io, then the
    /// sandbox. A crate that the sandbox holds is skipped, as on a retry.
    async fn smoke_prefetch(&self, run: Option<&RunId>, boot_id: &str) -> SmokePrefetch {
        let sandbox = ContainerSandbox::new(&self.state);
        let settings = PrefetchSettings::default();
        let prefetch = Prefetch {
            registry: &StaticCrates,
            sandbox: &sandbox,
            clock: &WorkerClock,
            settings: &settings,
        };
        let deadline = Timestamp(Date::now().as_millis())
            .saturating_add(krixis_core::units::DurationMs(SMOKE_PREFETCH_MS));
        let mut fetches = Vec::new();
        let result = prefetch.run(boot_id, deadline, &mut fetches).await;
        for line in crate_fetches(run, &fetches) {
            console_log!("{line}");
        }
        let fetched = fetches
            .iter()
            .map(|fetch| {
                serde_json::json!({
                    "crate": fetch.name,
                    "version": fetch.version,
                    "outcome": fetch.outcome.name(),
                    "bytes": fetch.bytes,
                })
            })
            .collect();
        match result {
            Ok(done) => SmokePrefetch {
                done: Some(done),
                fetches: fetched,
                error: None,
            },
            Err(error) => SmokePrefetch {
                done: None,
                fetches: fetched,
                error: Some(error.to_string()),
            },
        }
    }
}

/// The run that a development route names, from [`RUN_HEADER`]: `None` when it is absent or not
/// a run id.
fn smoke_run(req: &Request) -> Option<RunId> {
    let header = req.headers().get(RUN_HEADER).ok().flatten()?;
    RunId::new(header).ok()
}

/// What the crate prefetch of the smoke probes did.
#[derive(Debug, Serialize)]
struct SmokePrefetch {
    /// The counts of the prefetch, when it succeeded.
    done: Option<Prefetched>,
    /// Each download: the crate, the version, the outcome and the size.
    fetches: Vec<serde_json::Value>,
    /// Why the prefetch failed.
    error: Option<String>,
}

/// A client of a ready agent.
struct Sandbox {
    client: SandboxClient<ContainerTransport>,
    started: bool,
    boot_id: String,
}

/// What the smoke probes found.
#[derive(Debug, Serialize)]
struct SmokeReport {
    container_started_now: bool,
    boot_id: String,
    /// The crate prefetch of [`SMOKE_LOCKFILE`].
    prefetch: SmokePrefetch,
    /// The probe of the crate directory: [`SMOKE_CRATES_PROBE`].
    crates: JobStatus,
    baseline_tree: String,
    written_path: String,
    read_back_matches: bool,
    command: JobStatus,
    /// The Rust toolchain and the fixture, before the egress probes.
    rust: SmokeRust,
    /// Whether the HTTP probe to a public address got no answer, as it must with internet access
    /// off.
    egress_blocked: bool,
    /// The TCP probe. Its connection may open with internet access off: see
    /// [`EGRESS_PROBE_ADDRESS`].
    egress_probe: JobStatus,
    /// The HTTP probe, which `egress_blocked` reads.
    egress_http_probe: JobStatus,
    patch: String,
}

/// What the Rust probes found (issue #82): the toolchain, then the fixture of [`SMOKE_FIXTURE`],
/// built and tested offline against the crate of the prefetch, and checked with rustfmt and Clippy,
/// which the format and lint hard gates of a Rust repository need.
#[derive(Debug, Serialize)]
struct SmokeRust {
    /// Whether each job below exited with 0.
    passed: bool,
    /// [`SMOKE_TOOLCHAIN_PROBE`].
    toolchain: JobStatus,
    /// [`CARGO_BUILD`].
    build: JobStatus,
    /// [`CARGO_TEST`].
    test: JobStatus,
    /// [`CARGO_FMT`].
    fmt: JobStatus,
    /// [`CARGO_CLIPPY`].
    clippy: JobStatus,
}

impl SmokeRust {
    /// The report of the five jobs, in their order.
    fn new(
        toolchain: JobStatus,
        build: JobStatus,
        test: JobStatus,
        fmt: JobStatus,
        clippy: JobStatus,
    ) -> Self {
        let passed = [&toolchain, &build, &test, &fmt, &clippy]
            .into_iter()
            .all(exited_with_zero);
        Self {
            passed,
            toolchain,
            build,
            test,
            fmt,
            clippy,
        }
    }
}

/// Runs the Rust probes, one job after the other: a job that fails does not stop the next one, so
/// that the report shows each of them.
async fn smoke_rust(
    client: &SandboxClient<ContainerTransport>,
    suffix: u64,
) -> core::result::Result<SmokeRust, ClientError> {
    let toolchain = run_job(
        client,
        job_id("smoke-rust-toolchain", suffix)?,
        &["sh", "-c", SMOKE_TOOLCHAIN_PROBE],
        PROBE_TIMEOUT_MS,
    )
    .await?;
    let build = run_job(
        client,
        job_id("smoke-cargo-build", suffix)?,
        &CARGO_BUILD,
        CARGO_TIMEOUT_MS,
    )
    .await?;
    let test = run_job(
        client,
        job_id("smoke-cargo-test", suffix)?,
        &CARGO_TEST,
        CARGO_TIMEOUT_MS,
    )
    .await?;
    let fmt = run_job(
        client,
        job_id("smoke-cargo-fmt", suffix)?,
        &CARGO_FMT,
        CARGO_TIMEOUT_MS,
    )
    .await?;
    let clippy = run_job(
        client,
        job_id("smoke-cargo-clippy", suffix)?,
        &CARGO_CLIPPY,
        CARGO_TIMEOUT_MS,
    )
    .await?;
    Ok(SmokeRust::new(toolchain, build, test, fmt, clippy))
}

fn job_id(prefix: &str, suffix: u64) -> core::result::Result<JobId, ClientError> {
    JobId::new(format!("{prefix}-{suffix}")).map_err(|err| ClientError::Container(err.to_string()))
}

/// How many times [`run_job`] asks for a job after its start: enough waits of [`JOB_WAIT_MS`] to
/// pass `timeout_ms`, and one more, in which the agent ends the job.
fn job_polls(timeout_ms: u64) -> u64 {
    timeout_ms.div_ceil(JOB_WAIT_MS).saturating_add(1)
}

/// Starts a job that may run `timeout_ms`, then polls it until it ends. The run's state machine
/// polls across alarms instead: the smoke probes are short.
async fn run_job(
    client: &SandboxClient<ContainerTransport>,
    job_id: JobId,
    argv: &[&str],
    timeout_ms: u64,
) -> core::result::Result<JobStatus, ClientError> {
    let request = ExecRequest {
        job_id,
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        timeout_ms,
        stdout_limit: None,
        stderr_limit: None,
        wait_ms: JOB_WAIT_MS,
    };
    let mut status = client.exec(&request).await?;
    for _ in 0..job_polls(timeout_ms) {
        if status.is_finished() {
            break;
        }
        status = client.job(&request.job_id, JOB_WAIT_MS).await?;
    }
    Ok(status)
}

/// Whether a job exited with 0. A job that runs still, ended on a signal, a timeout or a kill, or
/// failed to start, did not.
fn exited_with_zero(status: &JobStatus) -> bool {
    matches!(
        &status.state,
        JobState::Finished {
            end: JobEnd::Exited { code: 0 },
            ..
        }
    )
}

/// Whether an egress probe ended with [`PROBE_UNREACHED`]: its address did not answer. Any
/// other end is not a blocked egress: a probe that reached its address, a command line that did
/// not parse, a probe that could not run, a timeout or a signal.
fn egress_blocked(probe: &JobStatus) -> bool {
    matches!(
        &probe.state,
        JobState::Finished {
            end: JobEnd::Exited { code },
            ..
        } if *code == i32::from(PROBE_UNREACHED)
    )
}

#[cfg(test)]
mod tests {
    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, EscalationReason, Phase};
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Output as ProcessOutput};

    use krixis_core::gate::Gate;
    use krixis_core::units::{Cost, Timestamp};
    use krixis_decider::SystemOneModel;
    use krixis_orchestrator::lockfile::{self, LockedCrate, Source};
    use krixis_orchestrator::prefetch::{CRATES_IO_HOST, CrateFetch, FetchOutcome, LOCKFILE};
    use krixis_orchestrator::shadow::{ShadowCall, ShadowOutcome};
    use krixis_orchestrator::{IndexError, IndexRow, Report, Rubrics, Unstored};
    use krixis_sandbox_client::protocol::{
        Content, JobEnd, JobId, JobState, JobStatus, Output, PROBE_REACHED, PROBE_UNREACHED,
    };
    use similar_asserts::assert_eq;

    use super::{
        CARGO_BUILD, CARGO_TEST, JOB_WAIT_MS, SMOKE_FIXTURE, SMOKE_LOCKFILE, SMOKE_MANIFEST,
        SMOKE_TOOLCHAIN_PROBE, SmokeRust, context_alerts, crate_fetches, egress_blocked,
        exited_with_zero, index_failure, job_polls, run_settings, shadow_lines, stuck_alert,
        trail_alerts,
    };

    /// The configuration of the local runner, whose `settings` are settings of the loop.
    const LOCAL_CONFIG: &str = include_str!("../../krixis/tests/fixtures/local/config.json");
    /// The image of the sandbox, whose toolchain the Rust probes check.
    const DOCKERFILE: &str = include_str!("../../krixis-sandbox-agent/Dockerfile");
    /// The version of the Rust toolchain of the image (issue #82).
    const RUST_VERSION: &str = "1.100.1";
    /// The directory of the Rust toolchain of the image.
    const RUST_TOOLCHAIN_DIR: &str = "/usr/local/rust";
    /// A stand-in for the library of `itoa` 1.0.19, with the one function that the fixture calls:
    /// the tests reach no registry.
    const ITOA_STAND_IN: &str = r"pub struct Buffer(String);

impl Buffer {
    pub fn new() -> Self {
        Buffer(String::new())
    }

    pub fn format(&mut self, value: u64) -> &str {
        self.0 = value.to_string();
        &self.0
    }
}
";

    /// The settings of the local runner as JSON text, with `decider`, and with its `rubrics` when
    /// `rubrics` is true.
    fn settings_text(rubrics: bool) -> String {
        let mut config: serde_json::Value =
            serde_json::from_str(LOCAL_CONFIG).expect("the local configuration should be JSON");
        let settings = config["settings"]
            .as_object_mut()
            .expect("the local configuration should have settings");
        if !rubrics {
            settings.remove("rubrics");
        }
        settings.insert(
            "decider".to_owned(),
            serde_json::json!({"model": "claude-opus-5-5", "max_tokens": 16_000, "effort": "low"}),
        );
        config["settings"].to_string()
    }

    #[test]
    fn the_settings_of_a_run_take_the_compiled_rubrics_and_the_decider() {
        let settings = run_settings(&settings_text(false)).expect("the settings should load");

        assert_eq!(
            settings.rubrics,
            Rubrics::compiled().expect("the compiled rubrics should load")
        );
        assert_eq!(
            settings.decider.map(|decider| decider.model),
            Some("claude-opus-5-5".to_owned())
        );
    }

    #[test]
    fn the_settings_of_a_run_name_the_shadow_decider_of_each_gate() {
        let mut settings: serde_json::Value =
            serde_json::from_str(&settings_text(false)).expect("the settings should be JSON");
        settings["deciders"] = serde_json::json!({
            "triage": {"shadow": {"model": "clef-flash", "estimate": 1_000}},
            "pr_review": {"decides": "fallback", "shadow": {"model": "clef", "estimate": 14_000}},
        });

        let settings = run_settings(&settings.to_string()).expect("the settings should load");

        assert_eq!(
            [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview].map(|gate| settings
                .deciders
                .of(gate)
                .shadow
                .map(|shadow| shadow.model)),
            [
                Some(SystemOneModel::ClefFlash),
                None,
                None,
                Some(SystemOneModel::Clef)
            ]
        );
        assert_eq!(settings.deciders.shadow_estimate(), Cost(14_000));
    }

    #[test]
    fn settings_that_let_clef_decide_a_gate_are_refused() {
        let mut settings: serde_json::Value =
            serde_json::from_str(&settings_text(false)).expect("the settings should be JSON");
        settings["deciders"] = serde_json::json!({"plan": {"decides": "clef"}});

        let error =
            run_settings(&settings.to_string()).expect_err("the settings should be refused");

        assert!(
            error.contains("Clef stays a candidate until issue #50 calibrates it"),
            "{error}"
        );
    }

    #[test]
    fn a_shadow_line_names_the_call_and_no_byte_of_the_context() {
        let run = RunId::new("krixis-abc").expect("the run id should be valid");
        let calls = [
            ShadowCall {
                gate: Gate::Triage,
                seq: 1,
                model: SystemOneModel::ClefFlash,
                charged: Cost(1_000),
                outcome: ShadowOutcome::Stored {
                    key: "runs/krixis-abc/shadow/1-triage.json".to_owned(),
                    model_version: "clef-flash".to_owned(),
                },
            },
            ShadowCall {
                gate: Gate::Plan,
                seq: 2,
                model: SystemOneModel::Clef,
                charged: Cost(14_000),
                outcome: ShadowOutcome::Failed(
                    "the Workers AI binding failed with error 3040".to_owned(),
                ),
            },
        ];

        let lines = shadow_lines(Some(&run), &calls);

        assert_eq!(
            lines,
            [
                serde_json::json!({
                    "krixis": "krixis.decider.shadow", "run": "krixis-abc", "gate": "triage",
                    "seq": 1, "model": "@cf/cloudflare/clef-flash", "outcome": "stored",
                    "charged": 1_000, "key": "runs/krixis-abc/shadow/1-triage.json",
                    "model_version": "clef-flash"
                }),
                serde_json::json!({
                    "krixis": "krixis.decider.shadow", "run": "krixis-abc", "gate": "plan",
                    "seq": 2, "model": "@cf/cloudflare/clef", "outcome": "failed",
                    "charged": 14_000, "error": "the Workers AI binding failed with error 3040"
                }),
            ]
        );
    }

    #[test]
    fn settings_that_carry_their_own_rubrics_are_refused() {
        let error = run_settings(&settings_text(true)).expect_err("the settings should be refused");

        assert!(
            error.starts_with("KRIXIS_RUN_SETTINGS sets `rubrics`"),
            "the error should name the key: {error}"
        );
    }

    fn probe(state: JobState) -> JobStatus {
        JobStatus {
            job_id: JobId::new("smoke-egress-http-1").expect("should be a valid job id"),
            boot_id: "boot-1".to_owned(),
            elapsed_ms: 3_000,
            state,
        }
    }

    fn ended(end: JobEnd) -> JobState {
        let empty = Output {
            content: Content::text(""),
            truncated: false,
            total_bytes: 0,
        };
        JobState::Finished {
            end,
            stdout: empty.clone(),
            stderr: empty,
        }
    }

    #[test]
    fn only_a_probe_that_got_no_answer_counts_as_a_blocked_egress() {
        let blocked = probe(ended(JobEnd::Exited {
            code: i32::from(PROBE_UNREACHED),
        }));

        assert!(egress_blocked(&blocked), "exit code 1 means no answer");
    }

    fn exited(code: i32) -> JobStatus {
        probe(ended(JobEnd::Exited { code }))
    }

    #[test]
    fn the_rust_probes_pass_when_each_job_exited_with_0() {
        let rust = SmokeRust::new(exited(0), exited(0), exited(0), exited(0), exited(0));

        assert!(rust.passed);
    }

    #[test]
    fn one_rust_probe_that_did_not_exit_with_0_fails_the_rust_probes() {
        let failures = [
            ended(JobEnd::Exited { code: 101 }),
            ended(JobEnd::Signaled { signal: 11 }),
            ended(JobEnd::TimedOut),
            JobState::Running,
        ];

        for failure in failures {
            for position in 0..5 {
                let mut jobs = [exited(0), exited(0), exited(0), exited(0), exited(0)];
                jobs[position] = probe(failure.clone());
                let [toolchain, build, test, fmt, clippy] = jobs;

                let rust = SmokeRust::new(toolchain, build, test, fmt, clippy);

                assert!(!rust.passed, "should fail on {failure:?} at {position}");
            }
        }
        assert!(!exited_with_zero(&exited(1)));
    }

    #[test]
    fn a_job_gets_enough_polls_to_pass_its_timeout() {
        for timeout_ms in [1, 3_000, 30_000, 30_001, 300_000] {
            let waited = job_polls(timeout_ms) * JOB_WAIT_MS;

            assert!(
                waited > timeout_ms,
                "{waited} ms of polls should pass a timeout of {timeout_ms} ms"
            );
        }
        assert_eq!(job_polls(30_000), 4);
    }

    #[test]
    fn the_lockfile_of_the_fixture_fetches_only_the_crate_of_its_manifest() {
        let parsed = lockfile::parse(SMOKE_LOCKFILE).expect("should parse");

        let crates = parsed
            .crates()
            .expect("should list crates of crates.io only");

        assert_eq!(
            crates,
            Vec::from([LockedCrate {
                name: "itoa".to_owned(),
                version: "1.0.19".to_owned(),
                checksum: "3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4"
                    .to_owned(),
            }])
        );
        assert!(
            SMOKE_MANIFEST.contains("itoa = \"=1.0.19\"\n"),
            "the manifest should require the locked version"
        );
        assert!(
            parsed
                .packages
                .iter()
                .any(|package| package.name == "krixis-smoke" && package.source == Source::Local),
            "the fixture should be in its lockfile, with no source"
        );
        assert!(
            SMOKE_FIXTURE.contains(&(LOCKFILE, SMOKE_LOCKFILE)),
            "the prefetch reads the lockfile at the root of the workspace"
        );
    }

    #[test]
    fn the_image_installs_the_toolchain_that_the_probes_check_and_root_owns_it() {
        for component in ["rustc", "cargo", "rust-std", "rustfmt", "clippy"] {
            let archive = format!(
                "https://static.rust-lang.org/dist/{component}-{RUST_VERSION}-x86_64-unknown-linux-gnu.tar.gz"
            );
            assert!(
                DOCKERFILE.contains(&archive),
                "the Dockerfile should fetch {archive}"
            );
        }
        for expected in [
            format!("--prefix={RUST_TOOLCHAIN_DIR} "),
            format!(
                "COPY --from=rust --chown=root:root {RUST_TOOLCHAIN_DIR} {RUST_TOOLCHAIN_DIR}\n"
            ),
            format!("find {RUST_TOOLCHAIN_DIR} ! -type l"),
        ] {
            assert!(
                DOCKERFILE.contains(&expected),
                "the Dockerfile should hold {expected:?}"
            );
        }
        assert!(
            SMOKE_TOOLCHAIN_PROBE.contains(&format!("find {RUST_TOOLCHAIN_DIR} ! -type l")),
            "the probe should check the directory that the image installs"
        );
    }

    #[test]
    fn the_path_of_the_jobs_finds_the_toolchain_first_and_the_cargo_home_last() {
        let env: HashMap<&str, &str> = DOCKERFILE
            .lines()
            .filter_map(|line| line.strip_prefix("ENV "))
            .flat_map(|vars| vars.split(' '))
            .filter_map(|var| var.split_once('='))
            .collect();
        let path: Vec<&str> = env
            .get("PATH")
            .expect("the image should set PATH")
            .split(':')
            .collect();
        let cargo_home = env
            .get("CARGO_HOME")
            .expect("the image should set CARGO_HOME");

        assert_eq!(
            path.first(),
            Some(&format!("{RUST_TOOLCHAIN_DIR}/bin").as_str())
        );
        // Cargo looks for its subcommands in this directory before PATH, unless PATH lists it.
        assert_eq!(path.last(), Some(&format!("{cargo_home}/bin").as_str()));
    }

    /// Runs Cargo as `cargo test` runs it, isolated from the environment of the developer: its
    /// own Cargo home and target directory, no flag that the outer build set, and plain output.
    fn cargo(directory: &Path, cargo_home: &Path, target: &Path, args: &[&str]) -> ProcessOutput {
        let program = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        Command::new(program)
            .args(args)
            .current_dir(directory)
            .env("CARGO_HOME", cargo_home)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_NET_OFFLINE")
            .env_remove("CARGO_REGISTRIES_CRATES_IO_PROTOCOL")
            .output()
            .expect("should run cargo")
    }

    #[test]
    fn the_fixture_builds_and_tests_offline_and_locked_against_a_directory_source() {
        let root = tempfile::tempdir().expect("should create a directory");
        let project = root.path().join("project");
        for (path, text) in SMOKE_FIXTURE {
            let file = project.join(path);
            fs::create_dir_all(file.parent().expect("should have a parent"))
                .expect("should create the directory");
            fs::write(&file, text).expect("should write the fixture");
        }
        // The crate directory as the agent writes it: `<name>-<version>`, with the checksum of the
        // lockfile in `.cargo-checksum.json`.
        let locked = lockfile::parse(SMOKE_LOCKFILE)
            .and_then(|parsed| parsed.crates())
            .expect("should list the crates");
        let crates = root.path().join("crates");
        for locked in &locked {
            let directory = crates.join(locked.directory());
            fs::create_dir_all(directory.join("src")).expect("should create the crate");
            fs::write(
                directory.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{}\"\nversion = \"{}\"\nedition = \"2021\"\n",
                    locked.name, locked.version
                ),
            )
            .expect("should write the manifest");
            fs::write(directory.join("src/lib.rs"), ITOA_STAND_IN).expect("should write the code");
            fs::write(
                directory.join(".cargo-checksum.json"),
                format!(r#"{{"files":{{}},"package":"{}"}}"#, locked.checksum),
            )
            .expect("should write the checksum");
        }
        let cargo_home = root.path().join("cargo-home");
        fs::create_dir_all(&cargo_home).expect("should create the Cargo home");
        fs::write(
            cargo_home.join("config.toml"),
            format!(
                "[source.crates-io]\nreplace-with = \"krixis-crates\"\n\n\
                 [source.krixis-crates]\ndirectory = \"{}\"\n\n[net]\noffline = true\n",
                crates.display()
            ),
        )
        .expect("should write the Cargo configuration");
        let target = root.path().join("target");

        let runs: Vec<(String, ProcessOutput)> = [&CARGO_BUILD[1..], &CARGO_TEST[1..]]
            .into_iter()
            .map(|args| (args.join(" "), cargo(&project, &cargo_home, &target, args)))
            .collect();

        for (args, output) in &runs {
            assert!(
                output.status.success(),
                "cargo {args} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let tests = String::from_utf8_lossy(&runs[1].1.stdout);
        assert!(
            tests.contains("test tests::formats_with_the_prefetched_crate ... ok"),
            "the test of the fixture should run: {tests}"
        );
        assert_eq!(
            fs::read_to_string(project.join(LOCKFILE)).expect("should read the lockfile"),
            SMOKE_LOCKFILE,
            "--locked leaves the lockfile as it is"
        );
    }

    #[test]
    fn any_other_end_of_the_probe_is_not_a_blocked_egress() {
        let others = [
            // The address answered.
            ended(JobEnd::Exited {
                code: i32::from(PROBE_REACHED),
            }),
            // The command line did not parse.
            ended(JobEnd::Exited { code: 2 }),
            // The binary could not run, or was not found.
            ended(JobEnd::Exited { code: 126 }),
            ended(JobEnd::Exited { code: 127 }),
            ended(JobEnd::Signaled { signal: 9 }),
            ended(JobEnd::TimedOut),
            ended(JobEnd::Killed),
            ended(JobEnd::Failed {
                message: "lost".to_owned(),
            }),
            JobState::Running,
        ];

        for state in others {
            let status = probe(state);

            assert!(!egress_blocked(&status), "should not count {status:?}");
        }
    }

    fn row(phase: Phase, revision: u64) -> IndexRow {
        IndexRow {
            run_id: RunId::new("krixis-a").expect("should be a valid run id"),
            repository: Some("mechanema/krixis".to_owned()),
            issue: Some(74),
            state: phase.name().to_owned(),
            phase,
            changed_at: Timestamp(1_000),
            cost: Cost(10),
            revision,
        }
    }

    #[test]
    fn a_row_that_the_index_refuses_logs_one_json_line_with_the_run_and_the_revision() {
        let row = row(Phase::Active(ActivePhase::Coding), 4);

        let line = index_failure(&row, &IndexError("D1_ERROR: no such table".to_owned()));

        assert_eq!(line["krixis"], "run_index");
        assert_eq!(line["run"], "krixis-a");
        assert_eq!(line["state"], "Coding");
        assert_eq!(line["revision"], 4);
        assert_eq!(
            line["error"],
            "the run index failed: D1_ERROR: no such table"
        );
        assert!(
            line.get("alert").is_none(),
            "a derived view raises no alert"
        );
        assert!(!line.to_string().contains('\n'), "one line");
    }

    #[test]
    fn a_call_that_escalates_the_run_as_stuck_logs_the_alert() {
        let stuck = Phase::Escalated(EscalationReason::Stuck);
        let report = Report {
            run_id: RunId::new("krixis-a").ok(),
            phase_changes: Vec::from([stuck]),
            index_rows: Vec::from([row(stuck, 7)]),
            ..Report::default()
        };
        let budget = Phase::Escalated(EscalationReason::Budget);
        let other = Report {
            phase_changes: Vec::from([budget]),
            index_rows: Vec::from([row(budget, 7)]),
            ..Report::default()
        };

        let alert = stuck_alert(&report).expect("should alert for a run escalated as stuck");

        assert_eq!(alert["alert"], "krixis.run.stuck");
        assert_eq!(alert["run"], "krixis-a");
        assert_eq!(stuck_alert(&other), None);
    }

    #[test]
    fn a_row_written_again_for_a_run_already_stuck_raises_no_second_alert() {
        // A report of the detector on a run escalated as stuck, whose row the index lost: the row
        // is written again, and the state does not change.
        let report = Report {
            run_id: RunId::new("krixis-a").ok(),
            index_rows: Vec::from([row(Phase::Escalated(EscalationReason::Stuck), 7)]),
            ..Report::default()
        };

        assert_eq!(stuck_alert(&report), None);
    }

    #[test]
    fn a_record_of_the_trail_not_appended_logs_one_alert_line() {
        let report = Report {
            run_id: RunId::new("krixis-a").ok(),
            trail_errors: Vec::from(["the audit trail failed: R2 is down".to_owned()]),
            ..Report::default()
        };

        let alerts = trail_alerts(&report);

        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["alert"], "krixis.audit_trail.unwritten");
        assert_eq!(alerts[0]["run"], "krixis-a");
        assert!(!alerts[0].to_string().contains('\n'), "one line");
        assert!(trail_alerts(&Report::default()).is_empty());
    }

    #[test]
    fn a_tool_output_not_stored_logs_one_alert_line_with_its_key_and_size() {
        let report = Report {
            run_id: RunId::new("krixis-a").ok(),
            unstored: Vec::from([Unstored {
                key: "runs/krixis-a/context/output-12.txt".to_owned(),
                bytes: 20_000,
                error: "cannot write runs/krixis-a/context/output-12.txt: R2 is down".to_owned(),
            }]),
            ..Report::default()
        };

        let alerts = context_alerts(&report);

        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["alert"], "krixis.context.unstored");
        assert_eq!(alerts[0]["run"], "krixis-a");
        assert_eq!(alerts[0]["key"], "runs/krixis-a/context/output-12.txt");
        assert_eq!(alerts[0]["bytes"], 20_000);
        assert!(!alerts[0].to_string().contains('\n'), "one line");
        assert!(context_alerts(&Report::default()).is_empty());
    }

    #[test]
    fn each_download_of_a_crate_logs_one_line_with_the_run_and_no_body() {
        let run = RunId::new("krixis-a").expect("should be a valid run id");
        let fetches = [
            CrateFetch {
                host: CRATES_IO_HOST,
                name: "itoa".to_owned(),
                version: "1.0.19".to_owned(),
                outcome: FetchOutcome::Installed,
                bytes: 15_000,
            },
            CrateFetch {
                host: CRATES_IO_HOST,
                name: "ryu".to_owned(),
                version: "1.0.23".to_owned(),
                outcome: FetchOutcome::Status(404),
                bytes: 0,
            },
        ];

        let lines = crate_fetches(Some(&run), &fetches);

        assert_eq!(
            lines[0],
            serde_json::json!({
                "krixis": "crate_fetch",
                "run": "krixis-a",
                "host": "static.crates.io",
                "crate": "itoa",
                "version": "1.0.19",
                "outcome": "installed",
                "status": null,
                "bytes": 15_000,
            })
        );
        assert_eq!(lines[1]["outcome"], "http_status");
        assert_eq!(lines[1]["status"], 404);
        assert!(!lines[0].to_string().contains('\n'), "one line");
        assert!(crate_fetches(None, &[]).is_empty());
    }
}
