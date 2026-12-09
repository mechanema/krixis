// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The HTTP server of the agent: the routes of [`crate::protocol`].
//!
//! The server has no authentication. Inside a Cloudflare Container, only the Durable Object that
//! owns the container reaches its ports, through `get_tcp_port`. As a local process, it listens
//! on `127.0.0.1` by default.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::{BytesRejection, JsonRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http_body_util::BodyExt as _;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::crates::{CrateConfig, CrateError, Crates};
use crate::diff::{DiffError, Differ};
use crate::jobs::{JobError, JobLimits, Jobs};
use crate::protocol::{
    self, BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ErrorBody, ErrorCode,
    ExecRequest, HealthResponse, JobId, JobStatus, ReadRequest, ReadResponse, SecretScanResponse,
    SeedResponse, WriteRequest, WriteResponse,
};
use crate::scan::{ScanError, Scanner, ScannerConfig};
use crate::seed::{BodyChunks, SeedError, SeedLimits, Seeder};
use crate::workspace::{Workspace, WorkspaceError};

/// The settings of one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// The address the server listens on.
    pub listen: SocketAddr,
    /// The workspace directory: every path of a request is relative to it.
    pub workspace: PathBuf,
    /// A directory of the agent outside the workspace: it holds the Git directory of the diff
    /// baseline.
    pub state_dir: PathBuf,
    /// The limits of the jobs.
    pub jobs: JobLimits,
    /// How many bytes a read returns when the request sets no limit.
    pub default_read_limit: u64,
    /// The largest read limit a request may set.
    pub max_read_limit: u64,
    /// The largest request body, in bytes.
    pub max_body: usize,
    /// The largest patch when the request sets no limit.
    pub default_diff_limit: u64,
    /// The largest patch limit a request may set, and the largest patch that the secret scan
    /// takes.
    pub max_diff_limit: u64,
    /// The secret scanner of the `SecretScan` hard gate.
    pub secret_scan: ScannerConfig,
    /// The caps of the seed of the workspace.
    pub seed: SeedLimits,
    /// The crate directory and the Cargo home (issue #51), or `None`: the agent then refuses
    /// every crate. The local runner sets none, so that it never writes the `config.toml` of a
    /// developer.
    pub crates: Option<CrateConfig>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8080)),
            workspace: PathBuf::from("/workspace"),
            state_dir: PathBuf::from("/var/lib/krixis-sandbox"),
            jobs: JobLimits::default(),
            default_read_limit: 1024 * 1024,
            max_read_limit: 8 * 1024 * 1024,
            max_body: 16 * 1024 * 1024,
            default_diff_limit: 16 * 1024 * 1024,
            max_diff_limit: 64 * 1024 * 1024,
            secret_scan: ScannerConfig::default(),
            seed: SeedLimits::default(),
            crates: None,
        }
    }
}

/// Why the server could not start.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The workspace could not be opened.
    #[error("cannot open the workspace {path:?}: {source}")]
    Workspace {
        /// The workspace directory.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// The state directory could not be created.
    #[error("cannot create the state directory {path:?}: {source}")]
    StateDir {
        /// The state directory.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// The server could not listen or serve.
    #[error("cannot serve on {listen}: {source}")]
    Listen {
        /// The address.
        listen: SocketAddr,
        /// The error.
        #[source]
        source: io::Error,
    },
}

/// The shared state of the handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    boot_id: Arc<str>,
    workspace: Arc<Workspace>,
    differ: Differ,
    jobs: Jobs,
    scanner: Scanner,
    seeder: Seeder,
    crates: Crates,
    config: AgentConfig,
}

impl AppState {
    /// Opens the workspace and creates the state directory.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Workspace`] or [`ServeError::StateDir`].
    pub fn new(config: AgentConfig) -> Result<Self, ServeError> {
        let workspace =
            Workspace::open(&config.workspace).map_err(|source| ServeError::Workspace {
                path: config.workspace.clone(),
                source,
            })?;
        std::fs::create_dir_all(&config.state_dir).map_err(|source| ServeError::StateDir {
            path: config.state_dir.clone(),
            source,
        })?;
        let boot_id: Arc<str> = Arc::from(new_boot_id());
        let differ = Differ::new(&config.state_dir, workspace.root());
        let jobs = Jobs::new(config.jobs.clone(), Arc::clone(&boot_id));
        let scanner = Scanner::new(config.secret_scan.clone());
        let seeder = Seeder::new(
            &config.state_dir,
            workspace.root(),
            config.seed,
            Arc::clone(&boot_id),
        )
        .map_err(|source| ServeError::StateDir {
            path: config.state_dir.clone(),
            source,
        })?;
        let crates = Crates::new(
            &config.state_dir,
            config.crates.clone(),
            Arc::clone(&boot_id),
        )
        .map_err(|source| ServeError::StateDir {
            path: config.state_dir.clone(),
            source,
        })?;
        Ok(Self {
            inner: Arc::new(Inner {
                boot_id,
                workspace: Arc::new(workspace),
                differ,
                jobs,
                scanner,
                seeder,
                crates,
                config,
            }),
        })
    }

    /// The boot id of this agent.
    pub fn boot_id(&self) -> &str {
        &self.inner.boot_id
    }
}

/// A boot id: the start time in nanoseconds and the process id, in hexadecimal.
fn new_boot_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}-{:x}", std::process::id())
}

/// The routes of the agent.
pub fn router(state: AppState) -> Router {
    let max_body = state.inner.config.max_body;
    // The secret scan takes a whole patch, which may be larger than any other request.
    let max_patch = usize::try_from(state.inner.config.max_diff_limit).unwrap_or(usize::MAX);
    Router::new()
        .route(protocol::HEALTH, get(health))
        // The seed streams its body to disk under its own caps: no body limit applies to it.
        .route(
            protocol::SEED,
            post(seed).layer(DefaultBodyLimit::disable()),
        )
        // A crate streams its body to disk under its own caps too.
        .route(
            protocol::CRATES,
            get(list_crates)
                .post(install_crate)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(protocol::EXEC, post(exec))
        .route(
            &format!("{}/{{job_id}}", protocol::JOBS),
            get(job_status).delete(job_delete),
        )
        .route(protocol::READ, post(read_file))
        .route(protocol::WRITE, post(write_file))
        .route(protocol::BASELINE, post(baseline))
        .route(protocol::DIFF, post(diff))
        .route(
            protocol::SECRET_SCAN,
            post(secret_scan).layer(DefaultBodyLimit::max(max_patch)),
        )
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(max_body))
        .with_state(state)
}

/// Serves the agent until SIGTERM or SIGINT.
///
/// # Errors
///
/// Returns a [`ServeError`] when the state cannot be built, or the server cannot listen.
pub async fn serve(config: AgentConfig) -> Result<(), ServeError> {
    let listen = config.listen;
    let state = AppState::new(config)?;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|source| ServeError::Listen { listen, source })?;
    tracing::info!(%listen, boot_id = state.boot_id(), "sandbox agent listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|source| ServeError::Listen { listen, source })
}

async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::warn!(%err, "cannot listen for SIGTERM");
                core::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

/// An error answer, before the boot id is added.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ApiError {
    code: ErrorCode,
    message: String,
}

impl ApiError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<WorkspaceError> for ApiError {
    fn from(err: WorkspaceError) -> Self {
        let code = match err {
            WorkspaceError::InvalidPath { .. } => ErrorCode::InvalidPath,
            WorkspaceError::OutsideWorkspace(_) => ErrorCode::OutsideWorkspace,
            WorkspaceError::NotFound { .. } => ErrorCode::NotFound,
            WorkspaceError::Io { .. } => ErrorCode::Io,
        };
        Self::new(code, err.to_string())
    }
}

impl From<JobError> for ApiError {
    fn from(err: JobError) -> Self {
        let code = match err {
            JobError::InvalidRequest(_) => ErrorCode::InvalidRequest,
            JobError::NotFound(_) => ErrorCode::JobNotFound,
            JobError::Conflict(_) => ErrorCode::JobConflict,
            JobError::TooMany(_) => ErrorCode::TooManyJobs,
            JobError::Spawn { .. } => ErrorCode::SpawnFailed,
        };
        Self::new(code, err.to_string())
    }
}

impl From<DiffError> for ApiError {
    fn from(err: DiffError) -> Self {
        let code = match err {
            DiffError::NoBaseline => ErrorCode::NoBaseline,
            DiffError::TooLarge(_) => ErrorCode::PatchTooLarge,
            DiffError::Git { .. } => ErrorCode::DiffFailed,
        };
        Self::new(code, err.to_string())
    }
}

impl From<ScanError> for ApiError {
    fn from(err: ScanError) -> Self {
        let code = match err {
            ScanError::Patch(_) => ErrorCode::InvalidRequest,
            _ => ErrorCode::SecretScanFailed,
        };
        Self::new(code, err.to_string())
    }
}

impl From<SeedError> for ApiError {
    fn from(err: SeedError) -> Self {
        let code = match err {
            SeedError::NotEmpty(_) => ErrorCode::WorkspaceNotEmpty,
            SeedError::InvalidArchive(_) => ErrorCode::InvalidArchive,
            SeedError::TooLarge(_) => ErrorCode::ArchiveTooLarge,
            SeedError::Body(_) => ErrorCode::InvalidRequest,
            SeedError::Io { .. } => ErrorCode::Io,
        };
        Self::new(code, err.to_string())
    }
}

impl From<CrateError> for ApiError {
    fn from(err: CrateError) -> Self {
        let code = match &err {
            CrateError::Disabled | CrateError::InvalidRequest(_) => ErrorCode::InvalidRequest,
            CrateError::ChecksumMismatch { .. } => ErrorCode::ChecksumMismatch,
            CrateError::Conflict { .. } | CrateError::ForeignConfig(_) => ErrorCode::Io,
            CrateError::Archive(SeedError::InvalidArchive(_)) => ErrorCode::InvalidArchive,
            CrateError::Archive(SeedError::TooLarge(_)) => ErrorCode::ArchiveTooLarge,
            CrateError::Archive(SeedError::Body(_) | SeedError::NotEmpty(_)) => {
                ErrorCode::InvalidRequest
            }
            CrateError::Archive(SeedError::Io { .. }) => ErrorCode::Io,
        };
        Self::new(code, err.to_string())
    }
}

impl From<BytesRejection> for ApiError {
    fn from(rejection: BytesRejection) -> Self {
        let code = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ErrorCode::PayloadTooLarge
        } else {
            ErrorCode::InvalidRequest
        };
        Self::new(code, rejection.body_text())
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        let code = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ErrorCode::PayloadTooLarge
        } else {
            ErrorCode::InvalidRequest
        };
        Self::new(code, rejection.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        Self::new(ErrorCode::InvalidRequest, rejection.body_text())
    }
}

impl From<PathRejection> for ApiError {
    fn from(rejection: PathRejection) -> Self {
        Self::new(ErrorCode::InvalidRequest, rejection.body_text())
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::new(
            ErrorCode::Io,
            format!("the file operation did not complete: {err}"),
        )
    }
}

/// Turns the result of a handler into an answer: JSON, or an [`ErrorBody`] with the boot id.
fn respond<T: Serialize>(state: &AppState, result: Result<T, ApiError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(err) => error_response(state, err),
    }
}

fn error_response(state: &AppState, err: ApiError) -> Response {
    if err.code.status() >= 500 {
        tracing::error!(code = ?err.code, message = %err.message, "request failed");
    } else {
        tracing::debug!(code = ?err.code, message = %err.message, "request refused");
    }
    let status =
        StatusCode::from_u16(err.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        code: err.code,
        message: err.message,
        boot_id: state.boot_id().to_owned(),
    };
    (status, Json(body)).into_response()
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        version: crate::VERSION.to_owned(),
        boot_id: state.boot_id().to_owned(),
    })
}

/// The query of a seed: the commit of the tarball.
#[derive(Debug, Deserialize)]
struct SeedQuery {
    commit: String,
}

/// The body of a seed request, one data frame at a time.
struct RequestChunks(Body);

impl BodyChunks for RequestChunks {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>> {
        loop {
            match self.0.frame().await? {
                Err(err) => return Some(Err(err.to_string())),
                Ok(frame) => {
                    // A trailer frame carries no data: read on.
                    if let Ok(data) = frame.into_data() {
                        return Some(Ok(data.to_vec()));
                    }
                }
            }
        }
    }
}

async fn seed(
    State(state): State<AppState>,
    query: Result<Query<SeedQuery>, QueryRejection>,
    body: Body,
) -> Response {
    let result = async {
        let Query(query) = query?;
        if !protocol::is_commit_id(&query.commit) {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "commit must be 40 lowercase hexadecimal digits",
            ));
        }
        let response: SeedResponse = state
            .inner
            .seeder
            .seed(&query.commit, &mut RequestChunks(body))
            .await?;
        Ok(response)
    }
    .await;
    respond(&state, result)
}

/// The query of a crate: its name, its version and its checksum.
#[derive(Debug, Deserialize)]
struct CrateQuery {
    name: String,
    version: String,
    checksum: String,
}

async fn list_crates(State(state): State<AppState>) -> Response {
    let result: Result<CratesResponse, ApiError> =
        state.inner.crates.list().await.map_err(ApiError::from);
    respond(&state, result)
}

async fn install_crate(
    State(state): State<AppState>,
    query: Result<Query<CrateQuery>, QueryRejection>,
    body: Body,
) -> Response {
    let result = async {
        let Query(query) = query?;
        let response: CrateResponse = state
            .inner
            .crates
            .install(
                &query.name,
                &query.version,
                &query.checksum,
                &mut RequestChunks(body),
            )
            .await?;
        Ok(response)
    }
    .await;
    respond(&state, result)
}

async fn exec(
    State(state): State<AppState>,
    request: Result<Json<ExecRequest>, JsonRejection>,
) -> Response {
    let result = async {
        let Json(request) = request?;
        let workspace = Arc::clone(&state.inner.workspace);
        let cwd = request.cwd.clone();
        let cwd =
            tokio::task::spawn_blocking(move || workspace.resolve_dir(cwd.as_deref())).await??;
        Ok::<JobStatus, ApiError>(state.inner.jobs.start(&request, cwd).await?)
    }
    .await;
    respond(&state, result)
}

/// The query of a job status.
#[derive(Debug, Default, Deserialize)]
struct WaitQuery {
    #[serde(default)]
    wait_ms: u64,
}

async fn job_status(
    State(state): State<AppState>,
    job_id: Result<Path<JobId>, PathRejection>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let result = async {
        let Path(job_id) = job_id?;
        let Query(query) = query?;
        Ok(state.inner.jobs.status(&job_id, query.wait_ms).await?)
    }
    .await;
    respond(&state, result)
}

async fn job_delete(
    State(state): State<AppState>,
    job_id: Result<Path<JobId>, PathRejection>,
) -> Response {
    let result = async {
        let Path(job_id) = job_id?;
        Ok(state.inner.jobs.delete(&job_id).await?)
    }
    .await;
    respond(&state, result)
}

async fn read_file(
    State(state): State<AppState>,
    request: Result<Json<ReadRequest>, JsonRejection>,
) -> Response {
    let result = async {
        let Json(request) = request?;
        let config = &state.inner.config;
        let max_bytes = request.max_bytes.unwrap_or(config.default_read_limit);
        if max_bytes > config.max_read_limit {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                format!("max_bytes must be at most {}", config.max_read_limit),
            ));
        }
        let workspace = Arc::clone(&state.inner.workspace);
        let response: ReadResponse =
            tokio::task::spawn_blocking(move || workspace.read(&request.path, max_bytes)).await??;
        Ok(response)
    }
    .await;
    respond(&state, result)
}

async fn write_file(
    State(state): State<AppState>,
    request: Result<Json<WriteRequest>, JsonRejection>,
) -> Response {
    let result = async {
        let Json(request) = request?;
        let bytes = request
            .content
            .to_bytes()
            .map_err(|err| ApiError::new(ErrorCode::InvalidRequest, err.to_string()))?;
        let workspace = Arc::clone(&state.inner.workspace);
        let response: WriteResponse =
            tokio::task::spawn_blocking(move || workspace.write(&request.path, &bytes)).await??;
        Ok(response)
    }
    .await;
    respond(&state, result)
}

async fn baseline(State(state): State<AppState>) -> Response {
    let result = async {
        let tree = state.inner.differ.record_baseline().await?;
        Ok(BaselineResponse {
            boot_id: state.boot_id().to_owned(),
            tree,
        })
    }
    .await;
    respond(&state, result)
}

async fn diff(
    State(state): State<AppState>,
    request: Result<Json<DiffRequest>, JsonRejection>,
) -> Response {
    let result = async {
        let Json(request) = request?;
        let config = &state.inner.config;
        let max_bytes = request.max_bytes.unwrap_or(config.default_diff_limit);
        if max_bytes > config.max_diff_limit {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                format!("max_bytes must be at most {}", config.max_diff_limit),
            ));
        }
        Ok(state.inner.differ.diff(max_bytes).await?)
    }
    .await;
    match result {
        Ok(patch) => (
            [(header::CONTENT_TYPE, protocol::PATCH_CONTENT_TYPE)],
            Bytes::from(patch),
        )
            .into_response(),
        Err(err) => error_response(&state, err),
    }
}

async fn secret_scan(
    State(state): State<AppState>,
    patch: Result<Bytes, BytesRejection>,
) -> Response {
    let started = Instant::now();
    let result = async {
        let patch = patch?;
        let scan = state.inner.scanner.scan(&patch).await?;
        Ok(SecretScanResponse {
            boot_id: state.boot_id().to_owned(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            added_lines: scan.added_lines,
            findings: scan.findings,
            refused: scan.refused,
        })
    }
    .await;
    respond(&state, result)
}

async fn not_found(State(state): State<AppState>) -> Response {
    error_response(&state, ApiError::new(ErrorCode::NotFound, "no such route"))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;
    use tempfile::TempDir;
    use tower::ServiceExt as _;

    use super::{AgentConfig, AppState, router};
    use crate::scan::ScannerConfig;

    struct Fixture {
        _dirs: (TempDir, TempDir),
        router: axum::Router,
        boot_id: String,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with(AgentConfig::default())
        }

        fn with(config: AgentConfig) -> Self {
            let workspace = tempfile::tempdir().expect("should create the workspace");
            let state_dir = tempfile::tempdir().expect("should create the state directory");
            let state = AppState::new(AgentConfig {
                workspace: workspace.path().to_path_buf(),
                state_dir: state_dir.path().to_path_buf(),
                ..config
            })
            .expect("should build the state");
            Self {
                boot_id: state.boot_id().to_owned(),
                router: router(state),
                _dirs: (workspace, state_dir),
            }
        }

        async fn call(
            &self,
            method: Method,
            uri: &str,
            body: Option<Value>,
        ) -> (StatusCode, Value) {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .expect("should build the request");
            self.send(request).await
        }

        async fn scan(&self, patch: Vec<u8>) -> (StatusCode, Value) {
            let request = Request::builder()
                .method(Method::POST)
                .uri("/v1/secret-scan")
                .header("content-type", "text/x-diff")
                .body(Body::from(patch))
                .expect("should build the request");
            self.send(request).await
        }

        async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
            let response = self
                .router
                .clone()
                .oneshot(request)
                .await
                .expect("should answer");
            let status = response.status();
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("should read the body")
                .to_bytes();
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, value)
        }
    }

    #[tokio::test]
    async fn health_reports_the_boot_id() {
        let fixture = Fixture::new();

        let (status, body) = fixture.call(Method::GET, "/v1/health", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["boot_id"], json!(fixture.boot_id));
        assert_eq!(body["version"], json!(crate::VERSION));
    }

    #[tokio::test]
    async fn errors_carry_a_code_and_the_boot_id() {
        let fixture = Fixture::new();

        let (status, body) = fixture
            .call(
                Method::POST,
                "/v1/files/read",
                Some(json!({"path": "../etc/passwd"})),
            )
            .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], json!("invalid_path"));
        assert_eq!(body["boot_id"], json!(fixture.boot_id));
    }

    #[tokio::test]
    async fn malformed_json_is_an_invalid_request() {
        let fixture = Fixture::new();

        let (status, body) = fixture
            .call(
                Method::POST,
                "/v1/exec",
                Some(json!({"argv": "not a list"})),
            )
            .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], json!("invalid_request"));
    }

    #[tokio::test]
    async fn an_unknown_job_is_job_not_found() {
        let fixture = Fixture::new();

        let (status, body) = fixture.call(Method::GET, "/v1/jobs/missing", None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], json!("job_not_found"));
    }

    #[tokio::test]
    async fn an_invalid_job_id_is_an_invalid_request() {
        let fixture = Fixture::new();

        let (status, body) = fixture.call(Method::GET, "/v1/jobs/a.b", None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], json!("invalid_request"));
    }

    #[tokio::test]
    async fn exec_refuses_a_working_directory_outside() {
        let fixture = Fixture::new();

        let (status, body) = fixture
            .call(
                Method::POST,
                "/v1/exec",
                Some(json!({"job_id": "j", "argv": ["true"], "cwd": "/", "timeout_ms": 1000})),
            )
            .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], json!("invalid_path"));
    }

    #[tokio::test]
    async fn read_refuses_a_limit_above_the_maximum() {
        let fixture = Fixture::new();

        let (status, body) = fixture
            .call(
                Method::POST,
                "/v1/files/read",
                Some(json!({"path": "a", "max_bytes": u64::MAX})),
            )
            .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], json!("invalid_request"));
    }

    #[tokio::test]
    async fn the_secret_scan_takes_a_patch_larger_than_other_bodies_and_fails_closed() {
        // Arrange: other bodies stop at 1 KiB and patches at 64 KiB. The scanner is missing.
        let fixture = Fixture::with(AgentConfig {
            max_body: 1024,
            max_diff_limit: 64 * 1024,
            secret_scan: ScannerConfig {
                program: "/nonexistent/gitleaks".into(),
                ..ScannerConfig::default()
            },
            ..AgentConfig::default()
        });
        let line = format!("+{}\n", "x".repeat(99));
        let patch = |lines: usize| {
            format!(
                "diff --git a/a.txt b/a.txt\nnew file mode 100644\nindex {}..{}\n--- /dev/null\n\
                 +++ b/a.txt\n@@ -0,0 +1,{lines} @@\n{}",
                "0".repeat(40),
                "1".repeat(40),
                line.repeat(lines)
            )
            .into_bytes()
        };

        // Act
        let (scanned, failure) = fixture.scan(patch(40)).await;
        let (too_large, refusal) = fixture.scan(patch(1_000)).await;
        let (invalid, unread) = fixture.scan(b"not a patch\n".to_vec()).await;

        // Assert
        assert_eq!(scanned, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(failure["code"], json!("secret_scan_failed"));
        assert!(
            failure["message"]
                .as_str()
                .is_some_and(|message| message.contains("/nonexistent/gitleaks")),
            "should name the missing scanner: {failure}"
        );
        assert_eq!(too_large, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(refusal["code"], json!("payload_too_large"));
        assert_eq!(invalid, StatusCode::BAD_REQUEST);
        assert_eq!(unread["code"], json!("invalid_request"));
    }

    #[tokio::test]
    async fn an_unknown_route_is_not_found() {
        let fixture = Fixture::new();

        let (status, body) = fixture.call(Method::GET, "/v2/anything", None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], json!("not_found"));
    }
}
