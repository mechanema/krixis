// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The website of Krixis: one page that explains the factory, from the labelled issue to the pull request.
//!
//! The same [`router`] serves two targets: the local server of `src/main.rs`, and the Cloudflare Worker, compiled to
//! WebAssembly, whose `fetch` entry point is in `src/worker.rs`. The pages are compiled into the binary from
//! `templates/`, and the style sheet, the favicon and the font are embedded: the site reads no storage and calls no
//! other service.
mod assets;
mod pages;
mod security;
#[cfg(target_arch = "wasm32")]
mod worker;

#[cfg(test)]
mod router_tests;

use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::{Router, routing::get};

/// `Cache-Control` of the pages and the style sheet. They share one short lifetime, so a new deployment shows within
/// five minutes.
pub(crate) const CACHE_SITE: &str = "public, max-age=300";

/// `Cache-Control` of the favicon, which changes with the logo only.
pub(crate) const CACHE_DAY: &str = "public, max-age=86400";

/// `Cache-Control` of a file whose address holds its version, the font: a new version has a new address, so a browser
/// may keep the file a year without asking again.
pub(crate) const CACHE_YEAR: &str = "public, max-age=31536000, immutable";

/// `Cache-Control` of every answer that sets none: unknown addresses and errors.
pub(crate) const CACHE_NONE: &str = "no-store";

/// The routes of the site. An unknown address gets the page of [`pages::not_found`], with status 404.
///
/// Every answer, the 404 page included, carries the security headers of [`security::security_headers`], and
/// `Cache-Control: no-store` unless its route sets another value.
pub fn router() -> Router {
    Router::new()
        .route("/", get(pages::home))
        .route("/style.css", get(assets::style))
        .route("/favicon.svg", get(assets::favicon))
        .route("/fonts/{file}", get(assets::font))
        .fallback(pages::not_found)
        .layer(axum::middleware::map_response(no_store_by_default))
        .layer(axum::middleware::map_response(security::security_headers))
}

/// Sets `Cache-Control: no-store` on an answer that has no `Cache-Control` header.
async fn no_store_by_default(mut response: Response) -> Response {
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static(CACHE_NONE));
    response
}
