// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The HTTP exchange with the agent, behind a trait.
//!
//! In a Worker, [`crate::container::ContainerTransport`] sends the request to the container port
//! of the run's Durable Object. Tests and the local mode use other transports.

use core::future::Future;

/// The HTTP methods of the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `DELETE`.
    Delete,
}

/// A request to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// The method.
    pub method: Method,
    /// The path and the query, such as `/v1/jobs/j1?wait_ms=1000`.
    pub path: String,
    /// The body: JSON, or the raw patch of the secret scan.
    pub body: Option<Vec<u8>>,
    /// The content type of the body: [`protocol::JSON_CONTENT_TYPE`], or
    /// [`protocol::PATCH_CONTENT_TYPE`] for the patch.
    ///
    /// [`protocol::JSON_CONTENT_TYPE`]: krixis_sandbox_agent::protocol::JSON_CONTENT_TYPE
    /// [`protocol::PATCH_CONTENT_TYPE`]: krixis_sandbox_agent::protocol::PATCH_CONTENT_TYPE
    pub content_type: &'static str,
}

/// An answer of the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: Vec<u8>,
}

/// The agent could not be reached: the container is not ready, stopped or crashed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

/// Sends a request to the agent.
///
/// The futures are not `Send`: the Workers runtime runs one thread per isolate.
pub trait Transport {
    /// Sends one request and reads the whole answer.
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, TransportError>>;
}

/// A request body that a transport streams, one chunk at a time, instead of holding it whole: the
/// tarball of the seed, which the run's Durable Object streams from GitHub to the agent.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the Workers runtime runs one thread per isolate"
)]
pub trait BodyChunks {
    /// The next chunk, `None` at the end of the body, or why the body stops.
    ///
    /// # Errors
    ///
    /// Returns why the body cannot go on: the transport then cuts the request.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String>;
}
