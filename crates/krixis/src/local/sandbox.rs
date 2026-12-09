// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The sandbox of a local run: `krixis-sandbox-agent`, in process, on a temporary workspace.
//!
//! The run's Durable Object reaches the agent in its Container through `get_tcp_port`. The local
//! runner calls the router of the same agent in process, through [`SandboxClient`] and a
//! transport with no socket: no port listens, so no other process of the machine reaches the
//! agent, which has no authentication.

use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use krixis_orchestrator::lockfile::LockedCrate;
use krixis_orchestrator::{ArchiveStream, Sandbox, SandboxError, WorkspaceOrigin};
use krixis_sandbox_agent::protocol::{
    BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ExecRequest, JobId, JobStatus,
    ReadRequest, ReadResponse, SecretScanResponse, SeedResponse, WriteRequest, WriteResponse,
};
use krixis_sandbox_agent::server::{AgentConfig, AppState, router};
use krixis_sandbox_client::{
    ClientError, HttpRequest, HttpResponse, Method, SandboxClient, Transport, TransportError,
};
use tempfile::TempDir;
use tower::ServiceExt as _;

use crate::local::error::LocalError;
use crate::local::seed::copy_repository;

/// A transport that calls the router of the agent in process.
#[derive(Debug, Clone)]
struct RouterTransport {
    router: Router,
}

impl Transport for RouterTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let method = match request.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        };
        let mut builder = Request::builder().method(method).uri(&request.path);
        if request.body.is_some() {
            builder = builder.header("content-type", request.content_type);
        }
        let http_request = builder
            .body(request.body.map_or_else(Body::empty, Body::from))
            .map_err(|error| TransportError(error.to_string()))?;
        // A router never fails: its error type is `Infallible`.
        let Ok(response) = self.router.clone().oneshot(http_request).await;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|error| TransportError(error.to_string()))?
            .to_bytes()
            .to_vec();
        Ok(HttpResponse { status, body })
    }
}

/// The settings of the agent of a local run: the defaults of the agent, on `workspace` and
/// `state_dir`.
///
/// The secret scanner keeps its defaults, as the image of the sandbox sets them: gitleaks at
/// `/usr/local/bin/gitleaks`, its configuration at `/etc/krixis/gitleaks.toml`, both owned by root
/// and checked before each scan. Local mode never relaxes them: on a machine where they are not
/// installed that way, a scan gives no verdict, and the gate fails closed.
#[must_use]
pub fn agent_config(workspace: &Path, state_dir: &Path) -> AgentConfig {
    AgentConfig {
        workspace: workspace.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        ..AgentConfig::default()
    }
}

/// The sandbox agent, in process, on a temporary copy of a repository.
///
/// It gives **no isolation**: the commands that the policy checks allow run on this machine, as
/// the user of the runner, with the variables that the agent passes on (`PATH`, `HOME`,
/// `CARGO_HOME`, `RUSTUP_HOME` among them), and with its network. They start in the copy, but
/// can read any file of the user: the command allowlist checks no path in the arguments. Only
/// the file operations of the protocol (read, write, diff) stay in the workspace, as in the
/// Container. The workspace and the state directory of
/// the agent are removed when the sandbox drops.
///
/// Its methods must run inside a tokio runtime with its I/O and time drivers: the agent runs each
/// command as a child process, and supervises it from spawned tasks.
#[derive(Debug)]
pub struct HostSandbox {
    client: SandboxClient<RouterTransport>,
    workspace: TempDir,
    state: TempDir,
}

impl HostSandbox {
    /// Copies `repo` into a new temporary workspace, and starts the agent on it.
    ///
    /// # Errors
    ///
    /// Returns a [`LocalError`] when the temporary directories cannot be created, the repository
    /// cannot be copied ([`copy_repository`]), or the agent cannot open the workspace.
    pub fn start(repo: &Path) -> Result<Self, LocalError> {
        let workspace = temp_dir("krixis-workspace-")?;
        let state = temp_dir("krixis-sandbox-")?;
        copy_repository(repo, workspace.path()).map_err(|source| LocalError::Seed {
            repo: repo.to_path_buf(),
            source,
        })?;
        let app = AppState::new(agent_config(workspace.path(), state.path()))
            .map_err(LocalError::Agent)?;
        Ok(Self {
            client: SandboxClient::new(RouterTransport {
                router: router(app),
            }),
            workspace,
            state,
        })
    }

    /// The workspace: the copy of the repository that the agents change.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    /// The state directory of the agent, outside the workspace: the Git directory of the baseline.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        self.state.path()
    }
}

/// A new temporary directory, whose name starts with `prefix`.
fn temp_dir(prefix: &str) -> Result<TempDir, LocalError> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|source| LocalError::Write {
            path: PathBuf::from(prefix),
            source,
        })
}

/// The error of the sandbox client, as the loop reads it: the same mapping as the Container of the
/// Worker.
fn sandbox_error(error: ClientError) -> SandboxError {
    match error {
        ClientError::Agent { body, .. } => SandboxError::Agent {
            code: body.code,
            message: body.message,
        },
        other => SandboxError::Unreachable(other.to_string()),
    }
}

impl Sandbox for HostSandbox {
    fn origin(&self) -> WorkspaceOrigin {
        // The workspace is the copy of `--repo`: the loop reads nothing from GitHub.
        WorkspaceOrigin::Host
    }

    /// Forwards the tarball to the agent, which refuses it: the copy of `--repo` already fills
    /// the workspace. The loop never seeds a host workspace.
    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        mut archive: A,
    ) -> Result<SeedResponse, SandboxError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = archive
            .next_chunk()
            .await
            .map_err(|error| SandboxError::Unreachable(error.to_string()))?
        {
            bytes.extend(chunk);
        }
        self.client.seed(commit, bytes).await.map_err(sandbox_error)
    }

    async fn crates(&self) -> Result<CratesResponse, SandboxError> {
        self.client.crates().await.map_err(sandbox_error)
    }

    /// Forwards the crate to the agent, which refuses it: the agent of a local run has no crate
    /// directory, so that it never writes the Cargo configuration of the machine. The loop never
    /// prefetches for a host workspace: Cargo there uses the network and the cache of the user.
    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        mut body: A,
    ) -> Result<CrateResponse, SandboxError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = body
            .next_chunk()
            .await
            .map_err(|error| SandboxError::Unreachable(error.to_string()))?
        {
            bytes.extend(chunk);
        }
        self.client
            .install_crate(&krate.name, &krate.version, &krate.checksum, bytes)
            .await
            .map_err(sandbox_error)
    }

    async fn baseline(&self) -> Result<BaselineResponse, SandboxError> {
        self.client.baseline().await.map_err(sandbox_error)
    }

    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError> {
        self.client.exec(request).await.map_err(sandbox_error)
    }

    async fn job(&self, job: &JobId, wait_ms: u64) -> Result<JobStatus, SandboxError> {
        self.client.job(job, wait_ms).await.map_err(sandbox_error)
    }

    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError> {
        self.client.read(request).await.map_err(sandbox_error)
    }

    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError> {
        self.client.write(request).await.map_err(sandbox_error)
    }

    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError> {
        self.client.diff(request).await.map_err(sandbox_error)
    }

    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError> {
        self.client.secret_scan(patch).await.map_err(sandbox_error)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use krixis_orchestrator::Sandbox as _;
    use krixis_sandbox_agent::protocol::{
        Content, DiffRequest, ErrorCode, ExecRequest, JobEnd, JobId, JobState, ReadRequest,
        WriteRequest,
    };
    use krixis_sandbox_agent::scan::ScannerConfig;
    use similar_asserts::assert_eq;

    use super::{HostSandbox, agent_config};

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("should build a runtime")
            .block_on(future)
    }

    fn repository() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("should create the repository");
        fs::create_dir_all(repo.path().join("src")).expect("should create src");
        fs::write(repo.path().join("src/lib.rs"), "pub fn f() {}\n").expect("should write");
        repo
    }

    #[test]
    fn the_secret_scanner_keeps_the_settings_of_the_image() {
        let config = agent_config(Path::new("/w"), Path::new("/s"));

        assert_eq!(config.secret_scan, ScannerConfig::default());
        assert!(
            config.secret_scan.require_root,
            "local mode should keep the ownership check of the scanner"
        );
    }

    #[test]
    fn the_agent_works_on_a_copy_of_the_repository() {
        let repo = repository();
        let sandbox = HostSandbox::start(repo.path()).expect("the sandbox should start");

        block_on(async {
            sandbox
                .baseline()
                .await
                .expect("should record the baseline");
            sandbox
                .write(&WriteRequest {
                    path: "src/lib.rs".to_owned(),
                    content: Content::text("pub fn g() {}\n"),
                })
                .await
                .expect("should write");
            let patch = sandbox
                .diff(&DiffRequest { max_bytes: None })
                .await
                .expect("should diff");
            let patch = String::from_utf8(patch).expect("the patch should be text");

            assert!(patch.contains("+pub fn g() {}"), "patch: {patch}");
        });
        assert_eq!(
            fs::read_to_string(repo.path().join("src/lib.rs")).expect("should read"),
            "pub fn f() {}\n",
            "the repository itself should be unchanged"
        );
    }

    #[test]
    fn a_command_runs_as_a_job_in_the_workspace() {
        let repo = repository();
        let sandbox = HostSandbox::start(repo.path()).expect("the sandbox should start");

        let status = block_on(sandbox.exec(&ExecRequest {
            job_id: JobId::new("cmd-1").expect("the job id should be valid"),
            argv: vec!["ls".to_owned(), "src".to_owned()],
            cwd: None,
            timeout_ms: 10_000,
            stdout_limit: None,
            stderr_limit: None,
            wait_ms: 10_000,
        }))
        .expect("the job should start");

        let JobState::Finished { end, stdout, .. } = status.state else {
            panic!("the job should finish within its wait: {status:?}");
        };
        assert_eq!(end, JobEnd::Exited { code: 0 });
        let listing = stdout.content.to_bytes().expect("the output should decode");
        assert_eq!(String::from_utf8_lossy(&listing), "lib.rs\n");
    }

    #[test]
    fn a_path_outside_the_workspace_is_refused() {
        let repo = repository();
        let sandbox = HostSandbox::start(repo.path()).expect("the sandbox should start");

        let result = block_on(sandbox.read(&ReadRequest {
            path: "../../etc/passwd".to_owned(),
            max_bytes: None,
        }));

        let error = result.expect_err("the read should be refused");
        assert!(
            matches!(
                error,
                krixis_orchestrator::SandboxError::Agent {
                    code: ErrorCode::OutsideWorkspace | ErrorCode::InvalidPath,
                    ..
                }
            ),
            "should refuse the path: {error}"
        );
    }
}
