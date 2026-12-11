// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! No GitHub credential reaches the sandbox (issue #7, section 5 of the specification): a run goes
//! from its intent to its pull request with the real GitHub client, over a fake GitHub whose
//! installation token, App JWT and archive link are known, and the test looks for each of them in
//! every request that the control plane sends to the sandbox agent, in the logs, in the artifacts
//! and in the stored state of the run.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use krixis_agent::ReplayClient;
use krixis_core::id::EventId;
use krixis_core::run::{KillSwitch, Phase, RunConfig};
use krixis_sandbox_agent::protocol::{
    self, BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ExecRequest, JobId,
    JobStatus, ReadRequest, ReadResponse, SecretScanResponse, SeedResponse, WriteRequest,
    WriteResponse,
};
use serde_json::json;
use similar_asserts::assert_eq;

use super::push::FakeGit;
use super::{BASE_COMMIT, DOWNLOAD, FakeGitHub, FakeSigner, LINK, Logs, Method, github, settings};
use crate::github::apply::tests::git_patch;
use crate::github::token::tests::TOKEN;
use crate::github::{GitHubClient, ManagedGuard, MemoryCap, Repository};
use crate::lockfile::LockedCrate;
use crate::orchestrator::{Orchestrator, Ports};
use crate::ports::{ArchiveStream, FixedSwitch, Sandbox, SandboxError, WorkspaceOrigin};
use crate::settings::GitHubWriteSettings;
use crate::store::RunStore as _;
use crate::tests::harness::{
    Harness, TestSandbox, confident_decider, config, happy_replies, intent, run_start,
};

/// The sandbox of the test: [`TestSandbox`], whose workspace starts empty, with the patch of its
/// files as `git diff` writes it. It keeps every request it receives, as the agent would read it.
#[derive(Debug, Default)]
struct RecordingSandbox {
    inner: TestSandbox,
    requests: RefCell<Vec<String>>,
}

impl RecordingSandbox {
    fn record(&self, request: String) {
        self.requests.borrow_mut().push(request);
    }
}

impl Sandbox for RecordingSandbox {
    fn origin(&self) -> WorkspaceOrigin {
        WorkspaceOrigin::Empty
    }

    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        archive: A,
    ) -> Result<SeedResponse, SandboxError> {
        let response = self.inner.seed(commit, archive).await?;
        let archive = self
            .inner
            .seeded
            .borrow()
            .last()
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        self.record(format!(
            "POST /v1/workspace/seed?commit={commit}\n{archive}"
        ));
        Ok(response)
    }

    async fn crates(&self) -> Result<CratesResponse, SandboxError> {
        self.record(format!("GET {}", protocol::CRATES));
        self.inner.crates().await
    }

    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        body: A,
    ) -> Result<CrateResponse, SandboxError> {
        self.record(format!(
            "POST {}",
            protocol::crate_path(&krate.name, &krate.version, &krate.checksum)
        ));
        self.inner.install_crate(krate, body).await
    }

    async fn baseline(&self) -> Result<BaselineResponse, SandboxError> {
        self.record("POST /v1/diff/baseline".to_owned());
        self.inner.baseline().await
    }

    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError> {
        self.record(serde_json::to_string(request).expect("JSON"));
        self.inner.exec(request).await
    }

    async fn job(&self, job: &JobId, wait_ms: u64) -> Result<JobStatus, SandboxError> {
        self.record(format!("GET /v1/jobs/{job}?wait_ms={wait_ms}"));
        self.inner.job(job, wait_ms).await
    }

    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError> {
        self.record(serde_json::to_string(request).expect("JSON"));
        self.inner.read(request).await
    }

    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError> {
        self.record(serde_json::to_string(request).expect("JSON"));
        self.inner.write(request).await
    }

    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError> {
        self.record(serde_json::to_string(request).expect("JSON"));
        let files: Vec<(String, Vec<u8>)> = self
            .inner
            .files
            .borrow()
            .iter()
            .map(|(path, text)| (path.clone(), text.clone().into_bytes()))
            .collect();
        let after: Vec<(&str, &[u8], bool)> = files
            .iter()
            .map(|(path, content)| (path.as_str(), content.as_slice(), false))
            .collect();
        Ok(git_patch(&[], &after))
    }

    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError> {
        self.record(format!(
            "POST /v1/secret-scan\n{}",
            String::from_utf8_lossy(&patch)
        ));
        self.inner.secret_scan(patch).await
    }
}

/// A fake GitHub where the run goes to its pull request: tokens with the permissions that each
/// request asks for, the base and the tarball of the managed repository, and the Git database of
/// the fork.
fn whole_github() -> FakeGitHub {
    let mut github = github();
    github.tokens = [
        (11, "krixis-factory/krixis".to_owned()),
        (22, "mechanema/krixis".to_owned()),
    ]
    .into_iter()
    .collect();
    github.redirects.push((
        format!("/repos/mechanema/krixis/tarball/{BASE_COMMIT}"),
        302,
        Some(LINK.to_owned()),
    ));
    github
        .downloads
        .push((LINK.to_owned(), 200, b"the gzip tarball".to_vec()));
    github.git = Some(RefCell::new(FakeGit::with_base(
        &[("README.md", b"# Krixis\n", false)],
        true,
    )));
    github
        .on(
            Method::Get,
            "/repos/mechanema/krixis",
            200,
            &json!({"full_name": "mechanema/krixis", "default_branch": "main"}),
        )
        .on(
            Method::Get,
            "/repos/mechanema/krixis/git/ref/heads/main",
            200,
            &json!({"object": {"type": "commit", "sha": BASE_COMMIT}}),
        )
}

#[test]
fn no_github_credential_reaches_the_sandbox_the_logs_the_artifacts_or_the_state() {
    // Arrange: a run with GitHub writes on, the real client, and its check point.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    let sandbox = RecordingSandbox::default();
    let github = whole_github();
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = ManagedGuard::new(
        GitHubWriteSettings {
            managed_repositories: Vec::from(
                [Repository::parse("mechanema/krixis").expect("valid")],
            ),
            daily_write_cap: 20,
        },
        settings(),
        &cap,
    );
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let orchestrator = Orchestrator::new(
        Ports {
            store: &harness.store,
            model: &harness.model,
            sandbox: &sandbox,
            decider: &harness.decider,
            artifacts: &harness.artifacts,
            clock: &harness.clock,
            github: &client,
            switch: &FixedSwitch(KillSwitch::Off),
            trail: &harness.trail,
            registry: &harness.registry,
            shadow: &harness.shadow,
        },
        &harness.settings,
    );
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // See the test of the logs of the client: a second live dispatcher keeps the callsites on.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    // Act: the run goes from its intent to its pull request.
    let phase = tracing::subscriber::with_default(subscriber, || {
        pollster::block_on(orchestrator.start(
            EventId::new("delivery-1"),
            intent(),
            run_start(RunConfig {
                github_writes: true,
                ..config()
            }),
        ))
        .expect("the run should start");
        for _ in 0..200 {
            let Some(due) = orchestrator.next_alarm().expect("the storage should load") else {
                break;
            };
            if due > harness.clock_now() {
                harness.clock.set(due);
            }
            let report = pollster::block_on(orchestrator.wake()).expect("the wake should store");
            assert!(report.failures.is_empty(), "{:?}", report.failures);
        }
        harness.snapshot().run.map(|run| run.phase())
    });

    // Assert: the run delivered its pull request, with a seed and a push on the way.
    assert_eq!(phase, Some(Phase::Delivered));
    let git = github.git.as_ref().expect("a Git database").borrow();
    assert_eq!(git.pull_count(), 1);
    assert!(
        git.branch_files("krixis-loop-test")
            .contains_key("src/lib.rs")
    );
    drop(git);
    let jwts: Vec<String> = github
        .received()
        .iter()
        .filter(|request| request.path.ends_with("/installation"))
        .filter_map(|request| request.header("authorization"))
        .map(|value| value.trim_start_matches("Bearer ").to_owned())
        .collect();
    assert!(!jwts.is_empty(), "the JWT was sent");
    assert!(
        github
            .received()
            .iter()
            .any(|request| request.path == DOWNLOAD),
        "the archive was downloaded"
    );
    let requests = sandbox.requests.borrow();
    assert!(
        requests
            .first()
            .is_some_and(|request| request.starts_with("POST /v1/workspace/seed")),
        "the first request seeds the workspace: {requests:?}"
    );
    let logs = logs.text();
    assert!(
        logs.contains("minted an installation token for one read")
            && logs.contains("pushed the commit of the run"),
        "the logs were captured: {logs}"
    );
    let artifacts: Vec<String> = harness
        .artifacts
        .objects
        .borrow()
        .iter()
        .map(|(key, body)| format!("{key}\n{}", String::from_utf8_lossy(body)))
        .collect();
    let state =
        serde_json::to_string(&harness.store.load().expect("a snapshot").context).expect("JSON");
    let secrets: Vec<&str> = [TOKEN, LINK, "LINKSECRET"]
        .into_iter()
        .chain(jwts.iter().map(String::as_str))
        .collect();
    let outputs = requests
        .iter()
        .map(|request| ("a request to the sandbox", request.clone()))
        .chain(
            artifacts
                .into_iter()
                .map(|artifact| ("an artifact", artifact)),
        )
        .chain([("the logs", logs), ("the state", state)]);
    for (where_, output) in outputs {
        for secret in &secrets {
            assert!(
                !output.contains(secret),
                "a credential reached {where_}: {}",
                output.chars().take(200).collect::<String>()
            );
        }
        assert!(
            !output.to_lowercase().contains("bearer "),
            "an Authorization header reached {where_}"
        );
    }
    assert!(!requests.is_empty());
}
