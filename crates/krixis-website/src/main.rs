// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The local server of the Krixis website, on <http://127.0.0.1:4321>. On Cloudflare, the same router runs in a
//! Worker: see `src/worker.rs`.

/// The address of the local server.
#[cfg(not(target_arch = "wasm32"))]
const ADDRESS: &str = "127.0.0.1:4321";

/// Serves the router of the site on [`ADDRESS`] until the process stops.
#[cfg(not(target_arch = "wasm32"))]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(ADDRESS).await?;
    println!("Krixis website on http://{ADDRESS}");
    axum::serve(listener, krixis_website::router()).await
}

/// The Worker has no `main`: its entry point is `fetch`, in the library. This one only lets `cargo check --target
/// wasm32-unknown-unknown` build the binary target.
#[cfg(target_arch = "wasm32")]
fn main() {}
