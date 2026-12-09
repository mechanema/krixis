// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The Cloudflare Container of the sandbox, from the run's Durable Object.
//!
//! `workers-rs` v0.9.0 exposes the container of a Durable Object as [`worker::Container`], from
//! `State::container`. The container starts with [`SANDBOX_STARTUP`]: internet access off, and an
//! explicit entrypoint. The client then reaches the agent through `get_tcp_port`.
//!
//! The entrypoint is always set. Startup options without one would send an empty entrypoint to
//! the runtime, since the `workers-rs` options always carry the field.
//!
//! With internet access off, the container reaches no host. An outbound intercept, which would let
//! a build reach a controlled proxy, has no API in `workers-rs` v0.9.0 (ADR-0002).

use core::pin::Pin;

use futures_util::StreamExt as _;
use krixis_sandbox_agent::protocol::{self, CrateResponse, SeedResponse};
use worker::js_sys::Uint8Array;
use worker::wasm_bindgen::JsValue;
use worker::{
    ByteStream, Container, ContainerStartupOptions, Fetcher, Headers, Request, RequestInit,
    Response, ResponseBody,
};

use crate::client::{ClientError, check_commit, check_crate, decode};
use crate::transport::{
    BodyChunks, HttpRequest, HttpResponse, MAX_REPLY_BYTES, Method, Transport, TransportError,
    read_body,
};

/// The port the agent listens on, in the container.
pub const AGENT_PORT: u16 = 8080;

/// The host name of the requests to the agent. The container port ignores it.
pub const AGENT_HOST: &str = "sandbox";

/// The agent binary in the container image.
pub const AGENT_BINARY: &str = "/usr/local/bin/krixis-sandbox-agent";

/// The entrypoint of the container: `tini` as process 1, so that signals reach the agent and
/// orphaned processes are reaped. It must match the `CMD` of the container image,
/// `crates/krixis-sandbox-agent/Dockerfile`.
///
/// The image has no `ENTRYPOINT`. Under `wrangler dev`, the runtime gives this entrypoint to
/// Docker as the command of the container (`Cmd`), and Docker runs it after the `ENTRYPOINT` of
/// the image: with one, the agent got the whole entrypoint again as arguments, refused them and
/// exited (issue #52).
pub const AGENT_ENTRYPOINT: [&str; 11] = [
    "/usr/bin/tini",
    "--",
    AGENT_BINARY,
    "--listen",
    "0.0.0.0:8080",
    "--workspace",
    "/workspace",
    "--state-dir",
    "/var/lib/krixis-sandbox",
    "--cargo-home",
    "/home/sandbox/.cargo",
];

/// How a sandbox container starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupPolicy {
    /// The command of the container.
    pub entrypoint: &'static [&'static str],
    /// Whether the container may reach the internet.
    pub enable_internet: bool,
}

/// The startup of every sandbox container: the agent, with internet access off.
pub const SANDBOX_STARTUP: StartupPolicy = StartupPolicy {
    entrypoint: &AGENT_ENTRYPOINT,
    enable_internet: false,
};

// The build fails if the sandbox ever starts with internet access.
const _: () = assert!(
    !SANDBOX_STARTUP.enable_internet,
    "the sandbox must start with enable_internet(false)"
);

impl StartupPolicy {
    /// The startup options of `workers-rs`. Only callable in the Workers runtime.
    pub fn to_options(&self) -> ContainerStartupOptions {
        let mut options = ContainerStartupOptions::new();
        options.set_entrypoint(self.entrypoint);
        options.enable_internet(self.enable_internet);
        options
    }
}

/// Starts the container with [`SANDBOX_STARTUP`] unless it runs. Returns whether it started it.
///
/// A container that already runs keeps the options it started with: the run's Durable Object
/// starts its container only through this function.
///
/// # Errors
///
/// Returns [`ClientError::Container`] when the runtime refuses to start the container.
pub fn ensure_started(container: &Container) -> Result<bool, ClientError> {
    if container.running() {
        return Ok(false);
    }
    container
        .start(Some(SANDBOX_STARTUP.to_options()))
        .map_err(|err| ClientError::Container(format!("cannot start the container: {err}")))?;
    Ok(true)
}

/// The transport to the agent in the container of a Durable Object, through `get_tcp_port`.
#[derive(Debug, Clone)]
pub struct ContainerTransport {
    port: Fetcher,
}

impl ContainerTransport {
    /// Opens the agent port of the container.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Container`] when the runtime refuses the port.
    pub fn connect(container: &Container) -> Result<Self, ClientError> {
        let port = container
            .get_tcp_port(AGENT_PORT)
            .map_err(|err| ClientError::Container(format!("cannot open the agent port: {err}")))?;
        Ok(Self { port })
    }

    async fn fetch(&self, request: HttpRequest) -> worker::Result<Response> {
        let mut init = RequestInit::new();
        init.with_method(match request.method {
            Method::Get => worker::Method::Get,
            Method::Post => worker::Method::Post,
            Method::Delete => worker::Method::Delete,
        });
        if let Some(body) = request.body {
            let headers = Headers::new();
            headers.set("content-type", request.content_type)?;
            init.with_headers(headers);
            init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
        }
        let url = format!("http://{AGENT_HOST}{}", request.path);
        self.port
            .fetch_request(Request::new_with_init(&url, &init)?)
            .await
    }
}

impl ContainerTransport {
    /// Seeds the empty workspace from the gzip tarball of `commit`, streamed from `chunks`: the
    /// Durable Object never holds the whole tarball, only the chunk on its way. A chunk that fails
    /// errors the stream, and the agent sees a cut body: it seeds nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidRequest`] when `commit` is not a full commit id, and a
    /// [`ClientError`] when the agent cannot be reached or refuses the tarball.
    pub async fn seed_stream<C: BodyChunks + 'static>(
        &self,
        commit: &str,
        chunks: C,
    ) -> Result<SeedResponse, ClientError> {
        check_commit(commit)?;
        let response = self
            .fetch_stream(&protocol::seed_path(commit), chunks)
            .await
            .map_err(transport_error)?;
        decode(reply(response).await?)
    }

    /// Streams the `.crate` file of the crate `name` at `version`, whose SHA-256 is `checksum`, to
    /// the crate directory of the agent, one chunk at a time, as [`Self::seed_stream`] streams
    /// the tarball (issue #51). A chunk that fails aborts the body: the agent then refuses the
    /// crate, cut.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidRequest`] for a name, a version or a checksum that Krixis
    /// does not take, and a [`ClientError`] when the agent cannot be reached or refuses the crate.
    pub async fn install_crate_stream<C: BodyChunks + 'static>(
        &self,
        name: &str,
        version: &str,
        checksum: &str,
        chunks: C,
    ) -> Result<CrateResponse, ClientError> {
        check_crate(name, version, checksum)?;
        let response = self
            .fetch_stream(&protocol::crate_path(name, version, checksum), chunks)
            .await
            .map_err(transport_error)?;
        decode(reply(response).await?)
    }

    async fn fetch_stream<C: BodyChunks + 'static>(
        &self,
        path: &str,
        chunks: C,
    ) -> worker::Result<Response> {
        // `None` once the body ended or failed: the stream yields nothing after.
        let stream = futures_util::stream::unfold(Some(chunks), |state| async move {
            let mut chunks = state?;
            match chunks.next_chunk().await {
                Ok(Some(chunk)) => Some((
                    Ok(JsValue::from(Uint8Array::from(chunk.as_slice()))),
                    Some(chunks),
                )),
                Ok(None) => None,
                Err(reason) => Some((Err(JsValue::from_str(&reason)), None)),
            }
        });
        let body = wasm_streams::ReadableStream::from_stream(stream).into_raw();
        let headers = Headers::new();
        headers.set("content-type", protocol::ARCHIVE_CONTENT_TYPE)?;
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post);
        init.with_headers(headers);
        init.with_body(Some(body.into()));
        let url = format!("http://{AGENT_HOST}{path}");
        self.port
            .fetch_request(Request::new_with_init(&url, &init)?)
            .await
    }
}

impl Transport for ContainerTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let response = self.fetch(request).await.map_err(transport_error)?;
        reply(response).await
    }
}

fn transport_error(error: worker::Error) -> TransportError {
    TransportError(error.to_string())
}

/// The answer of the agent, its body read chunk by chunk with [`read_body`]: at most
/// [`MAX_REPLY_BYTES`], and exactly its `Content-Length` when it declares one.
///
/// The length check matters: the `ByteStream` of `workers-rs` v0.9.0 ends a body that the runtime
/// aborts as if it were whole. An encoded body has another length than the decoded one: its
/// declared length is not checked, its size is.
async fn reply(mut response: Response) -> Result<HttpResponse, TransportError> {
    let status = response.status_code();
    let headers = response.headers();
    let declared = match headers.get("content-encoding") {
        Ok(None) => headers
            .get("content-length")
            .ok()
            .flatten()
            .and_then(|length| length.trim().parse::<u64>().ok()),
        _ => None,
    };
    let body = if matches!(response.body(), ResponseBody::Stream(_)) {
        let stream = response.stream().map_err(transport_error)?;
        read_body(
            &mut ReplyChunks(Box::pin(stream)),
            declared,
            MAX_REPLY_BYTES,
        )
        .await?
    } else {
        let body = response.bytes().await.map_err(transport_error)?;
        read_body(&mut WholeBody(Some(body)), declared, MAX_REPLY_BYTES).await?
    };
    Ok(HttpResponse { status, body })
}

/// The body of an answer, as the runtime streams it.
struct ReplyChunks(Pin<Box<ByteStream>>);

impl BodyChunks for ReplyChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.0
            .next()
            .await
            .transpose()
            .map_err(|error| error.to_string())
    }
}

/// The body of an answer that the runtime already holds whole.
struct WholeBody(Option<Vec<u8>>);

impl BodyChunks for WholeBody {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        Ok(self.0.take())
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{AGENT_ENTRYPOINT, AGENT_PORT, SANDBOX_STARTUP, StartupPolicy};

    #[test]
    fn sandbox_containers_start_the_agent_without_internet() {
        assert_eq!(
            SANDBOX_STARTUP,
            StartupPolicy {
                entrypoint: &AGENT_ENTRYPOINT,
                enable_internet: false,
            }
        );
    }

    #[test]
    fn the_entrypoint_listens_on_the_agent_port() {
        let listen = format!("0.0.0.0:{AGENT_PORT}");

        assert!(
            AGENT_ENTRYPOINT
                .windows(2)
                .any(|w| w == ["--listen", listen.as_str()]),
            "the agent should listen on {listen}"
        );
    }

    const DOCKERFILE: &str = include_str!("../../krixis-sandbox-agent/Dockerfile");

    #[test]
    fn the_entrypoint_matches_the_command_of_the_container_image() {
        let command = DOCKERFILE
            .lines()
            .find_map(|line| line.strip_prefix("CMD "))
            .expect("the Dockerfile should have a CMD");

        let image: Vec<String> =
            serde_json::from_str(command).expect("the CMD should be a JSON array");

        assert_eq!(image, AGENT_ENTRYPOINT.map(str::to_owned).to_vec());
    }

    #[test]
    fn the_container_image_has_no_entrypoint() {
        let entrypoint = DOCKERFILE.lines().find(|line| {
            line.trim_start()
                .to_ascii_uppercase()
                .starts_with("ENTRYPOINT")
        });

        assert_eq!(
            entrypoint, None,
            "the runtime would run the entrypoint of the start options after it (#52)"
        );
    }
}
