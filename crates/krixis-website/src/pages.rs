// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The pages of the site, compiled from `templates/` by askama: the home page and the page of an unknown address.
use crate::{CACHE_NONE, CACHE_SITE};
use askama::Template;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

/// The description of the site, the first sentence of docs/specification.md.
const DESCRIPTION: &str = "Krixis is an agentic software factory in Rust on Cloudflare that turns an intent into a verified pull request.";

/// The home page: what Krixis does, how a run works, its principles, its architecture and where it stands.
#[derive(Template)]
#[template(path = "index.html")]
struct Home {
    /// The `<title>` of the page, and its Open Graph title.
    title: &'static str,
    /// The meta description of the page, and its Open Graph description.
    description: &'static str,
}

/// The page of an address the site does not know.
#[derive(Template)]
#[template(path = "not_found.html")]
struct NotFound {
    /// The `<title>` of the page, and its Open Graph title.
    title: &'static str,
    /// The meta description of the page, and its Open Graph description.
    description: &'static str,
}

/// Renders `page` as an HTML answer with `status` and `cache_control`.
///
/// A template that fails to render gives an empty 500 answer: the templates hold no value from a request, so a failure
/// is a bug that the tests of `router_tests.rs` catch first.
fn render(page: &impl Template, status: StatusCode, cache_control: &'static str) -> Response {
    match page.render() {
        Ok(html) => (status, [(header::CACHE_CONTROL, cache_control)], Html(html)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `GET /`: the home page.
pub(crate) async fn home() -> Response {
    let page = Home {
        title: "Krixis: issues in, verified pull requests out",
        description: DESCRIPTION,
    };
    render(&page, StatusCode::OK, CACHE_SITE)
}

/// Any address without a route: the 404 page, never stored.
pub(crate) async fn not_found() -> Response {
    let page = NotFound {
        title: "Page not found | Krixis",
        description: "This address is not part of the Krixis website.",
    };
    render(&page, StatusCode::NOT_FOUND, CACHE_NONE)
}
