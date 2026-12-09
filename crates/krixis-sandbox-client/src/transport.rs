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

/// The largest answer of the agent that a transport reads, in bytes: 24 MiB.
///
/// The agent runs in the sandbox, so its answers are untrusted (issue #9): a transport stops
/// reading at this cap, so that an answer never fills the 128 MB of the isolate. It holds the
/// largest patch that the loop asks for (16 MiB, `MAX_PATCH_BYTES` of `krixis-orchestrator`), which
/// the agent sends as raw bytes, and the JSON of the largest read (8 MiB) or job output (4 MiB of
/// standard output and 4 MiB of standard error) in base64. Text that JSON escapes grows up to six
/// times: such an answer can pass the cap, and then fails its call. A larger answer is never cut
/// (section 11 of the specification, "Rust as Wasm in a Worker", and issue #21).
pub const MAX_REPLY_BYTES: u64 = 24 * 1024 * 1024;

/// Reads the body of an answer from `chunks`: `limit` bytes at most, and exactly `declared` bytes
/// when the answer declares its length (`Content-Length`).
///
/// # Errors
///
/// Returns a [`TransportError`] when the body is above `limit`, stops before its declared length,
/// goes past it, or a chunk fails. A body is never cut: a short read is an error, not an answer.
pub async fn read_body<C: BodyChunks>(
    chunks: &mut C,
    declared: Option<u64>,
    limit: u64,
) -> Result<Vec<u8>, TransportError> {
    let above = |size: u64| {
        TransportError(format!(
            "the agent answered {size} bytes or more, above the {limit} bytes that the transport \
             reads"
        ))
    };
    if let Some(declared) = declared
        && declared > limit
    {
        return Err(above(declared));
    }
    let mut body =
        Vec::with_capacity(declared.map_or(0, |size| usize::try_from(size).unwrap_or(0)));
    while let Some(chunk) = chunks.next_chunk().await.map_err(TransportError)? {
        let size = u64::try_from(body.len().saturating_add(chunk.len())).unwrap_or(u64::MAX);
        if size > limit {
            return Err(above(size));
        }
        body.extend_from_slice(&chunk);
    }
    let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
    match declared {
        Some(declared) if declared != size => Err(TransportError(format!(
            "the answer of the agent has {size} bytes, not the {declared} bytes it declares: it \
             is cut"
        ))),
        _ => Ok(body),
    }
}

/// A request body that a transport streams, one chunk at a time, instead of holding it whole: the
/// tarball of the seed, which the run's Durable Object streams from GitHub to the agent. A
/// transport reads the body of an answer the same way ([`read_body`]).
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use similar_asserts::assert_eq;

    use super::{BodyChunks, TransportError, read_body};

    /// A body in chunks, which fails at the end when `failure` is set.
    struct Chunks {
        chunks: VecDeque<Vec<u8>>,
        failure: Option<String>,
        /// How many chunks were read.
        read: usize,
    }

    impl Chunks {
        fn new(chunks: &[&[u8]]) -> Self {
            Self {
                chunks: chunks.iter().map(|chunk| chunk.to_vec()).collect(),
                failure: None,
                read: 0,
            }
        }
    }

    impl BodyChunks for Chunks {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    self.read += 1;
                    Ok(Some(chunk))
                }
                None => self.failure.take().map_or(Ok(None), Err),
            }
        }
    }

    #[tokio::test]
    async fn reads_a_body_in_chunks_up_to_the_limit() {
        let mut chunks = Chunks::new(&[b"diff --git", b" a/x b/x\n"]);

        let body = read_body(&mut chunks, Some(19), 19).await;

        assert_eq!(body, Ok(b"diff --git a/x b/x\n".to_vec()));
    }

    #[tokio::test]
    async fn reads_a_body_with_no_declared_length() {
        let mut chunks = Chunks::new(&[b"{}", b""]);

        assert_eq!(read_body(&mut chunks, None, 2).await, Ok(b"{}".to_vec()));
    }

    #[tokio::test]
    async fn refuses_a_declared_length_above_the_limit_before_reading() {
        let mut chunks = Chunks::new(&[b"0123456789"]);

        let error = read_body(&mut chunks, Some(10), 9)
            .await
            .expect_err("the body should be refused");

        assert!(error.0.contains("above the 9 bytes"), "{error}");
        assert_eq!(chunks.read, 0, "no chunk should be read");
    }

    #[tokio::test]
    async fn stops_at_the_chunk_that_goes_past_the_limit() {
        let mut chunks = Chunks::new(&[b"01234", b"56789", b"never read"]);

        let error = read_body(&mut chunks, None, 9)
            .await
            .expect_err("the body should be refused");

        assert!(error.0.contains("10 bytes or more"), "{error}");
        assert_eq!(chunks.read, 2, "the read should stop at the second chunk");
    }

    #[tokio::test]
    async fn a_body_shorter_or_longer_than_declared_is_cut_not_an_answer() {
        for (body, declared) in [(&b"01234"[..], 6), (&b"0123456"[..], 6)] {
            let mut chunks = Chunks::new(&[body]);

            let error = read_body(&mut chunks, Some(declared), 1024)
                .await
                .expect_err("a body of another length should be refused");

            assert!(error.0.contains("it is cut"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_chunk_that_fails_fails_the_read() {
        let mut chunks = Chunks::new(&[b"0123"]);
        chunks.failure = Some("the stream is reset".to_owned());

        assert_eq!(
            read_body(&mut chunks, None, 1024).await,
            Err(TransportError("the stream is reset".to_owned()))
        );
    }
}
