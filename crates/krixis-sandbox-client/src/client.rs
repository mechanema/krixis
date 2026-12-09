// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The typed client of the agent.

use core::future::Future;

use krixis_sandbox_agent::protocol::{
    self, BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ErrorBody, ErrorCode,
    ExecRequest, HealthResponse, JobId, JobStatus, ReadRequest, ReadResponse, SecretScanResponse,
    SeedResponse, WriteRequest, WriteResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::error::Category;

use crate::transport::{HttpRequest, HttpResponse, Method, Transport, TransportError};

/// Why a call to the agent failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The agent could not be reached.
    #[error("cannot reach the sandbox agent: {0}")]
    Transport(#[from] TransportError),
    /// The agent refused the request, or failed it.
    #[error("the sandbox agent answered HTTP {status} {:?}: {}", body.code, body.message)]
    Agent {
        /// The HTTP status.
        status: u16,
        /// The error of the agent.
        body: ErrorBody,
    },
    /// An answer that is not from the agent protocol. The error keeps the length of the body, not
    /// the body, which can hold the content of a file (issue #17).
    #[error(
        "unexpected answer HTTP {status} from the sandbox agent, with a body of {length} bytes"
    )]
    UnexpectedAnswer {
        /// The HTTP status.
        status: u16,
        /// The length of the body, in bytes.
        length: usize,
    },
    /// The request could not be encoded.
    #[error("cannot encode the request: {0}")]
    Encode(#[source] serde_json::Error),
    /// The answer could not be decoded. The error keeps the position, not the message of
    /// `serde_json`, which quotes the answer: a file, a command output (issue #17).
    #[error("cannot decode the answer of the sandbox agent: {0}")]
    Decode(#[source] JsonError),
    /// The container could not be started or reached.
    #[error("sandbox container: {0}")]
    Container(String),
    /// The request is refused before it is sent.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

/// A JSON error without its message: its kind and its position. A message of `serde_json` quotes
/// the values it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{kind} at line {line}, column {column}")]
pub struct JsonError {
    kind: &'static str,
    line: usize,
    column: usize,
}

impl From<serde_json::Error> for JsonError {
    fn from(error: serde_json::Error) -> Self {
        let kind = match error.classify() {
            Category::Io => "an I/O error",
            Category::Syntax => "invalid JSON",
            Category::Data => "JSON of another shape",
            Category::Eof => "truncated JSON",
        };
        Self {
            kind,
            line: error.line(),
            column: error.column(),
        }
    }
}

impl ClientError {
    /// The error code of the agent, when the agent answered with an error.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Agent { body, .. } => Some(body.code),
            _ => None,
        }
    }

    /// Whether the agent does not know the job: it was deleted, evicted, or the container
    /// restarted. Polling it again cannot succeed.
    pub fn is_job_not_found(&self) -> bool {
        self.code() == Some(ErrorCode::JobNotFound)
    }

    /// Whether the agent may not be up yet: worth a retry after a delay.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Transport(_) | Self::UnexpectedAnswer { .. })
    }
}

/// The client of one agent.
#[derive(Debug, Clone)]
pub struct SandboxClient<T> {
    transport: T,
}

impl<T: Transport> SandboxClient<T> {
    /// A client that sends its requests through `transport`.
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// The version and the boot id of the agent.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or answers with an error.
    pub async fn health(&self) -> Result<HealthResponse, ClientError> {
        self.call(Method::Get, protocol::HEALTH.to_owned(), None::<&()>)
            .await
    }

    /// Calls [`SandboxClient::health`] up to `attempts` times, and runs `sleep` between two
    /// attempts, until the agent answers. A container is not ready as soon as it starts.
    ///
    /// # Errors
    ///
    /// Returns the last error when the agent stays unreachable, and any other error at once.
    pub async fn wait_ready<S, F>(
        &self,
        attempts: u32,
        mut sleep: S,
    ) -> Result<HealthResponse, ClientError>
    where
        S: FnMut() -> F,
        F: Future<Output = ()>,
    {
        let mut attempt = 1;
        loop {
            match self.health().await {
                Err(err) if err.is_unreachable() && attempt < attempts => {
                    attempt += 1;
                    sleep().await;
                }
                result => return result,
            }
        }
    }

    /// Starts a job, or returns the job that already has this id, and waits up to
    /// `request.wait_ms` for it to end.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or refuses the job.
    pub async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, ClientError> {
        self.call(Method::Post, protocol::EXEC.to_owned(), Some(request))
            .await
    }

    /// The status of a job, after waiting up to `wait_ms` for it to end.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`]. See [`ClientError::is_job_not_found`] for a job the agent
    /// does not know.
    pub async fn job(&self, job_id: &JobId, wait_ms: u64) -> Result<JobStatus, ClientError> {
        let path = format!(
            "{}?{}={wait_ms}",
            protocol::job_path(job_id),
            protocol::WAIT_MS
        );
        self.call(Method::Get, path, None::<&()>).await
    }

    /// Kills a job if it runs, and forgets it. Returns its last status.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or does not know the job.
    pub async fn delete_job(&self, job_id: &JobId) -> Result<JobStatus, ClientError> {
        self.call(Method::Delete, protocol::job_path(job_id), None::<&()>)
            .await
    }

    /// Reads a file of the workspace.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or refuses the path.
    pub async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, ClientError> {
        self.call(Method::Post, protocol::READ.to_owned(), Some(request))
            .await
    }

    /// Writes a file of the workspace.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or refuses the path.
    pub async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, ClientError> {
        self.call(Method::Post, protocol::WRITE.to_owned(), Some(request))
            .await
    }

    /// Records the workspace as it is now as the baseline of [`SandboxClient::diff`].
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or Git fails.
    pub async fn baseline(&self) -> Result<BaselineResponse, ClientError> {
        self.call(Method::Post, protocol::BASELINE.to_owned(), None::<&()>)
            .await
    }

    /// The binary-safe patch from the baseline to the workspace.
    ///
    /// The whole patch is held in memory, up to `max_bytes`: the loop hashes it, parses it for the
    /// final diff gate and stores it, so it reads it whole. The loop bounds it instead of streaming
    /// it, below `MAX_PATCH_BYTES` of `krixis-orchestrator`, and the transport refuses an answer
    /// above [`MAX_REPLY_BYTES`](crate::transport::MAX_REPLY_BYTES) (section 11 of the
    /// specification, "Rust as Wasm in a Worker", issue #21).
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached, has no baseline, or the
    /// patch is larger than the limit.
    pub async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, ClientError> {
        let response = self
            .send(Method::Post, protocol::DIFF.to_owned(), Some(request))
            .await?;
        if is_success(response.status) {
            Ok(response.body)
        } else {
            Err(error_of(response))
        }
    }

    /// Runs the secret scan of the `SecretScan` hard gate on the lines that `patch` adds. The
    /// request carries the patch and nothing else: the agent fixes the scanner and its
    /// configuration.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached, cannot read the patch, or the
    /// scanner gives no verdict ([`ErrorCode::SecretScanFailed`]).
    pub async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, ClientError> {
        let request = HttpRequest {
            method: Method::Post,
            path: protocol::SECRET_SCAN.to_owned(),
            body: Some(patch),
            content_type: protocol::PATCH_CONTENT_TYPE,
        };
        let response = self.transport.send(request).await?;
        if !is_success(response.status) {
            return Err(error_of(response));
        }
        serde_json::from_slice(&response.body).map_err(|error| ClientError::Decode(error.into()))
    }

    /// Seeds the empty workspace from `archive`, the gzip tarball of the repository at `commit`.
    ///
    /// The whole tarball is in memory here: the local runner and the tests send it this way. The
    /// run's Durable Object streams it instead, through
    /// `container::ContainerTransport::seed_stream`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidRequest`] when `commit` is not a full commit id, and a
    /// [`ClientError`] when the agent cannot be reached or refuses the tarball.
    pub async fn seed(&self, commit: &str, archive: Vec<u8>) -> Result<SeedResponse, ClientError> {
        check_commit(commit)?;
        let request = HttpRequest {
            method: Method::Post,
            path: protocol::seed_path(commit),
            body: Some(archive),
            content_type: protocol::ARCHIVE_CONTENT_TYPE,
        };
        let response = self.transport.send(request).await?;
        decode(response)
    }

    /// The crates of the crate directory of the agent, which a retry of the prefetch skips
    /// (issue #51).
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] when the agent cannot be reached or has no crate directory.
    pub async fn crates(&self) -> Result<CratesResponse, ClientError> {
        self.call(Method::Get, protocol::CRATES.to_owned(), None::<&()>)
            .await
    }

    /// Sends the `.crate` file of the crate `name` at `version`, whose SHA-256 is `checksum`, to
    /// the crate directory of the agent (issue #51).
    ///
    /// The whole file is in memory here: the tests send it this way. The run's Durable Object
    /// streams it instead, through `container::ContainerTransport::install_crate_stream`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidRequest`] for a name, a version or a checksum that Krixis
    /// does not take, and a [`ClientError`] when the agent cannot be reached or refuses the crate.
    pub async fn install_crate(
        &self,
        name: &str,
        version: &str,
        checksum: &str,
        archive: Vec<u8>,
    ) -> Result<CrateResponse, ClientError> {
        check_crate(name, version, checksum)?;
        let request = HttpRequest {
            method: Method::Post,
            path: protocol::crate_path(name, version, checksum),
            body: Some(archive),
            content_type: protocol::ARCHIVE_CONTENT_TYPE,
        };
        let response = self.transport.send(request).await?;
        decode(response)
    }

    /// The transport of the client.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    async fn call<B: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        path: String,
        body: Option<&B>,
    ) -> Result<R, ClientError> {
        let response = self.send(method, path, body).await?;
        if !is_success(response.status) {
            return Err(error_of(response));
        }
        serde_json::from_slice(&response.body).map_err(|error| ClientError::Decode(error.into()))
    }

    async fn send<B: Serialize>(
        &self,
        method: Method,
        path: String,
        body: Option<&B>,
    ) -> Result<HttpResponse, ClientError> {
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(ClientError::Encode)?;
        let request = HttpRequest {
            method,
            path,
            body,
            content_type: protocol::JSON_CONTENT_TYPE,
        };
        Ok(self.transport.send(request).await?)
    }
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}

/// Checks that `commit` is a full commit id, as it goes into the query of the seed.
pub(crate) fn check_commit(commit: &str) -> Result<(), ClientError> {
    if protocol::is_commit_id(commit) {
        Ok(())
    } else {
        Err(ClientError::InvalidRequest(format!(
            "{commit:?} is not 40 lowercase hexadecimal digits"
        )))
    }
}

/// Checks the name, the version and the checksum of a crate. The error quotes none of them: they
/// come from a lockfile.
pub(crate) fn check_crate(name: &str, version: &str, checksum: &str) -> Result<(), ClientError> {
    if protocol::is_crate_name(name)
        && protocol::is_crate_version(version)
        && protocol::is_checksum(checksum)
    {
        Ok(())
    } else {
        Err(ClientError::InvalidRequest(
            "the name, the version or the checksum of the crate is not one that Krixis takes"
                .to_owned(),
        ))
    }
}

/// The JSON of a success, or the error of any other answer.
pub(crate) fn decode<R: DeserializeOwned>(response: HttpResponse) -> Result<R, ClientError> {
    if !is_success(response.status) {
        return Err(error_of(response));
    }
    serde_json::from_slice(&response.body).map_err(|error| ClientError::Decode(error.into()))
}

/// The error of an answer that is not a success.
fn error_of(response: HttpResponse) -> ClientError {
    match serde_json::from_slice::<ErrorBody>(&response.body) {
        Ok(body) => ClientError::Agent {
            status: response.status,
            body,
        },
        Err(_) => ClientError::UnexpectedAnswer {
            status: response.status,
            length: response.body.len(),
        },
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;
    use std::collections::VecDeque;

    use krixis_sandbox_agent::protocol::{ErrorCode, JobId, ReadRequest};
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{ClientError, SandboxClient};
    use crate::transport::{HttpRequest, HttpResponse, Method, Transport, TransportError};

    /// A transport that records the requests and replays canned answers.
    #[derive(Debug, Default)]
    struct Scripted {
        answers: RefCell<VecDeque<Result<HttpResponse, TransportError>>>,
        requests: RefCell<Vec<HttpRequest>>,
    }

    impl Scripted {
        fn answer(self, status: u16, body: serde_json::Value) -> Self {
            self.answers.borrow_mut().push_back(Ok(HttpResponse {
                status,
                body: body.to_string().into_bytes(),
            }));
            self
        }

        fn fail(self, message: &str) -> Self {
            self.answers
                .borrow_mut()
                .push_back(Err(TransportError(message.to_owned())));
            self
        }
    }

    impl Transport for &Scripted {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            self.requests.borrow_mut().push(request);
            self.answers
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError("no more answers".to_owned())))
        }
    }

    fn block_on<F: core::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("should build a runtime")
            .block_on(future)
    }

    #[test]
    fn wait_ready_retries_until_the_agent_answers() {
        let transport = Scripted::default()
            .fail("connection refused")
            .answer(503, json!("starting"))
            .answer(200, json!({"version": "0.2.0", "boot_id": "b1"}));
        let client = SandboxClient::new(&transport);
        let sleeps = RefCell::new(0);

        let health = block_on(client.wait_ready(5, || {
            *sleeps.borrow_mut() += 1;
            core::future::ready(())
        }))
        .expect("should become ready");

        assert_eq!(health.boot_id, "b1");
        assert_eq!(*sleeps.borrow(), 2);
    }

    #[test]
    fn wait_ready_gives_up_after_its_attempts() {
        let transport = Scripted::default().fail("refused").fail("refused");
        let client = SandboxClient::new(&transport);

        let result = block_on(client.wait_ready(2, || core::future::ready(())));

        assert!(
            matches!(result, Err(ClientError::Transport(_))),
            "got {result:?}"
        );
        assert_eq!(transport.requests.borrow().len(), 2);
    }

    #[test]
    fn agent_errors_keep_their_code() {
        let transport = Scripted::default().answer(
            404,
            json!({"code": "job_not_found", "message": "no job", "boot_id": "b2"}),
        );
        let client = SandboxClient::new(&transport);
        let job_id = JobId::new("j1").expect("should accept job id");

        let result = block_on(client.job(&job_id, 250));

        let err = result.expect_err("should fail");
        assert!(err.is_job_not_found(), "should be job_not_found: {err:?}");
        assert_eq!(err.code(), Some(ErrorCode::JobNotFound));
        let requests = transport.requests.borrow();
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[0].path, "/v1/jobs/j1?wait_ms=250");
    }

    #[test]
    fn a_non_protocol_answer_is_unexpected() {
        let transport = Scripted::default().answer(502, json!("bad gateway"));
        let client = SandboxClient::new(&transport);

        let result = block_on(client.health());

        assert!(
            matches!(
                result,
                Err(ClientError::UnexpectedAnswer { status: 502, .. })
            ),
            "got {result:?}"
        );
    }

    #[test]
    fn an_error_keeps_no_byte_of_the_answer() {
        let secret = "the content of a private file";
        let transport = Scripted::default()
            .answer(502, json!(secret))
            .answer(200, json!({"path": "src/lib.rs", "size": 3, "truncated": false, "content": {"text": 7}, "extra": secret}))
            .answer(200, json!({"path": secret}));
        let client = SandboxClient::new(&transport);
        let request = ReadRequest {
            path: "src/lib.rs".to_owned(),
            max_bytes: None,
        };

        for _ in 0..3 {
            let error =
                block_on(client.read(&request)).expect_err("the answer should fail the read");

            assert!(!error.to_string().contains(secret), "{error}");
            assert!(!format!("{error:?}").contains(secret), "{error:?}");
        }
    }
}
