// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Queue consumer and run Durable Object of Krixis.
//!
//! The run Durable Object runs the loop of `krixis-orchestrator`: see [`run`]. It is not a public
//! endpoint: events reach it from the queue consumer of [`intake`] (issue #20), which turns each
//! message of `krixis-ingress` into the start of a run, posted to the Durable Object named by its
//! run id, and acknowledges or retries each message on its own. The `fetch` handler serves two
//! development routes, and only when the `KRIXIS_DEV_ROUTES` variable is `enabled`, as in the local
//! `wrangler.jsonc`:
//!
//! ```text
//! POST /dev/runs/<run_id>/sandbox/smoke
//! POST /dev/runs/<run_id>/events
//! ```
//!
//! The first runs the fixed smoke probes of the sandbox in the run Durable Object named
//! `<run_id>`. The second hands its body, one event delivery, to that object, as the queue consumer
//! will. Every other request gets a 404.
//!
//! [`github`] is the GitHub port of the run: the client of the factory's GitHub App, with its JWT
//! signed by Web Crypto (issue #15), behind the check point of issue #14. The daily write cap of
//! each managed repository lives in a Durable Object of its own, `WriteCapObject` (see `cap.rs`):
//! the run's Durable Object reaches it through the `WRITE_CAP` binding.
//!
//! The global kill switch is one key of a Workers KV namespace that `krixis-ingress` binds too
//! (`switch.rs`, issue #16). The `scheduled` handler runs the cron jobs of issue #16: the stuck-run
//! detector (`cron.rs`) and the write audit job (`audit.rs`).
//!
//! The run index is a D1 database that only this Worker binds, `RUN_INDEX` (`index.rs`, issue
//! #74): the run's Durable Object writes the row of each run on each state change, and the
//! stuck-run detector reads it. Its schema is the SQL migrations of `migrations/`.
//!
//! Target: Wasm (`wasm32-unknown-unknown`).

pub mod audit;
mod cap;
pub mod cron;
pub mod github;
pub mod index;
pub mod intake;
mod ports;
mod run;
mod shadow;
mod storage;
mod switch;

use krixis_core::units::Timestamp;
use worker::js_sys::Uint8Array;
use worker::{
    Context, Env, Headers, MessageBatch, Method, Request, RequestInit, Response, Result,
    ScheduleContext, ScheduledEvent, event,
};

/// The binding of the run Durable Object namespace.
const RUN_BINDING: &str = "RUN";
/// The variable that turns the development routes on.
const DEV_ROUTES_VAR: &str = "KRIXIS_DEV_ROUTES";

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let dev_routes = env
        .var(DEV_ROUTES_VAR)
        .is_ok_and(|value| value.to_string() == "enabled");
    if !dev_routes || req.method() != Method::Post {
        return Response::error("Not Found", 404);
    }
    let path = req.path();
    let Some((run_id, object_path)) = dev_route(&path) else {
        return Response::error("Not Found", 404);
    };
    let stub = env
        .durable_object(RUN_BINDING)?
        .id_from_name(run_id)?
        .get_stub()?;
    let body = req.bytes().await?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    // The run id is checked by `dev_route`: the object names it in its logs.
    let headers = Headers::new();
    headers.set(run::RUN_HEADER, run_id)?;
    init.with_headers(headers);
    if !body.is_empty() {
        init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
    }
    let url = format!("https://run{object_path}");
    stub.fetch_with_request(Request::new_with_init(&url, &init)?)
        .await
}

/// The consumer of the intake queue. The batch is read as raw messages, one by one: the type
/// parameter is never used to decode it, so a malformed message cannot fail the batch.
#[event(queue)]
async fn queue(batch: MessageBatch<String>, env: Env, _ctx: Context) -> Result<()> {
    intake::consume(&batch, &env).await;
    // Every message is acknowledged or retried on its own: the batch never fails as a whole.
    Ok(())
}

/// The cron jobs (issue #16): the stuck-run detector and the write audit job, told apart by the
/// cron that fired (see `cron.rs`).
#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    // The scheduled time, in milliseconds since the epoch: a whole, positive number.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a scheduled time is a whole number of milliseconds since 1970, far below 2^53"
    )]
    let now = Timestamp(event.schedule() as u64);
    cron::run(&event.cron(), now, &env).await;
}

/// The run id and the path on its Durable Object of a development route:
/// `/dev/runs/<run_id>/sandbox/smoke` or `/dev/runs/<run_id>/events`. The run id holds 1 to 64
/// ASCII letters, digits, `-` or `_`.
fn dev_route(path: &str) -> Option<(&str, &'static str)> {
    let rest = path.strip_prefix("/dev/runs/")?;
    let (run_id, object_path) = if let Some(run_id) = rest.strip_suffix("/sandbox/smoke") {
        (run_id, run::SMOKE_PATH)
    } else {
        (rest.strip_suffix("/events")?, run::EVENTS_PATH)
    };
    let valid = !run_id.is_empty()
        && run_id.len() <= 64
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some((run_id, object_path))
}

#[cfg(test)]
mod tests {
    use super::dev_route;

    #[test]
    fn dev_routes_take_a_plain_run_id() {
        assert_eq!(
            dev_route("/dev/runs/run-1/sandbox/smoke"),
            Some(("run-1", "/sandbox/smoke"))
        );
        assert_eq!(
            dev_route("/dev/runs/krixis-1/events"),
            Some(("krixis-1", "/events"))
        );
        for path in [
            "/dev/runs//sandbox/smoke",
            "/dev/runs/a/b/sandbox/smoke",
            "/dev/runs/../sandbox/smoke",
            "/runs/run-1/sandbox/smoke",
            "/dev/runs/run-1/sandbox/exec",
            "/dev/runs//events",
            "/dev/runs/a/b/events",
        ] {
            assert_eq!(dev_route(path), None, "should refuse {path}");
        }
    }
}
