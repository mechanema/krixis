// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The entry point of the Cloudflare Worker. The module is only compiled for WebAssembly.
//!
//! The Worker turns its request into an `http` request for the axum router, and the answer of the router back into a
//! Worker response. It does not use the `http` feature of `worker`, which would make that conversion: the feature is
//! not additive. It changes the return type of `Fetcher::fetch_request` for every crate of the same build, and
//! `make wasm-check` builds every Wasm crate of the workspace together, krixis-sandbox-client included.

use axum::body::Body;
use axum::http::Request;
use tower_service::Service;

/// Hands each request to the router of the site. The Worker has no binding: no storage, no secret, no variable.
///
/// The site only answers `GET` and `HEAD`, so the body of the request is not read: the router gets an empty one.
#[worker::event(fetch)]
async fn fetch(
    request: worker::Request,
    _env: worker::Env,
    _ctx: worker::Context,
) -> worker::Result<worker::Response> {
    // The URL as the runtime serialized it. `Request::url` would parse it again with the `url` crate, whose IDNA tables
    // weigh about 200 KB in the Wasm module.
    let mut builder = Request::builder()
        .method(request.method().as_ref())
        .uri(request.inner().url());
    for (name, value) in request.headers() {
        builder = builder.header(name, value);
    }
    let request = builder.body(Body::empty()).map_err(rust_error)?;

    // The router never fails: its error type is `Infallible`, and an unknown address is a 404 answer.
    let Ok(response) = crate::router().call(request).await;
    let (parts, body) = response.into_parts();
    // The pages, the style sheet and the font are in the binary: the largest answer is the font, 57,176 bytes.
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .map_err(rust_error)?;

    let headers = worker::Headers::new();
    for (name, value) in &parts.headers {
        headers.append(name.as_str(), value.to_str().map_err(rust_error)?)?;
    }
    Ok(worker::Response::from_bytes(body.to_vec())?
        .with_status(parts.status.as_u16())
        .with_headers(headers))
}

/// Turns an error of the conversion into a Worker error, which the runtime answers with a 500.
fn rust_error(error: impl std::fmt::Display) -> worker::Error {
    worker::Error::RustError(error.to_string())
}
