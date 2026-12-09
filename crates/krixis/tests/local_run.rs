// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A local run, from triage to the patch, with no network: the fixture repository, recorded
//! responses in the Anthropic Messages format, the mock decider, and the sandbox agent in process.
//!
//! The fixture repository has no dependency, and the recorded Coder runs no cargo command: the
//! test needs no toolchain in the sandbox, no gitleaks and no Docker. It needs `git`, which the
//! sandbox agent runs to take the patch.

use core::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use krixis::local::{FileStore, HostSandbox, Inputs, LocalError, OutputDir, Stop, run_local};
use krixis_agent::{MessagesResponse, OutputLimit};
use krixis_core::gate::HardGateOutcome;
use krixis_core::run::{ActivePhase, Agent, EscalationReason, Phase};
use krixis_core::units::DurationMs;
use krixis_orchestrator::lockfile::LockedCrate;
use krixis_orchestrator::{
    ArchiveStream, ArtifactStore as _, RunStore as _, Sandbox, SandboxError, StoredRange,
    WorkspaceOrigin,
};
use krixis_sandbox_agent::protocol::{
    BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ExecRequest, JobId, JobStatus,
    ReadRequest, ReadResponse, SecretScanResponse, SeedResponse, WriteRequest, WriteResponse,
};
use similar_asserts::assert_eq;

const RUN: &str = "krixis-local-greet";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/local")
        .join(name)
}

fn inputs() -> Inputs {
    Inputs::read(
        &fixture("intent.json"),
        &fixture("config.json"),
        &fixture("responses.json"),
    )
    .expect("should read the fixtures")
}

/// A sandbox that records every call before it passes it on: what reached the sandbox agent.
struct Recording<S> {
    inner: S,
    calls: RefCell<Vec<String>>,
}

impl<S> Recording<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn record(&self, call: String) {
        self.calls.borrow_mut().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl<S: Sandbox> Sandbox for Recording<S> {
    fn origin(&self) -> WorkspaceOrigin {
        self.inner.origin()
    }

    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        archive: A,
    ) -> Result<SeedResponse, SandboxError> {
        self.record(format!("seed {commit}"));
        self.inner.seed(commit, archive).await
    }

    async fn crates(&self) -> Result<CratesResponse, SandboxError> {
        self.record("crates".to_owned());
        self.inner.crates().await
    }

    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        body: A,
    ) -> Result<CrateResponse, SandboxError> {
        self.record(format!("install {}", krate.directory()));
        self.inner.install_crate(krate, body).await
    }

    async fn baseline(&self) -> Result<BaselineResponse, SandboxError> {
        self.record("baseline".to_owned());
        self.inner.baseline().await
    }

    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError> {
        self.record(format!("exec {}", request.argv.join(" ")));
        self.inner.exec(request).await
    }

    async fn job(&self, job: &JobId, wait_ms: u64) -> Result<JobStatus, SandboxError> {
        self.record(format!("job {job}"));
        self.inner.job(job, wait_ms).await
    }

    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError> {
        self.record(format!("read {}", request.path));
        self.inner.read(request).await
    }

    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError> {
        self.record(format!("write {}", request.path));
        self.inner.write(request).await
    }

    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError> {
        self.record("diff".to_owned());
        self.inner.diff(request).await
    }

    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError> {
        self.record("secret-scan".to_owned());
        self.inner.secret_scan(patch).await
    }
}

/// Every file under `dir`, as paths relative to it, in order.
fn files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).expect("should list a directory") {
            let path = entry.expect("should read an entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path
                    .strip_prefix(dir)
                    .expect("should be under the directory");
                found.push(relative.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_local_run_goes_from_triage_to_the_patch() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let output = OutputDir::new(out.path());
    let sandbox =
        Recording::new(HostSandbox::start(&fixture("repo")).expect("the sandbox should start"));

    let outcome = run_local(&inputs(), &sandbox, &output).expect("the run should run");

    assert_eq!(outcome.phase, Phase::Active(ActivePhase::HardGates));
    assert!(outcome.passed(), "the patch should pass: {outcome:?}");
    assert_eq!(outcome.failures, Vec::new(), "no command should fail");
    let Stop::Patch {
        iteration,
        key,
        final_diff,
    } = &outcome.stop
    else {
        panic!("the run should stop at the patch: {outcome:?}");
    };
    assert_eq!(*iteration, 1);
    assert_eq!(key, &format!("runs/{RUN}/context/patch-1.patch"));
    assert_eq!(final_diff.outcome, HardGateOutcome::Pass);

    // The artifacts follow the R2 layout. No hard gate ran, so `patches/` holds nothing: only
    // `Publishing` writes the final patch there.
    assert_eq!(
        files(&output.run_dir(&outcome.run_id)),
        vec![
            "context/patch-1.patch".to_owned(),
            "intent.json".to_owned(),
            "plans/1.json".to_owned(),
        ]
    );

    // The audit trail holds the decision records and one transition record per state change, in
    // one chain that the verifier walks against the head the run storage keeps.
    let trail = files(&output.audit_dir(&outcome.run_id));
    assert_eq!(
        trail
            .iter()
            .filter(|file| file.starts_with("decisions/"))
            .collect::<Vec<_>>(),
        ["decisions/1-triage.json", "decisions/2-plan.json"]
    );
    assert!(
        trail.contains(&"transitions/1.json".to_owned()),
        "the start should be a transition: {trail:?}"
    );
    assert!(outcome.trail.is_intact(), "{:?}", outcome.trail.findings);
    assert_eq!(
        outcome.trail.head.length,
        u64::try_from(trail.len()).expect("a small count")
    );
    let plan: serde_json::Value = serde_json::from_slice(
        &fs::read(output.artifact(&format!("runs/{RUN}/plans/1.json"))).expect("should read"),
    )
    .expect("the plan should be JSON");
    assert_eq!(plan["run_id"], RUN);
    assert_eq!(plan["files"], serde_json::json!(["src/lib.rs"]));

    // The patch changes src/lib.rs only, as git writes it.
    let patch = fs::read_to_string(output.artifact(key)).expect("should read the patch");
    assert!(
        patch.starts_with("diff --git a/src/lib.rs b/src/lib.rs\n"),
        "patch: {patch}"
    );
    assert!(
        patch.contains("\n+pub fn greet(name: &str) -> String {\n"),
        "patch: {patch}"
    );
    assert_eq!(patch.matches("diff --git").count(), 1, "patch: {patch}");

    // The run index and the run storage hold the state of the run.
    let row = output
        .index()
        .read(&outcome.run_id)
        .expect("should read the index")
        .expect("the run should have a row");
    assert_eq!(row.state, "HardGates");
    let store = FileStore::open(output.state(&outcome.run_id)).expect("should open the storage");
    let snapshot = store.load().expect("should load");
    assert_eq!(
        snapshot.run.as_ref().map(krixis_core::run::Run::phase),
        Some(Phase::Active(ActivePhase::HardGates))
    );
}

#[test]
fn a_denied_tool_call_never_reaches_the_sandbox() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let output = OutputDir::new(out.path());
    let sandbox =
        Recording::new(HostSandbox::start(&fixture("repo")).expect("the sandbox should start"));

    let outcome = run_local(&inputs(), &sandbox, &output).expect("the run should run");

    // The recorded Coder asks for `touch pwned` (no rule of the allowlist) and a write of
    // README.md (outside `allowed_paths`): the policy checks deny both.
    let calls = sandbox.calls();
    assert_eq!(
        calls,
        vec![
            "baseline".to_owned(),
            "read src/lib.rs".to_owned(),
            "write src/lib.rs".to_owned(),
            "exec grep -n greet src/lib.rs".to_owned(),
            "diff".to_owned(),
        ],
        "only the allowed calls should reach the sandbox, and no hard gate"
    );
    assert!(
        !sandbox.inner.workspace().join("pwned").exists(),
        "the denied command should not run"
    );
    assert!(
        !sandbox.inner.workspace().join("README.md").exists(),
        "the denied write should not happen"
    );
    let Stop::Patch { key, .. } = &outcome.stop else {
        panic!("the run should stop at the patch: {outcome:?}");
    };
    let patch = fs::read_to_string(output.artifact(key)).expect("should read the patch");
    assert!(
        !patch.contains("pwned") && !patch.contains("README.md"),
        "patch: {patch}"
    );

    // The Coder got each denial as the result of its call.
    let store = FileStore::open(output.state(&outcome.run_id)).expect("should open the storage");
    let snapshot = store.load().expect("should load");
    let coder = snapshot
        .conversation(Agent::Coder)
        .expect("the Coder should have a conversation");
    let messages = serde_json::to_value(coder.messages()).expect("should encode");
    let results: Vec<&serde_json::Value> = messages
        .as_array()
        .expect("the messages should be an array")
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .collect();
    for call in ["toolu_01LocalTouch", "toolu_01LocalReadme"] {
        let result = results
            .iter()
            .find(|block| block["tool_use_id"] == call)
            .unwrap_or_else(|| panic!("the Coder should get a result for {call}: {messages}"));
        assert_eq!(
            result["is_error"], true,
            "the result of {call} should be an error"
        );
        assert_eq!(
            result["content"],
            "The policy checks denied this tool call. It did not run."
        );
    }
}

#[test]
fn a_run_with_no_response_left_escalates() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let output = OutputDir::new(out.path());
    let sandbox = HostSandbox::start(&fixture("repo")).expect("the sandbox should start");
    let mut inputs = inputs();
    // The replies of the Architect only: the first call of the Coder finds no response.
    inputs.responses.truncate(2);
    inputs.config.run.retries.delay = DurationMs(10);

    let outcome = run_local(&inputs, &sandbox, &output).expect("the run should run");

    assert_eq!(
        outcome.phase,
        Phase::Escalated(EscalationReason::CommandRetries)
    );
    assert_eq!(outcome.stop, Stop::Ended);
    assert!(!outcome.passed(), "an escalated run should not pass");
    assert_eq!(
        outcome.failures.len(),
        3,
        "the call and its two retries should fail: {:?}",
        outcome.failures
    );
    assert!(
        !output
            .artifact(&format!("runs/{RUN}/context/patch-1.patch"))
            .exists(),
        "no patch should be taken"
    );
}

#[test]
fn a_second_run_in_the_same_output_is_refused() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let output = OutputDir::new(out.path());
    let first = HostSandbox::start(&fixture("repo")).expect("the sandbox should start");
    run_local(&inputs(), &first, &output).expect("the first run should run");
    let second = HostSandbox::start(&fixture("repo")).expect("the sandbox should start");

    let result = run_local(&inputs(), &second, &output);

    assert!(
        matches!(result, Err(LocalError::RunExists { .. })),
        "the second run should be refused: {result:?}"
    );
}

/// The inputs with a threshold of 256 bytes, below the size of `src/lib.rs`, so that the read of
/// the Architect is stored.
fn small_threshold() -> Inputs {
    let mut inputs = inputs();
    inputs.config.settings.output_limit = OutputLimit::new(256);
    inputs.config.settings.preview_limit = OutputLimit::new(64);
    inputs
}

/// The `tool_result` blocks of the conversation of `agent` in the run storage of `run`.
fn tool_results(output: &OutputDir, run: &krixis_core::id::RunId, agent: Agent) -> Vec<String> {
    let store = FileStore::open(output.state(run)).expect("should open the storage");
    let snapshot = store.load().expect("should load");
    let conversation = snapshot
        .conversation(agent)
        .expect("the agent should have a conversation");
    let messages = serde_json::to_value(conversation.messages()).expect("should encode");
    messages
        .as_array()
        .expect("the messages should be an array")
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block["content"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn a_long_tool_output_is_stored_under_the_output_directory_and_read_back_by_range() {
    // Arrange: a first run stores the read of the Architect, and gives its id.
    let probe_out = tempfile::tempdir().expect("should create the output directory");
    let probe = OutputDir::new(probe_out.path());
    let sandbox = HostSandbox::start(&fixture("repo")).expect("the sandbox should start");
    let outcome = run_local(&small_threshold(), &sandbox, &probe).expect("the run should run");
    let source = fs::read(fixture("repo/src/lib.rs")).expect("should read the fixture");
    let stored: Vec<String> = files(&probe.run_dir(&outcome.run_id))
        .into_iter()
        .filter(|file| file.starts_with("context/output-"))
        .collect();
    let read = stored
        .iter()
        .find(|file| {
            fs::read(probe.run_dir(&outcome.run_id).join(file)).ok() == Some(source.clone())
        })
        .unwrap_or_else(|| panic!("the read of src/lib.rs should be stored: {stored:?}"))
        .clone();
    let key = format!("runs/{RUN}/{read}");
    let range = pollster::block_on(probe.artifacts().get_range(&key, 0, 16))
        .expect("should read the range");
    assert_eq!(
        range,
        Some(StoredRange {
            offset: 0,
            bytes: source[..16].to_vec(),
            size: u64::try_from(source.len()).expect("a short file"),
        })
    );
    assert!(
        tool_results(&probe, &outcome.run_id, Agent::Architect)
            .iter()
            .any(|result| result.contains(&format!("is stored as `{read}`"))),
        "the Architect should read the preview: {:?}",
        tool_results(&probe, &outcome.run_id, Agent::Architect)
    );

    // Arrange: the same run, where the Architect reads the stored output back. The commands are
    // numbered in order, so the read keeps its id.
    let out = tempfile::tempdir().expect("should create the output directory");
    let output = OutputDir::new(out.path());
    let mut inputs = small_threshold();
    let retrieve: MessagesResponse = serde_json::from_value(serde_json::json!({
        "id": "msg_01LocalArchitectRetrieve",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-5-5",
        "content": [{
            "type": "tool_use",
            "id": "toolu_01LocalRetrieve",
            "name": "retrieve_context",
            "input": {"id": read, "offset": 16, "length": 32}
        }],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 1900, "output_tokens": 40}
    }))
    .expect("the response should decode");
    inputs.responses.insert(1, retrieve);
    let sandbox = HostSandbox::start(&fixture("repo")).expect("the sandbox should start");

    // Act
    let outcome = run_local(&inputs, &sandbox, &output).expect("the run should run");

    // Assert: the Architect read the 32 bytes from offset 16, and the run went on to the patch.
    let text = String::from_utf8(source[16..48].to_vec()).expect("the fixture is text");
    let size = source.len();
    assert!(
        tool_results(&output, &outcome.run_id, Agent::Architect).contains(&format!(
            "[krixis: bytes 16 to 48 of the {size} bytes of `{read}`. Read on from offset 48.]\n{text}"
        )),
        "the Architect should read the range"
    );
    assert!(
        outcome.passed(),
        "the run should reach the patch: {outcome:?}"
    );
}
