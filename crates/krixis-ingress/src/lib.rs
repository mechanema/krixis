// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Ingress Worker of Krixis (ADR-0003, issue #20).
//!
//! It serves one route, `POST /github/webhook`, and handles each GitHub delivery in the order of
//! "Triggers and Authorization" ([`handler`]): the signature of the raw body ([`signature`]), the
//! kill switch, the event ([`event`]), the managed repository and the factory ([`settings`]), the
//! sender ([`authorize`], through the role lookup App of [`github`]), then the normalized intent
//! ([`intake`], named by the run id of [`run_id`]), enqueued on the intake queue. It answers GitHub
//! at once: the queue consumer of `krixis-worker` starts the run.
//!
//! An error at any step denies, and nothing is enqueued. Every module but `host` is pure, behind
//! small ports, and tested natively; `host` binds them to the Workers runtime.
//!
//! Target: Wasm (`wasm32-unknown-unknown`).

pub mod authorize;
pub mod event;
pub mod github;
pub mod handler;
mod host;
pub mod intake;
pub mod names;
pub mod run_id;
pub mod settings;
pub mod signature;

use worker::{Context, Env, Request, Response, Result, event};

#[event(fetch)]
async fn fetch(request: Request, env: Env, _ctx: Context) -> Result<Response> {
    host::fetch(request, &env).await
}
