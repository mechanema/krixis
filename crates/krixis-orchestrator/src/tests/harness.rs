// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The ports of the tests, and the builders of a run.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use core::cell::{Cell, RefCell};

use krixis_agent::{MessagesResponse, ModelClient, ModelSettings, OutputLimit, PriceTable};
use krixis_core::decision::{Answer, QuestionKind, RubricVersion};
use krixis_core::gate::Gate;
use krixis_core::id::{CommandId, EventId, Login, RunId};
use krixis_core::run::{KillSwitch, Limits, Retries, RunConfig, Start};
use krixis_core::units::{Cost, DurationMs, Timestamp};
use krixis_decider::{
    Confidence, Context, DecideError, Decider, MockDecider, ModelAnswers, Question, QuestionId,
    Rubric, SystemOneRequest, SystemOneTransport, TransportError,
};
use krixis_policy::Calibrations;
use krixis_sandbox_agent::protocol::{
    BaselineResponse, Content, CrateResponse, CratesResponse, DiffRequest, ErrorCode, ExecRequest,
    HeldCrate, JobEnd, JobId, JobState, JobStatus, Output, ReadRequest, ReadResponse,
    SecretFinding, SecretScanResponse, SeedResponse, WriteRequest, WriteResponse,
};
use serde_json::{Value, json};

use crate::github::{
    GitHubError, GitHubWriter, ReadRequest as GitHubRead, RunBase, WriteDenied, WriteKind,
    WriteRequest as GitHubRequest, Written,
};
use crate::intent::{Intent, IntentIssue, IntentRepository};
use crate::lockfile::LockedCrate;
use crate::orchestrator::{Orchestrator, Ports, Report};
use crate::ports::{
    ArchiveError, ArchiveStream, ArtifactError, ArtifactStore, Clock, CrateRegistry,
    KillSwitchSource, RegistryError, Sandbox, SandboxError, Stored, StoredRange, SwitchError,
    WorkspaceOrigin,
};
use crate::settings::{GitHubWriteSettings, HardGateCommands, Rubrics, SandboxSettings, Settings};
use crate::shadow::Deciders;
use crate::store::{Commit, MemoryStore, RunStore, Snapshot, StoreError};
use crate::trail::{AuditTrail, MemoryTrail, StoredRecord, TrailError, Verification, verify};

/// The time of the first event of each test.
pub(crate) const T0: Timestamp = Timestamp(1_000_000);

/// The id of the run of the tests.
pub(crate) fn run_id() -> RunId {
    RunId::new("krixis-loop-test").expect("the test run id should be valid")
}

/// A clock that the test moves. With a tick, each read moves it on, like time spent on I/O.
#[derive(Debug)]
pub(crate) struct TestClock {
    now: Cell<Timestamp>,
    pub(crate) tick: Cell<DurationMs>,
}

impl TestClock {
    /// A clock at `now`, which moves `tick` forward at each read.
    pub(crate) const fn new(now: Timestamp, tick: DurationMs) -> Self {
        Self {
            now: Cell::new(now),
            tick: Cell::new(tick),
        }
    }

    pub(crate) fn set(&self, now: Timestamp) {
        self.now.set(now);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        let now = self.now.get();
        self.now.set(now.saturating_add(self.tick.get()));
        now
    }
}

/// Picks the commit that a [`FlakyStore`] fails, from the commit and the stored rows.
type Pick = Box<dyn Fn(&Commit, &Snapshot) -> bool>;

/// A storage that fails one commit, chosen by a predicate, the way an eviction cuts a wake after
/// an attempt ran and before its result was stored.
pub(crate) struct FlakyStore {
    inner: MemoryStore,
    fail: RefCell<Option<Pick>>,
}

impl FlakyStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            fail: RefCell::new(None),
        }
    }

    /// Fails the next commit that `predicate` picks, once.
    pub(crate) fn fail_once(&self, predicate: impl Fn(&Commit, &Snapshot) -> bool + 'static) {
        *self.fail.borrow_mut() = Some(Box::new(predicate));
    }
}

impl RunStore for FlakyStore {
    fn load(&self) -> Result<Snapshot, StoreError> {
        self.inner.load()
    }

    fn is_applied(&self, id: &EventId) -> Result<bool, StoreError> {
        self.inner.is_applied(id)
    }

    fn commit(&self, commit: &Commit) -> Result<(), StoreError> {
        let picked = self
            .fail
            .borrow()
            .as_ref()
            .map(|predicate| {
                self.inner
                    .load()
                    .map(|snapshot| predicate(commit, &snapshot))
            })
            .transpose()?
            .unwrap_or(false);
        if picked {
            *self.fail.borrow_mut() = None;
            return Err(StoreError::Backend("the object was evicted".to_owned()));
        }
        self.inner.commit(commit)
    }
}

/// An artifact store in memory, written once per key.
#[derive(Debug, Default)]
pub(crate) struct TestArtifacts {
    pub(crate) objects: RefCell<BTreeMap<String, Vec<u8>>>,
    /// Every write fails for a key that starts with one of these, the way R2 can be down.
    pub(crate) refused: RefCell<Vec<String>>,
    /// Every write, in order, with what it found: `created <key>` or `existing <key>`.
    pub(crate) writes: RefCell<Vec<String>>,
    /// Every ranged read, in order: `<key> <offset> <length>`.
    pub(crate) ranges: RefCell<Vec<String>>,
    /// Every copy, in order: `<from> <to>`.
    pub(crate) copies: RefCell<Vec<String>>,
}

impl TestArtifacts {
    pub(crate) fn keys(&self) -> Vec<String> {
        self.objects.borrow().keys().cloned().collect()
    }

    /// The bytes stored under `key`.
    pub(crate) fn get_bytes(&self, key: &str) -> Vec<u8> {
        pollster::block_on(self.get(key))
            .expect("the store should read")
            .unwrap_or_else(|| panic!("{key} should be stored"))
    }

    pub(crate) fn json(&self, key: &str) -> Value {
        let objects = self.objects.borrow();
        let body = objects.get(key).expect("the artifact should be stored");
        serde_json::from_slice(body).expect("the artifact should be JSON")
    }
}

impl ArtifactStore for TestArtifacts {
    async fn put(&self, key: &str, body: Vec<u8>) -> Result<Stored, ArtifactError> {
        if self
            .refused
            .borrow()
            .iter()
            .any(|prefix| key.starts_with(prefix.as_str()))
        {
            return Err(ArtifactError(format!("cannot write {key}: R2 is down")));
        }
        let mut objects = self.objects.borrow_mut();
        if objects.contains_key(key) {
            self.writes.borrow_mut().push(format!("existing {key}"));
            return Ok(Stored::Existing);
        }
        objects.insert(key.to_owned(), body);
        self.writes.borrow_mut().push(format!("created {key}"));
        Ok(Stored::Created)
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, ArtifactError> {
        Ok(self.objects.borrow().get(key).cloned())
    }

    async fn get_range(
        &self,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Result<Option<StoredRange>, ArtifactError> {
        self.ranges
            .borrow_mut()
            .push(format!("{key} {offset} {length}"));
        let objects = self.objects.borrow();
        let Some(body) = objects.get(key) else {
            return Ok(None);
        };
        let size = body.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(size);
        let end = start
            .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
            .min(size);
        Ok(Some(StoredRange {
            offset: u64::try_from(start).expect("a short body"),
            bytes: body[start..end].to_vec(),
            size: u64::try_from(size).expect("a short body"),
        }))
    }

    /// A read of `from` and a write of `to`, as [`put`](Self::put) records it: R2 streams the
    /// copy, a test needs no stream.
    async fn copy(&self, from: &str, to: &str) -> Result<Option<Stored>, ArtifactError> {
        self.copies.borrow_mut().push(format!("{from} {to}"));
        if self.objects.borrow().contains_key(to) {
            self.writes.borrow_mut().push(format!("existing {to}"));
            return Ok(Some(Stored::Existing));
        }
        let Some(body) = self.objects.borrow().get(from).cloned() else {
            return Ok(None);
        };
        self.put(to, body).await.map(Some)
    }
}

/// A sandbox agent in memory. A command exits 0 unless its program is in `failing`; a job is
/// found again by its id, as the real agent does.
#[derive(Debug, Default)]
pub(crate) struct TestSandbox {
    /// The files of the workspace.
    pub(crate) files: RefCell<BTreeMap<String, String>>,
    /// The files of the base commit that the seed wrote, such as `Cargo.lock`: a read finds
    /// them, and no patch holds them, as the baseline does.
    pub(crate) base_files: RefCell<BTreeMap<String, String>>,
    /// Every call, in order, such as `exec cmd-4` or `write src/lib.rs`.
    pub(crate) calls: RefCell<Vec<String>>,
    /// The jobs, by id.
    jobs: RefCell<BTreeMap<JobId, JobStatus>>,
    /// The programs whose commands exit 1.
    pub(crate) failing: RefCell<Vec<String>>,
    /// The standard output of the commands of a program, instead of `ran <argv>`.
    pub(crate) stdout: RefCell<BTreeMap<String, String>>,
    /// Whether a new job still runs when `exec` returns: the next poll finds it finished.
    pub(crate) long_jobs: Cell<bool>,
    /// The patches that the secret scan read, in order.
    pub(crate) scanned: RefCell<Vec<Vec<u8>>>,
    /// What the secret scanner finds in every patch.
    pub(crate) secrets: RefCell<Vec<SecretFinding>>,
    /// Whether the secret scanner gives no verdict.
    pub(crate) scanner_down: Cell<bool>,
    /// Whether the workspace starts empty, as in the Container: the loop then seeds it. The tests
    /// default to a workspace that the host seeded.
    pub(crate) empty: Cell<bool>,
    /// The tarballs that the seed read, in order, with their commit.
    pub(crate) seeded: RefCell<Vec<(String, Vec<u8>)>>,
    /// The boot id that the seed answers, when it is not [`TestSandbox::BOOT_ID`].
    pub(crate) seed_boot: RefCell<Option<String>>,
    /// The `max_bytes` of every diff request, in order.
    pub(crate) diff_limits: RefCell<Vec<Option<u64>>>,
    /// Whether the agent ignores the limit of a diff request: it sends one byte more.
    pub(crate) ignores_diff_limit: Cell<bool>,
    /// The crates of the crate directory: their checksum, by directory (issue #51).
    pub(crate) crates: RefCell<BTreeMap<String, String>>,
    /// The bodies of the crates that the sandbox took, by directory.
    pub(crate) crate_bodies: RefCell<BTreeMap<String, Vec<u8>>>,
    /// The boot id that the crate calls answer, when it is not [`TestSandbox::BOOT_ID`].
    pub(crate) crate_boot: RefCell<Option<String>>,
    /// The directories of the crates that the agent refuses.
    pub(crate) refused_crates: RefCell<BTreeSet<String>>,
}

impl TestSandbox {
    pub(crate) const BOOT_ID: &'static str = "boot-1";

    fn crate_boot_id(&self) -> String {
        self.crate_boot
            .borrow()
            .clone()
            .unwrap_or_else(|| Self::BOOT_ID.to_owned())
    }

    /// The calls whose text starts with `prefix`.
    pub(crate) fn calls_of(&self, prefix: &str) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn finished(&self, request: &ExecRequest) -> JobState {
        let failing = request
            .argv
            .first()
            .is_some_and(|program| self.failing.borrow().contains(program));
        let stdout = request
            .argv
            .first()
            .and_then(|program| self.stdout.borrow().get(program).cloned())
            .unwrap_or_else(|| format!("ran {}", request.argv.join(" ")));
        JobState::Finished {
            end: JobEnd::Exited {
                code: i32::from(failing),
            },
            stdout: output(&stdout),
            stderr: output(""),
        }
    }
}

fn output(text: &str) -> Output {
    Output {
        content: Content::text(text),
        truncated: false,
        total_bytes: u64::try_from(text.len()).expect("the output should be short"),
    }
}

impl Sandbox for TestSandbox {
    fn origin(&self) -> WorkspaceOrigin {
        if self.empty.get() {
            WorkspaceOrigin::Empty
        } else {
            WorkspaceOrigin::Host
        }
    }

    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        mut archive: A,
    ) -> Result<SeedResponse, SandboxError> {
        self.calls.borrow_mut().push(format!("seed {commit}"));
        let mut bytes = Vec::new();
        loop {
            match archive.next_chunk().await {
                Ok(Some(chunk)) => bytes.extend(chunk),
                Ok(None) => break,
                Err(error) => {
                    return Err(SandboxError::Agent {
                        code: ErrorCode::InvalidRequest,
                        message: format!("cannot read the tarball: {error}"),
                    });
                }
            }
        }
        let size = u64::try_from(bytes.len()).expect("the tarball should be short");
        self.seeded.borrow_mut().push((commit.to_owned(), bytes));
        Ok(SeedResponse {
            boot_id: self
                .seed_boot
                .borrow()
                .clone()
                .unwrap_or_else(|| Self::BOOT_ID.to_owned()),
            commit: commit.to_owned(),
            files: 1,
            directories: 0,
            symlinks: 0,
            bytes: size,
        })
    }

    async fn crates(&self) -> Result<CratesResponse, SandboxError> {
        self.calls.borrow_mut().push("crates".to_owned());
        Ok(CratesResponse {
            boot_id: self.crate_boot_id(),
            crates: self
                .crates
                .borrow()
                .iter()
                .map(|(directory, checksum)| HeldCrate {
                    directory: directory.clone(),
                    checksum: checksum.clone(),
                })
                .collect(),
        })
    }

    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        mut body: A,
    ) -> Result<CrateResponse, SandboxError> {
        let directory = krate.directory();
        self.calls.borrow_mut().push(format!("install {directory}"));
        // As the transport of the Worker: an error of the body aborts the request.
        let mut bytes = Vec::new();
        loop {
            match body.next_chunk().await {
                Ok(Some(chunk)) => bytes.extend(chunk),
                Ok(None) => break,
                Err(error) => {
                    return Err(SandboxError::Unreachable(format!(
                        "the body of the request failed: {error}"
                    )));
                }
            }
        }
        if self.refused_crates.borrow().contains(&directory) {
            return Err(SandboxError::Agent {
                code: ErrorCode::InvalidArchive,
                message: "the crate holds an entry that the agent does not extract".to_owned(),
            });
        }
        let size = u64::try_from(bytes.len()).expect("the crate should be short");
        self.crates
            .borrow_mut()
            .insert(directory.clone(), krate.checksum.clone());
        self.crate_bodies
            .borrow_mut()
            .insert(directory.clone(), bytes);
        Ok(CrateResponse {
            boot_id: self.crate_boot_id(),
            directory,
            checksum: krate.checksum.clone(),
            bytes: size,
            held: false,
        })
    }

    async fn baseline(&self) -> Result<BaselineResponse, SandboxError> {
        self.calls.borrow_mut().push("baseline".to_owned());
        Ok(BaselineResponse {
            boot_id: Self::BOOT_ID.to_owned(),
            tree: "tree-0".to_owned(),
        })
    }

    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError> {
        self.calls.borrow_mut().push(format!(
            "exec {} {}",
            request.job_id,
            request.argv.join(" ")
        ));
        let mut jobs = self.jobs.borrow_mut();
        if let Some(status) = jobs.get(&request.job_id) {
            return Ok(status.clone());
        }
        let state = if self.long_jobs.get() {
            JobState::Running
        } else {
            self.finished(request)
        };
        let status = JobStatus {
            job_id: request.job_id.clone(),
            boot_id: Self::BOOT_ID.to_owned(),
            elapsed_ms: 2_000,
            state,
        };
        jobs.insert(request.job_id.clone(), status.clone());
        drop(jobs);
        if self.long_jobs.get() {
            // The next poll finds the job finished.
            let finished = JobStatus {
                state: self.finished(request),
                ..status.clone()
            };
            self.jobs
                .borrow_mut()
                .insert(request.job_id.clone(), finished);
        }
        Ok(status)
    }

    async fn job(&self, job: &JobId, _wait_ms: u64) -> Result<JobStatus, SandboxError> {
        self.calls.borrow_mut().push(format!("poll {job}"));
        self.jobs
            .borrow()
            .get(job)
            .cloned()
            .ok_or_else(|| SandboxError::Agent {
                code: ErrorCode::JobNotFound,
                message: format!("no job {job}"),
            })
    }

    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError> {
        self.calls
            .borrow_mut()
            .push(format!("read {}", request.path));
        let files = self.files.borrow();
        let base_files = self.base_files.borrow();
        let text = files
            .get(&request.path)
            .or_else(|| base_files.get(&request.path))
            .ok_or_else(|| SandboxError::Agent {
                code: ErrorCode::NotFound,
                message: format!("{} does not exist", request.path),
            })?;
        Ok(ReadResponse {
            path: request.path.clone(),
            size: u64::try_from(text.len()).expect("the file should be short"),
            truncated: false,
            content: Content::text(text.clone()),
        })
    }

    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError> {
        self.calls
            .borrow_mut()
            .push(format!("write {}", request.path));
        let bytes = request
            .content
            .to_bytes()
            .expect("the content should decode");
        let mut text = String::from_utf8(bytes).expect("the content should be text");
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let written = u64::try_from(text.len()).expect("the file should be short");
        self.files.borrow_mut().insert(request.path.clone(), text);
        Ok(WriteResponse {
            path: request.path.clone(),
            bytes_written: written,
        })
    }

    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError> {
        self.calls.borrow_mut().push("diff".to_owned());
        self.diff_limits.borrow_mut().push(request.max_bytes);
        if self.ignores_diff_limit.get() {
            let limit = request.max_bytes.expect("the loop should send a limit");
            let size = usize::try_from(limit).expect("a small limit") + 1;
            return Ok(vec![b'+'; size]);
        }
        let patch: String = self
            .files
            .borrow()
            .iter()
            .map(|(path, text)| new_file(path, text))
            .collect();
        Ok(patch.into_bytes())
    }

    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError> {
        self.calls.borrow_mut().push("secret-scan".to_owned());
        self.scanned.borrow_mut().push(patch);
        if self.scanner_down.get() {
            return Err(SandboxError::Agent {
                code: ErrorCode::SecretScanFailed,
                message: "the secret scanner exited with code 1".to_owned(),
            });
        }
        Ok(SecretScanResponse {
            boot_id: Self::BOOT_ID.to_owned(),
            elapsed_ms: 1_000,
            added_lines: 1,
            findings: self.secrets.borrow().clone(),
            refused: Vec::new(),
        })
    }
}

/// The section of a patch that adds `path` with `text`, as `git diff --binary --full-index` writes
/// it: every file of the fake workspace is new against the baseline.
fn new_file(path: &str, text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let range = match lines.len() {
        1 => "1".to_owned(),
        count => format!("1,{count}"),
    };
    let body: String = lines.iter().map(|line| format!("+{line}\n")).collect();
    format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\nindex {}..{}\n--- /dev/null\n\
         +++ b/{path}\n@@ -0,0 +{range} @@\n{body}",
        "0".repeat(40),
        "2".repeat(40)
    )
}

/// A decider whose every call fails, like a Decision Model that cannot be reached.
#[derive(Debug)]
pub(crate) struct DownDecider {
    provider: krixis_core::decision::ProviderRef,
    pub(crate) calls: Cell<u32>,
}

impl DownDecider {
    pub(crate) fn new() -> Self {
        Self {
            provider: krixis_core::decision::ProviderRef::new("down", "down", "1"),
            calls: Cell::new(0),
        }
    }
}

impl Decider for DownDecider {
    fn provider(&self) -> &krixis_core::decision::ProviderRef {
        &self.provider
    }

    async fn decide(
        &self,
        _rubric: &Rubric,
        _context: &Context,
    ) -> Result<ModelAnswers, DecideError> {
        self.calls.set(self.calls.get() + 1);
        Err(DecideError::Transport(TransportError::new(
            "the Decision Model cannot be reached",
        )))
    }
}

/// One write that the GitHub port of the tests received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitHubCall {
    /// The idempotency key of the command.
    pub(crate) key: CommandId,
    /// The kind of write.
    pub(crate) kind: WriteKind,
    /// The managed repository of the run.
    pub(crate) managed: String,
    /// The issue of the comment.
    pub(crate) issue: Option<u64>,
    /// The text of the comment.
    pub(crate) body: Option<String>,
}

/// The commit that the base of the tests resolves to.
pub(crate) const BASE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The tarball of the tests, in two chunks.
pub(crate) const TARBALL: [&[u8]; 2] = [b"gzip ", b"tarball"];

/// A push that [`TestGitHub`] received: its key, its patch, its base and the time of the attempt.
pub(crate) type Pushed = (CommandId, Vec<u8>, RunBase, Timestamp);

/// A pull request that [`TestGitHub`] received: its key, its base branch, whether it is a draft,
/// its title and its description.
pub(crate) type Opened = (CommandId, String, bool, String, String);

/// The archive of [`TestGitHub`].
#[derive(Debug)]
pub(crate) struct TestArchive(VecDeque<Vec<u8>>);

impl ArchiveStream for TestArchive {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        Ok(self.0.pop_front())
    }
}

/// The GitHub port of the tests: it records each write, and posts a comment once per idempotency
/// key, as the client does with the marker of the command. The denials queued first answer the
/// first writes. Its reads resolve the base to `main` at [`BASE_COMMIT`], its archive is
/// [`TARBALL`], and the repository has no gate file unless a test sets one.
#[derive(Debug, Default)]
pub(crate) struct TestGitHub {
    calls: RefCell<Vec<GitHubCall>>,
    posted: RefCell<BTreeSet<CommandId>>,
    denials: RefCell<VecDeque<String>>,
    /// The reads, in order: `resolve <branch> <commit>`, `archive <commit>` and
    /// `hard-gates <commit>`.
    pub(crate) reads: RefCell<Vec<String>>,
    /// The gate file of the repository at every commit (issue #88): `None`, the default, when the
    /// repository has none.
    pub(crate) hard_gate_file: RefCell<Option<Vec<u8>>>,
    /// The pushes, by idempotency key: the patch and the base of each attempt.
    pub(crate) pushes: RefCell<Vec<Pushed>>,
    /// The pull requests, by idempotency key: the base branch, the draft flag, the title and the
    /// body of each attempt.
    pub(crate) pull_requests: RefCell<Vec<Opened>>,
}

impl TestGitHub {
    /// The writes received so far.
    pub(crate) fn calls(&self) -> Vec<GitHubCall> {
        self.calls.borrow().clone()
    }

    /// The comments posted: one per idempotency key.
    pub(crate) fn posted(&self) -> usize {
        self.posted.borrow().len()
    }

    /// Denies the next write with `reason`, as the check point does.
    pub(crate) fn deny_next(&self, reason: &str) {
        self.denials.borrow_mut().push_back(reason.to_owned());
    }
}

impl GitHubWriter for TestGitHub {
    type Archive = TestArchive;

    async fn resolve_base(
        &self,
        _request: &GitHubRead<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        _now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        self.reads.borrow_mut().push(format!(
            "resolve {} {}",
            branch.unwrap_or("-"),
            commit.unwrap_or("-")
        ));
        Ok(RunBase {
            branch: branch.unwrap_or("main").to_owned(),
            commit: commit.unwrap_or(BASE_COMMIT).to_owned(),
        })
    }

    async fn archive(
        &self,
        _request: &GitHubRead<'_>,
        commit: &str,
        _now: Timestamp,
    ) -> Result<Self::Archive, GitHubError> {
        self.reads.borrow_mut().push(format!("archive {commit}"));
        Ok(TestArchive(
            TARBALL.iter().map(|chunk| chunk.to_vec()).collect(),
        ))
    }

    async fn hard_gate_file(
        &self,
        _request: &GitHubRead<'_>,
        commit: &str,
        _now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        self.reads.borrow_mut().push(format!("hard-gates {commit}"));
        Ok(self.hard_gate_file.borrow().clone())
    }

    async fn write(
        &self,
        request: &GitHubRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        if let Some(push) = &request.push {
            self.pushes.borrow_mut().push((
                request.key,
                push.patch.to_vec(),
                push.base.clone(),
                now,
            ));
        }
        if let Some(pull) = request.pull_request {
            self.pull_requests.borrow_mut().push((
                request.key,
                request.base.unwrap_or_default().to_owned(),
                matches!(
                    request.write,
                    krixis_core::run::GitHubWrite::OpenPullRequest { draft: true }
                ),
                pull.title.clone(),
                pull.body.clone(),
            ));
        }
        self.calls.borrow_mut().push(GitHubCall {
            key: request.key,
            kind: WriteKind::from(request.write),
            managed: request.managed.full_name(),
            issue: request.comment.map(|comment| comment.issue),
            body: request.comment.map(|comment| comment.body.to_owned()),
        });
        if let Some(reason) = self.denials.borrow_mut().pop_front() {
            return Err(GitHubError::Denied(WriteDenied(reason)));
        }
        if self.posted.borrow_mut().insert(request.key) {
            Ok(Written::Created)
        } else {
            Ok(Written::Found)
        }
    }
}

/// The kill switch of the tests: off until the test sets it. The values of `script` come first,
/// one per read, then `state` at every read.
#[derive(Debug)]
pub(crate) struct TestSwitch {
    state: RefCell<Result<KillSwitch, SwitchError>>,
    script: RefCell<VecDeque<Result<KillSwitch, SwitchError>>>,
    /// The number of reads so far.
    pub(crate) reads: Cell<u32>,
}

impl Default for TestSwitch {
    fn default() -> Self {
        Self {
            state: RefCell::new(Ok(KillSwitch::Off)),
            script: RefCell::new(VecDeque::new()),
            reads: Cell::new(0),
        }
    }
}

impl TestSwitch {
    /// Sets the switch, as an operator does, or makes it unreadable.
    pub(crate) fn set(&self, state: Result<KillSwitch, SwitchError>) {
        *self.state.borrow_mut() = state;
    }

    /// Answers the next reads with `values`, in order, before the state.
    pub(crate) fn script(&self, values: impl IntoIterator<Item = Result<KillSwitch, SwitchError>>) {
        self.script.borrow_mut().extend(values);
    }
}

impl KillSwitchSource for TestSwitch {
    async fn read(&self) -> Result<KillSwitch, SwitchError> {
        self.reads.set(self.reads.get() + 1);
        let next = self.script.borrow_mut().pop_front();
        next.unwrap_or_else(|| self.state.borrow().clone())
    }
}

/// An audit trail that fails every append while it is down, the way R2 can be.
#[derive(Default)]
pub(crate) struct FlakyTrail {
    inner: MemoryTrail,
    down: Cell<bool>,
}

impl FlakyTrail {
    /// Fails every append from now, or no more.
    pub(crate) fn set_down(&self, down: bool) {
        self.down.set(down);
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        self.inner.keys()
    }

    pub(crate) fn body(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.body(key)
    }
}

impl AuditTrail for FlakyTrail {
    async fn append(&self, key: &str, body: &[u8]) -> Result<(), TrailError> {
        if self.down.get() {
            return Err(TrailError::Backend("R2 is down".to_owned()));
        }
        self.inner.append(key, body).await
    }

    async fn list(&self, run: &RunId) -> Result<Vec<StoredRecord>, TrailError> {
        self.inner.list(run).await
    }
}

/// A run with its ports.
/// The registry of the crates of the tests (issue #51): the body of each crate, by directory.
#[derive(Debug, Default)]
pub(crate) struct TestRegistry {
    /// The `.crate` files, by directory: `<name>-<version>`.
    pub(crate) bodies: RefCell<BTreeMap<String, Vec<u8>>>,
    /// The status that the next download of a crate answers instead of its body, by directory:
    /// once, then the body.
    pub(crate) statuses: RefCell<BTreeMap<String, u16>>,
    /// The crates whose body stops after its first chunk, by directory.
    pub(crate) cut: RefCell<BTreeSet<String>>,
    /// The URL of each download, in order.
    pub(crate) downloads: RefCell<Vec<String>>,
}

impl TestRegistry {
    /// Adds the crate `name` at `version`, whose `.crate` file is `body`, and returns it as the
    /// lockfile lists it.
    pub(crate) fn add(&self, name: &str, version: &str, body: &[u8]) -> LockedCrate {
        let krate = LockedCrate {
            name: name.to_owned(),
            version: version.to_owned(),
            checksum: crate::trail::hash(body),
        };
        self.bodies
            .borrow_mut()
            .insert(krate.directory(), body.to_vec());
        krate
    }
}

/// One download of [`TestRegistry`]: its body in chunks of 4 bytes, or an error.
#[derive(Debug)]
pub(crate) struct TestDownload(VecDeque<Result<Vec<u8>, ArchiveError>>);

impl ArchiveStream for TestDownload {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        self.0.pop_front().transpose()
    }
}

impl CrateRegistry for TestRegistry {
    type Download = TestDownload;

    async fn download(&self, krate: &LockedCrate) -> Result<TestDownload, RegistryError> {
        let directory = krate.directory();
        self.downloads
            .borrow_mut()
            .push(crate::prefetch::download_url(krate));
        if let Some(status) = self.statuses.borrow_mut().remove(&directory) {
            return Err(RegistryError::Status(status));
        }
        let body = self
            .bodies
            .borrow()
            .get(&directory)
            .cloned()
            .ok_or(RegistryError::Status(404))?;
        let mut chunks: VecDeque<Result<Vec<u8>, ArchiveError>> =
            body.chunks(4).map(|chunk| Ok(chunk.to_vec())).collect();
        if self.cut.borrow().contains(&directory) {
            chunks.truncate(1);
            chunks.push_back(Err(ArchiveError(
                "the stream of the response failed".to_owned(),
            )));
        }
        Ok(TestDownload(chunks))
    }
}

/// The model version that [`TestShadow`] names in its replies.
pub(crate) const SHADOW_MODEL_VERSION: &str = "clef-flash-test";

/// A shadow decider of the System One API (issue #95). It answers each question of a request with
/// a probability of yes of 0.9, in the shape of the raw output schema of Clef, or fails every call
/// while it is down. It keeps each request. No test calls a model.
#[derive(Debug, Default)]
pub(crate) struct TestShadow {
    pub(crate) down: Cell<bool>,
    pub(crate) requests: RefCell<Vec<SystemOneRequest>>,
}

impl SystemOneTransport for TestShadow {
    async fn evaluate(&self, request: &SystemOneRequest) -> Result<String, TransportError> {
        self.requests.borrow_mut().push(request.clone());
        if self.down.get() {
            return Err(TransportError::new("Workers AI cannot be reached"));
        }
        let answers: serde_json::Map<String, Value> = request.body["questions"]
            .as_object()
            .expect("the request should hold its questions")
            .keys()
            .map(|id| (id.clone(), json!({"type": "noul", "noul": 0.9})))
            .collect();
        Ok(json!({
            "model": SHADOW_MODEL_VERSION,
            "answers": answers,
            "usage": {"input_tokens": 600, "output_tokens": 0}
        })
        .to_string())
    }
}

pub(crate) struct Harness<M, D> {
    pub(crate) store: FlakyStore,
    pub(crate) model: M,
    pub(crate) sandbox: TestSandbox,
    pub(crate) decider: D,
    pub(crate) artifacts: TestArtifacts,
    pub(crate) clock: TestClock,
    pub(crate) github: TestGitHub,
    pub(crate) switch: TestSwitch,
    pub(crate) trail: FlakyTrail,
    pub(crate) registry: TestRegistry,
    pub(crate) shadow: TestShadow,
    pub(crate) settings: Settings,
}

impl<M: ModelClient, D: Decider> Harness<M, D> {
    pub(crate) fn new(model: M, decider: D) -> Self {
        Self {
            store: FlakyStore::new(),
            model,
            sandbox: TestSandbox::default(),
            decider,
            artifacts: TestArtifacts::default(),
            clock: TestClock::new(T0, DurationMs::ZERO),
            github: TestGitHub::default(),
            switch: TestSwitch::default(),
            trail: FlakyTrail::default(),
            registry: TestRegistry::default(),
            shadow: TestShadow::default(),
            settings: settings(),
        }
    }

    /// The loop over the ports of the harness. A new one is a new instance of the Durable Object:
    /// it reads everything from the storage.
    pub(crate) fn orchestrator(
        &self,
    ) -> Orchestrator<
        '_,
        FlakyStore,
        M,
        TestSandbox,
        D,
        TestArtifacts,
        TestClock,
        TestGitHub,
        TestSwitch,
        FlakyTrail,
        TestRegistry,
        TestShadow,
    > {
        Orchestrator::new(
            Ports {
                store: &self.store,
                model: &self.model,
                sandbox: &self.sandbox,
                decider: &self.decider,
                artifacts: &self.artifacts,
                clock: &self.clock,
                github: &self.github,
                switch: &self.switch,
                trail: &self.trail,
                registry: &self.registry,
                shadow: &self.shadow,
            },
            &self.settings,
        )
    }

    /// Starts the run with `config`.
    pub(crate) fn start(&self, config: RunConfig) -> Report {
        self.start_with(intent(), config)
    }

    /// Starts the run of `intent` with `config`.
    pub(crate) fn start_with(&self, intent: Intent, config: RunConfig) -> Report {
        pollster::block_on(self.orchestrator().start(
            EventId::new("delivery-1"),
            intent,
            run_start(config),
        ))
        .expect("the run should start")
    }

    /// One wake, as the alarm runs it.
    pub(crate) fn wake(&self) -> Report {
        pollster::block_on(self.orchestrator().wake()).expect("the wake should store")
    }

    /// Wakes the run at each alarm, moving the clock to it, until no alarm is set. Returns the
    /// reports of the wakes.
    pub(crate) fn run_to_rest(&self) -> Vec<Report> {
        let mut reports = Vec::new();
        for _ in 0..200 {
            let Some(due) = self
                .orchestrator()
                .next_alarm()
                .expect("the storage should load")
            else {
                return reports;
            };
            if due > self.clock.now() {
                self.clock.set(due);
            }
            reports.push(self.wake());
        }
        panic!("the run should come to rest within 200 wakes");
    }

    pub(crate) fn clock_now(&self) -> Timestamp {
        self.clock.now()
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        self.store.load().expect("the storage should load")
    }

    /// What the verifier finds in the trail of the run, against the head that the storage holds.
    pub(crate) fn verify_trail(&self) -> Verification {
        let records =
            pollster::block_on(self.trail.list(&run_id())).expect("the trail should list");
        verify(&run_id(), &records, Some(&self.snapshot().chain))
    }
}

/// The settings of the tests: generous limits, every gate configured, and a final diff gate that
/// passes every patch.
pub(crate) fn settings() -> Settings {
    Settings {
        model: ModelSettings {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 1_000,
            effort: None,
        },
        // One unit of cost per token.
        prices: PriceTable {
            input: Cost(1_000_000),
            output: Cost(1_000_000),
            cache_write_5m: Cost(1_000_000),
            cache_write_1h: Cost(1_000_000),
            cache_read: Cost(1_000_000),
        },
        decider_estimate: Cost(10),
        decider: None,
        deciders: Deciders::default(),
        prompt_margin_bytes: 10_000,
        output_limit: OutputLimit::new(4_096),
        preview_limit: OutputLimit::new(1_024),
        context_limit: OutputLimit::new(4_096),
        sandbox: SandboxSettings {
            timeout_ms: 60_000,
            wait_ms: 1_000,
            poll_interval_ms: 5_000,
            stdout_limit: None,
            stderr_limit: None,
            read_max_bytes: None,
            diff_max_bytes: None,
            archive_max_bytes: crate::settings::DEFAULT_ARCHIVE_MAX_BYTES,
            prefetch: crate::settings::PrefetchSettings::default(),
            cost_per_second: Cost(1),
        },
        hard_gates: HardGateCommands {
            format: Some(argv(&["cargo", "fmt", "--all", "--", "--check"])),
            lint: Some(argv(&["cargo", "clippy", "--", "-D", "warnings"])),
            tests: Some(argv(&["cargo", "test"])),
        },
        rubrics: rubrics(),
        calibrations: Calibrations::new(),
        max_commands_per_wake: 100,
        max_wake_ms: 5 * 60 * 1_000,
        github: GitHubWriteSettings::default(),
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// The intent of the run.
pub(crate) fn intent() -> Intent {
    Intent {
        run_id: run_id(),
        title: "Add a greet function".to_owned(),
        body: "Add `greet(name)` to the library, with a test.".to_owned(),
        allowed_paths: vec!["src/**".to_owned(), "tests/**".to_owned()],
        forbidden_paths: Vec::new(),
        overrides: Vec::new(),
        repository: Some(IntentRepository {
            owner: "mechanema".to_owned(),
            name: "krixis".to_owned(),
        }),
        issue: Some(IntentIssue { number: 14 }),
        base: None,
    }
}

/// The limits of the tests: a large budget, one day of active time, two retries.
pub(crate) fn config() -> RunConfig {
    RunConfig {
        limits: Limits::new(Cost(1_000_000_000_000), DurationMs::from_days(1)),
        retries: Retries {
            max: 2,
            delay: DurationMs(1_000),
        },
        kill_switch_interval: DurationMs(60_000),
        clarification_deadline: RunConfig::DEFAULT_CLARIFICATION_DEADLINE,
        github_writes: false,
    }
}

/// The start of the run with `config`.
pub(crate) fn run_start(config: RunConfig) -> Start {
    Start {
        run_id: run_id(),
        requester: Login::new("requester"),
        config,
    }
}

fn question(id: &str, expected: bool, blocking: bool) -> Question {
    Question {
        id: QuestionId::try_from(id).expect("the question id should be valid"),
        text: format!("Question {id}?"),
        kind: QuestionKind::Predicate { expected },
        blocking,
    }
}

fn rubric(gate: Gate, pass_mark: Option<u8>, questions: Vec<Question>) -> Rubric {
    Rubric {
        gate,
        version: RubricVersion::try_from(1).expect("1 should be a rubric version"),
        pass_mark,
        questions,
    }
}

/// The rubrics of the tests, with the questions that the tables of section 7 name.
pub(crate) fn rubrics() -> Rubrics {
    Rubrics {
        triage: Some(rubric(
            Gate::Triage,
            None,
            vec![
                question("TRIAGE-01", false, false),
                question("TRIAGE-02", true, false),
                question("TRIAGE-03", true, true),
            ],
        )),
        plan: Some(rubric(
            Gate::Plan,
            Some(85),
            vec![
                question("PLAN-01", true, true),
                question("PLAN-02", true, true),
            ],
        )),
        tool_watchdog: Some(rubric(
            Gate::ToolWatchdog,
            None,
            vec![question("WATCH-01", true, true)],
        )),
        pr_review: Some(rubric(
            Gate::PrReview,
            None,
            vec![
                question("REVIEW-01", true, true),
                question("SEC-01", false, true),
                question("FIX-01", true, false),
            ],
        )),
    }
}

/// A decider whose every answer meets its question, confidently.
pub(crate) fn confident_decider() -> MockDecider {
    MockDecider::meeting(confidence(0.95))
}

/// A decider whose every answer meets its question, except `question`, answered `answer`.
pub(crate) fn decider_with(question: &str, answer: bool, at: f64) -> MockDecider {
    confident_decider().with_answer(
        QuestionId::try_from(question).expect("the question id should be valid"),
        Answer::Predicate(answer),
        confidence(at),
    )
}

fn confidence(value: f64) -> Confidence {
    Confidence::try_from(value).expect("the value should be a confidence")
}

/// A reply of the model that calls one tool.
pub(crate) fn tool_use(id: &str, name: &str, input: Value) -> MessagesResponse {
    serde_json::from_value(json!({
        "id": format!("msg_{id}"),
        "model": "claude-opus-5-5",
        "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 100, "output_tokens": 10}
    }))
    .expect("the reply should decode")
}

/// The reply of the Architect that submits its plan.
pub(crate) fn submit_plan(id: &str) -> MessagesResponse {
    tool_use(
        id,
        "submit_plan",
        json!({
            "summary": "Add greet to src/lib.rs, with a test.",
            "steps": [{"description": "Write greet.", "files": ["src/lib.rs"]}],
            "files": ["src/lib.rs"],
            "tests": ["greet returns a greeting"],
            "acceptance": ["cargo test passes"]
        }),
    )
}

/// The reply of the Coder that writes `path`.
pub(crate) fn write_file(id: &str, path: &str, content: &str) -> MessagesResponse {
    tool_use(id, "write_file", json!({"path": path, "content": content}))
}

/// The reply of the Coder that ends its turn.
pub(crate) fn finish_coding(id: &str) -> MessagesResponse {
    tool_use(id, "finish_coding", json!({"summary": "Added greet."}))
}

/// The reply of the Critic that approves the patch.
pub(crate) fn approve(id: &str) -> MessagesResponse {
    tool_use(
        id,
        "submit_review",
        json!({"outcome": "approve", "comments": "The patch follows the plan."}),
    )
}

/// The replies of a run that goes from the plan to an approved patch.
pub(crate) fn happy_replies() -> Vec<MessagesResponse> {
    vec![
        submit_plan("toolu_plan"),
        write_file("toolu_write", "src/lib.rs", "pub fn greet() {}"),
        finish_coding("toolu_finish"),
        approve("toolu_review"),
    ]
}
