// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The client against the real agent router, in process: both sides of the protocol agree.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use krixis_sandbox_agent::scan::{SNIFF_GUARD_LINES, ScannerConfig};
use krixis_sandbox_agent::server::{AgentConfig, AppState, router};
use krixis_sandbox_client::protocol::{
    Content, DiffRequest, ErrorCode, ExecRequest, JobEnd, JobId, JobState, ReadRequest,
    SecretFinding, SecretScanResponse, WriteRequest,
};
use krixis_sandbox_client::{
    ClientError, HttpRequest, HttpResponse, Method, SandboxClient, Transport, TransportError,
};
use similar_asserts::assert_eq;
use tempfile::TempDir;
use tower::ServiceExt as _;

/// A transport that calls the agent router in process.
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
            .map_err(|err| TransportError(err.to_string()))?;
        // A router never fails: its error type is `Infallible`.
        let Ok(response) = self.router.clone().oneshot(http_request).await;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|err| TransportError(err.to_string()))?
            .to_bytes()
            .to_vec();
        Ok(HttpResponse { status, body })
    }
}

struct Sandbox {
    workspace: TempDir,
    _state: TempDir,
    client: SandboxClient<RouterTransport>,
}

impl Sandbox {
    fn new() -> Self {
        let workspace = tempfile::tempdir().expect("should create the workspace");
        let state = tempfile::tempdir().expect("should create the state directory");
        let app = AppState::new(AgentConfig {
            workspace: workspace.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            ..AgentConfig::default()
        })
        .expect("should build the agent");
        Self {
            workspace,
            _state: state,
            client: SandboxClient::new(RouterTransport {
                router: router(app),
            }),
        }
    }

    fn ws(&self) -> &Path {
        self.workspace.path()
    }
}

fn exec(id: &str, argv: &[&str], wait_ms: u64) -> ExecRequest {
    ExecRequest {
        job_id: JobId::new(id).expect("should accept job id"),
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        timeout_ms: 10_000,
        stdout_limit: None,
        stderr_limit: None,
        wait_ms,
    }
}

#[tokio::test]
async fn health_answers_with_a_stable_boot_id() {
    let sandbox = Sandbox::new();

    let first = sandbox.client.health().await.expect("should answer");
    let second = sandbox.client.health().await.expect("should answer");

    assert_eq!(first.boot_id, second.boot_id);
    assert_eq!(first.version, krixis_sandbox_agent::VERSION);
}

#[tokio::test]
async fn write_then_read_text_and_binary_files() {
    let sandbox = Sandbox::new();
    let binary = vec![0_u8, 159, 146, 150, 255];

    let written = sandbox
        .client
        .write(&WriteRequest {
            path: "src/lib.rs".to_owned(),
            content: Content::text("pub fn f() {}\n"),
        })
        .await
        .expect("should write the text file");
    sandbox
        .client
        .write(&WriteRequest {
            path: "data.bin".to_owned(),
            content: Content::from_bytes(binary.clone()),
        })
        .await
        .expect("should write the binary file");
    let text = sandbox
        .client
        .read(&ReadRequest {
            path: "src/lib.rs".to_owned(),
            max_bytes: None,
        })
        .await
        .expect("should read the text file");
    let data = sandbox
        .client
        .read(&ReadRequest {
            path: "data.bin".to_owned(),
            max_bytes: None,
        })
        .await
        .expect("should read the binary file");

    assert_eq!(written.path, "src/lib.rs");
    assert_eq!(written.bytes_written, 14);
    assert_eq!(text.content, Content::text("pub fn f() {}\n"));
    assert_eq!(data.content.to_bytes().expect("should decode"), binary);
}

#[tokio::test]
async fn refuses_paths_outside_the_workspace() {
    let sandbox = Sandbox::new();
    let outside = tempfile::tempdir().expect("should create a directory");
    fs::write(outside.path().join("secret"), "s").expect("should write");
    symlink(outside.path(), sandbox.ws().join("link")).expect("should create a link");

    let through_link = sandbox
        .client
        .read(&ReadRequest {
            path: "link/secret".to_owned(),
            max_bytes: None,
        })
        .await
        .expect_err("should refuse a link outside");
    let absolute = sandbox
        .client
        .write(&WriteRequest {
            path: outside.path().join("new").display().to_string(),
            content: Content::text("x"),
        })
        .await
        .expect_err("should refuse an absolute path");
    let parent = sandbox
        .client
        .read(&ReadRequest {
            path: "../secret".to_owned(),
            max_bytes: None,
        })
        .await
        .expect_err("should refuse a parent segment");

    assert_eq!(through_link.code(), Some(ErrorCode::OutsideWorkspace));
    assert_eq!(absolute.code(), Some(ErrorCode::InvalidPath));
    assert_eq!(parent.code(), Some(ErrorCode::InvalidPath));
    assert!(
        !outside.path().join("new").exists(),
        "should not write outside"
    );
}

#[tokio::test]
async fn exec_starts_a_job_then_polls_it() {
    let sandbox = Sandbox::new();
    let request = exec("build-1", &["sh", "-c", "sleep 0.2; echo built"], 0);

    let started = sandbox.client.exec(&request).await.expect("should start");
    let again = sandbox
        .client
        .exec(&request)
        .await
        .expect("should return the job");
    let done = sandbox
        .client
        .job(&request.job_id, 10_000)
        .await
        .expect("should poll");

    assert_eq!(started.state, JobState::Running);
    assert_eq!(again.job_id, started.job_id);
    let JobState::Finished { end, stdout, .. } = done.state else {
        panic!("should finish: {done:?}");
    };
    assert_eq!(end, JobEnd::Exited { code: 0 });
    assert_eq!(stdout.content, Content::text("built\n"));
}

#[tokio::test]
async fn deleted_and_unknown_jobs_are_not_found() {
    let sandbox = Sandbox::new();
    let request = exec("long", &["sleep", "30"], 0);
    sandbox.client.exec(&request).await.expect("should start");

    let deleted = sandbox
        .client
        .delete_job(&request.job_id)
        .await
        .expect("should delete");
    let after = sandbox.client.job(&request.job_id, 0).await;

    let JobState::Finished { end, .. } = deleted.state else {
        panic!("should be killed: {deleted:?}");
    };
    assert_eq!(end, JobEnd::Killed);
    assert!(
        after.as_ref().is_err_and(ClientError::is_job_not_found),
        "got {after:?}"
    );
}

#[tokio::test]
async fn diff_returns_the_patch_since_the_baseline() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.ws().join("README.md"), "# Old\n").expect("should write");

    let no_baseline = sandbox
        .client
        .diff(&DiffRequest::default())
        .await
        .expect_err("should need a baseline");
    sandbox.client.baseline().await.expect("should record");
    sandbox
        .client
        .write(&WriteRequest {
            path: "README.md".to_owned(),
            content: Content::text("# New\n"),
        })
        .await
        .expect("should write");
    let patch = sandbox
        .client
        .diff(&DiffRequest::default())
        .await
        .expect("should diff");

    assert_eq!(no_baseline.code(), Some(ErrorCode::NoBaseline));
    let patch = String::from_utf8(patch).expect("should be text");
    assert!(
        patch.contains("diff --git a/README.md b/README.md"),
        "{patch}"
    );
    assert!(patch.contains("-# Old\n+# New\n"), "{patch}");
}

/// Runs the secret scan, and retries a start that fails with ETXTBSY: another test may still hold
/// the fake scanner open for writing, between its fork and its exec.
async fn scan(
    client: &SandboxClient<RouterTransport>,
    patch: &[u8],
) -> Result<SecretScanResponse, ClientError> {
    for _ in 0..10 {
        match client.secret_scan(patch.to_vec()).await {
            Err(ClientError::Agent { body, .. }) if body.message.contains("os error 26") => {
                tokio::time::sleep(core::time::Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
    client.secret_scan(patch.to_vec()).await
}

/// A client of an agent whose secret scanner is `script`, a fake gitleaks in `dir`.
fn scanning_client(dir: &Path, script: &str) -> SandboxClient<RouterTransport> {
    let program = dir.join("gitleaks");
    fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("should write the scanner");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))
        .expect("should make the scanner executable");
    let config = dir.join("gitleaks.toml");
    fs::write(&config, "[extend]\nuseDefault = true\n").expect("should write the configuration");
    let workspace = dir.join("workspace");
    fs::create_dir(&workspace).expect("should create the workspace");
    let app = AppState::new(AgentConfig {
        workspace,
        state_dir: dir.join("state"),
        secret_scan: ScannerConfig {
            program,
            config,
            require_root: false,
            ..ScannerConfig::default()
        },
        ..AgentConfig::default()
    })
    .expect("should build the agent");
    SandboxClient::new(RouterTransport {
        router: router(app),
    })
}

#[tokio::test]
async fn secret_scan_sends_the_patch_and_reads_the_findings() {
    // Arrange: the fake scanner reports a secret on the second added line.
    let dir = tempfile::tempdir().expect("should create a directory");
    let script = format!(
        "cat > /dev/null\nprintf '%s' '[{{\"RuleID\":\"fake-rule\",\"StartLine\":{}}}]'\nexit 99",
        SNIFF_GUARD_LINES + 3
    );
    let client = scanning_client(dir.path(), &script);
    let patch = format!(
        "diff --git a/a.txt b/a.txt\nnew file mode 100644\nindex {}..{}\n--- /dev/null\n\
         +++ b/a.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n",
        "0".repeat(40),
        "1".repeat(40)
    );

    // Act
    let scan = scan(&client, patch.as_bytes()).await.expect("should scan");

    // Assert
    assert_eq!(scan.added_lines, 2);
    assert_eq!(
        scan.findings,
        vec![SecretFinding {
            file: Some("a.txt".to_owned()),
            line: Some(2),
            rule: "fake-rule".to_owned(),
        }]
    );
    assert!(!scan.passed(), "a finding should fail the scan");
}

#[tokio::test]
async fn a_scanner_that_gives_no_verdict_is_an_agent_error() {
    let dir = tempfile::tempdir().expect("should create a directory");
    let client = scanning_client(dir.path(), "cat > /dev/null\nexit 2");

    let result = scan(&client, &[]).await;

    let err = result.expect_err("should fail closed");
    assert_eq!(err.code(), Some(ErrorCode::SecretScanFailed), "got {err:?}");
}

/// The commit of the seed tests.
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// A gzip tarball as GitHub serves it: one top-level directory, a text file, an executable and a
/// binary file. Generated at test time.
fn tarball(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, content, mode) in files {
        let mut header = tar::Header::new_ustar();
        header
            .set_path(format!("mechanema-krixis-0123456/{path}"))
            .expect("should set the path");
        header.set_mode(*mode);
        header.set_size(content.len() as u64);
        header.set_cksum();
        builder
            .append(&header, *content)
            .expect("should append the file");
    }
    let tar = builder.into_inner().expect("should finish the tarball");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &tar).expect("should compress");
    encoder.finish().expect("should compress")
}

fn repository() -> Vec<u8> {
    tarball(&[
        ("src/lib.rs", b"pub fn f() {}\n", 0o664),
        ("run.sh", b"#!/bin/sh\n", 0o775),
        ("logo.bin", &[0, 159, 146, 150, 255], 0o664),
    ])
}

#[tokio::test]
async fn a_seeded_workspace_is_the_baseline_of_the_patch() {
    let sandbox = Sandbox::new();

    let seed = sandbox
        .client
        .seed(COMMIT, repository())
        .await
        .expect("should seed");
    let baseline = sandbox.client.baseline().await.expect("should record");
    sandbox
        .client
        .write(&WriteRequest {
            path: "src/lib.rs".to_owned(),
            content: Content::text("pub fn g() {}\n"),
        })
        .await
        .expect("should write");
    let patch = sandbox
        .client
        .diff(&DiffRequest::default())
        .await
        .expect("should diff");

    assert_eq!(seed.boot_id, baseline.boot_id, "one boot seeds and records");
    assert_eq!((seed.files, seed.bytes), (3, 14 + 10 + 5));
    let patch = String::from_utf8(patch).expect("a text patch");
    assert!(
        patch.starts_with("diff --git a/src/lib.rs b/src/lib.rs\n"),
        "only the change shows: {patch}"
    );
    assert_eq!(patch.matches("diff --git").count(), 1, "{patch}");
    assert!(
        fs::metadata(sandbox.ws().join("run.sh"))
            .expect("should stat")
            .permissions()
            .mode()
            & 0o111
            != 0
    );
}

#[tokio::test]
async fn a_seed_is_idempotent_for_its_commit_and_refuses_another() {
    let sandbox = Sandbox::new();
    let first = sandbox
        .client
        .seed(COMMIT, repository())
        .await
        .expect("should seed");

    let retry = sandbox
        .client
        .seed(COMMIT, repository())
        .await
        .expect("a retry should answer the first seed");
    let other = sandbox
        .client
        .seed("89abcdef0123456789abcdef0123456789abcdef", repository())
        .await
        .expect_err("another commit is refused");

    assert_eq!(retry, first);
    assert_eq!(
        other.code(),
        Some(ErrorCode::WorkspaceNotEmpty),
        "{other:?}"
    );
}

#[tokio::test]
async fn a_seed_refuses_a_bad_archive_and_a_bad_commit() {
    let sandbox = Sandbox::new();

    let garbage = sandbox
        .client
        .seed(COMMIT, b"not a tarball".to_vec())
        .await
        .expect_err("should refuse");
    let commit = sandbox
        .client
        .seed("../../etc", repository())
        .await
        .expect_err("should refuse");

    assert_eq!(
        garbage.code(),
        Some(ErrorCode::InvalidArchive),
        "{garbage:?}"
    );
    assert!(
        matches!(commit, ClientError::InvalidRequest(_)),
        "{commit:?}"
    );
    assert_eq!(
        fs::read_dir(sandbox.ws()).expect("should list").count(),
        0,
        "the workspace stays empty"
    );
}
