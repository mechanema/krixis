// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The ports of the loop that are not in another crate: the sandbox, the artifact store, the
//! clock, the kill switch, the registry of the crates, and the archive that the GitHub port and
//! the registry download and the sandbox port takes. The model client is [`krixis_agent::ModelClient`] and the decider is
//! [`krixis_decider::Decider`].
//!
//! No future has a `Send` bound: the futures of `worker::Fetch` are not `Send` in Wasm, and both
//! hosts, the run's Durable Object and the local runner, await on one thread.

use krixis_core::run::KillSwitch;
use krixis_core::units::Timestamp;
use krixis_sandbox_agent::protocol::{
    BaselineResponse, CrateResponse, CratesResponse, DiffRequest, ErrorCode, ExecRequest, JobId,
    JobStatus, ReadRequest, ReadResponse, SecretScanResponse, SeedResponse, WriteRequest,
    WriteResponse,
};

use crate::lockfile::LockedCrate;

/// The gzip tarball of the repository at the target commit, on its way from GitHub to the
/// sandbox, one chunk at a time: the control plane never holds it whole (section 11, "Rust as Wasm
/// in a Worker"). The GitHub port opens it ([`GitHubWriter::archive`]), and the sandbox port
/// consumes it ([`Sandbox::seed`]).
///
/// [`GitHubWriter::archive`]: crate::github::GitHubWriter::archive
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              await on one thread"
)]
pub trait ArchiveStream {
    /// The next chunk, or `None` at the end of the archive.
    ///
    /// # Errors
    ///
    /// Returns an [`ArchiveError`] when the download stops: the seed then fails, and leaves the
    /// workspace empty.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError>;
}

/// A download of the archive that stopped. Its message never holds the link of the download: the
/// link of a private repository carries a credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the download of the archive stopped: {0}")]
pub struct ArchiveError(pub String);

/// The registry of the crates of the lockfile: crates.io, read with the `fetch` of the runtime
/// (issue #51). The crate prefetch downloads each crate through it, and streams it to the sandbox,
/// which has no internet access.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              await on one thread"
)]
pub trait CrateRegistry {
    /// The body of one download, one chunk at a time.
    type Download: ArchiveStream + 'static;

    /// Opens the download of the `.crate` file of `krate`, from
    /// [`download_url`](crate::prefetch::download_url).
    ///
    /// # Errors
    ///
    /// Returns a [`RegistryError`] when the registry cannot be reached or answers anything but
    /// `200`.
    async fn download(&self, krate: &LockedCrate) -> Result<Self::Download, RegistryError>;
}

/// A download of a crate that did not start. Its message never holds a byte of the body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// The registry answered with another status than `200`.
    #[error("the registry answered HTTP {0}")]
    Status(u16),
    /// The registry could not be reached.
    #[error("the registry cannot be reached: {0}")]
    Unreachable(String),
}

/// Where the workspace of a sandbox comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspaceOrigin {
    /// The workspace starts empty, as in the Container of the run: the loop seeds it from the
    /// tarball of the target commit before it records the baseline (issue #7).
    Empty,
    /// The host seeded the workspace itself, as the local runner does from `--repo` (issue #23):
    /// the loop records the baseline of the workspace as it is, and reads nothing from GitHub.
    Host,
}

/// The sandbox agent of the run, `krixis-sandbox-agent`, with its protocol.
///
/// The run's Durable Object implements it over `krixis-sandbox-client` and the Container it owns.
/// A local runner implements it over a local process or a Docker container.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              (the Durable Object and the local runner) await on one thread"
)]
pub trait Sandbox {
    /// Where the workspace comes from: whether the loop seeds it before the baseline.
    fn origin(&self) -> WorkspaceOrigin;

    /// Seeds the empty workspace from `archive`, the gzip tarball of the repository at `commit`.
    /// The agent strips the top-level directory of GitHub, and refuses what `git archive` never
    /// writes. A retry of the same commit in the same boot answers the first seed.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached, the workspace is not empty, or
    /// the archive is refused: the workspace is left as it was.
    async fn seed<A: ArchiveStream + 'static>(
        &self,
        commit: &str,
        archive: A,
    ) -> Result<SeedResponse, SandboxError>;

    /// The crates of the crate directory of the sandbox, outside the workspace (issue #51). A
    /// retry of the crate prefetch skips them.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached or has no crate directory.
    async fn crates(&self) -> Result<CratesResponse, SandboxError>;

    /// Streams the `.crate` file of `krate` to the crate directory of the sandbox. The agent
    /// checks its checksum again, and unpacks it with the checks of the seed. An error of `body`
    /// aborts the request: the agent then refuses the crate, cut.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached, `body` fails, or the agent
    /// refuses the crate: the crate directory is left as it was.
    async fn install_crate<A: ArchiveStream + 'static>(
        &self,
        krate: &LockedCrate,
        body: A,
    ) -> Result<CrateResponse, SandboxError>;

    /// Records the workspace as it is now as the baseline of [`diff`](Self::diff).
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached or refuses the request.
    async fn baseline(&self) -> Result<BaselineResponse, SandboxError>;

    /// Starts a job, or returns the job that already has this id, and waits up to
    /// `request.wait_ms` for it to end.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached or refuses the job.
    async fn exec(&self, request: &ExecRequest) -> Result<JobStatus, SandboxError>;

    /// The status of a job, after waiting up to `wait_ms` for it to end.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`]: [`SandboxError::is_job_not_found`] for a job that the agent
    /// does not know.
    async fn job(&self, job: &JobId, wait_ms: u64) -> Result<JobStatus, SandboxError>;

    /// Reads a file of the workspace.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached or refuses the path.
    async fn read(&self, request: &ReadRequest) -> Result<ReadResponse, SandboxError>;

    /// Writes a file of the workspace.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached or refuses the path.
    async fn write(&self, request: &WriteRequest) -> Result<WriteResponse, SandboxError>;

    /// The binary-safe patch from the baseline to the workspace.
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached, has no baseline, or the patch
    /// is larger than the limit.
    async fn diff(&self, request: &DiffRequest) -> Result<Vec<u8>, SandboxError>;

    /// The secret scan of the `SecretScan` hard gate, on the lines that `patch` adds. The agent
    /// fixes the scanner, its arguments and its configuration: the request carries the patch only.
    ///
    /// It takes the patch by value: the patch becomes the body of the request, and the loop keeps
    /// no second copy of it. The transport copies it once, into the body that the runtime sends
    /// (issue #21).
    ///
    /// # Errors
    ///
    /// Returns a [`SandboxError`] when the agent cannot be reached, cannot read the patch, or the
    /// scanner gives no verdict.
    async fn secret_scan(&self, patch: Vec<u8>) -> Result<SecretScanResponse, SandboxError>;
}

/// A sandbox call that failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    /// The agent could not be reached, or answered outside its protocol. Worth a retry.
    #[error("cannot reach the sandbox agent: {0}")]
    Unreachable(String),
    /// The agent refused the request, or failed it.
    #[error("the sandbox agent answered {code:?}: {message}")]
    Agent {
        /// The error code of the agent.
        code: ErrorCode,
        /// The message of the agent.
        message: String,
    },
}

impl SandboxError {
    /// Whether the agent does not know the job: it was deleted, or the container restarted.
    #[must_use]
    pub fn is_job_not_found(&self) -> bool {
        matches!(
            self,
            Self::Agent {
                code: ErrorCode::JobNotFound,
                ..
            }
        )
    }

    /// Whether the agent refused the request for a reason that the model can act on: a path
    /// that does not exist, leaves the workspace, or a program that cannot start. The model gets
    /// it as the result of its tool call. Any other error fails the command.
    #[must_use]
    pub fn is_tool_error(&self) -> bool {
        matches!(
            self,
            Self::Agent {
                code: ErrorCode::InvalidPath
                    | ErrorCode::OutsideWorkspace
                    | ErrorCode::NotFound
                    | ErrorCode::SpawnFailed
                    | ErrorCode::PatchTooLarge
                    | ErrorCode::PayloadTooLarge,
                ..
            }
        )
    }
}

/// The store of the run artifacts: R2 in the run's Durable Object, a directory in the local runner.
///
/// Each key is written once and never overwritten (section 8, "R2 Layout"), so that R2 bucket locks
/// stay usable.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the R2 binding are not Send, and both hosts \
              await on one thread"
)]
pub trait ArtifactStore {
    /// Writes `body` under `key`, unless `key` exists: then it writes nothing.
    ///
    /// # Errors
    ///
    /// Returns an [`ArtifactError`] when the store fails.
    async fn put(&self, key: &str, body: Vec<u8>) -> Result<Stored, ArtifactError>;

    /// The body stored under `key`, or `None` when the key does not exist.
    ///
    /// # Errors
    ///
    /// Returns an [`ArtifactError`] when the store fails.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, ArtifactError>;

    /// At most `length` bytes of the body stored under `key`, from byte `offset`, or `None` when
    /// the key does not exist. An offset at or past the end reads no byte.
    ///
    /// The store reads the range only, never the whole body: `retrieve_context` reads a large
    /// output this way, and the run's Durable Object never holds it whole (issue #22, ADR-0002).
    ///
    /// # Errors
    ///
    /// Returns an [`ArtifactError`] when the store fails.
    async fn get_range(
        &self,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Result<Option<StoredRange>, ArtifactError>;

    /// Copies the body stored under `from` to `to`, unless `to` exists: then it writes nothing.
    /// `None` when neither key exists.
    ///
    /// The store streams the body from one key to the other: the run's Durable Object never holds
    /// it whole. `Publishing` copies the patch of the run this way, from `context/` to `patches/`
    /// (issue #21).
    ///
    /// # Errors
    ///
    /// Returns an [`ArtifactError`] when the store fails.
    async fn copy(&self, from: &str, to: &str) -> Result<Option<Stored>, ArtifactError>;
}

/// A byte range of a stored body, as [`ArtifactStore::get_range`] read it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoredRange {
    /// The offset of the first byte of `bytes` in the body.
    pub offset: u64,
    /// The bytes of the range: empty when the offset is at or past the end.
    pub bytes: Vec<u8>,
    /// The size of the whole body, in bytes.
    pub size: u64,
}

/// What [`ArtifactStore::put`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stored {
    /// The key did not exist: the body is stored.
    Created,
    /// The key exists: nothing was written. A retry of a write that already happened ends here.
    Existing,
}

/// An artifact store that failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the artifact store failed: {0}")]
pub struct ArtifactError(pub String);

/// The time, as the host reads it. `krixis-core` reads no clock: the loop passes the time in with
/// each event.
pub trait Clock {
    /// The current time.
    fn now(&self) -> Timestamp;
}

/// The global kill switch, as the host reads it (issue #16): the Workers KV namespace that the
/// ingress reads too, in the run's Durable Object; [`FixedSwitch`] in the local runner.
///
/// The loop reads it when an event arrives, at the start of each wake, and again just before it
/// runs each `CallModel`, `CallDecider` and `WriteGitHub`. A switch that cannot be read counts as
/// on: the loop holds the call, and logs [`KillSwitch::UNREADABLE_ALERT`].
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the KV binding are not Send, and both hosts \
              await on one thread"
)]
pub trait KillSwitchSource {
    /// The switch, now.
    ///
    /// # Errors
    ///
    /// Returns a [`SwitchError`] when the switch cannot be read.
    async fn read(&self) -> Result<KillSwitch, SwitchError>;
}

/// A kill switch that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot read the kill switch: {0}")]
pub struct SwitchError(pub String);

/// A kill switch that never changes. The local runner passes `FixedSwitch(KillSwitch::Off)`: it
/// has no KV namespace, and makes no GitHub write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FixedSwitch(pub KillSwitch);

impl KillSwitchSource for FixedSwitch {
    async fn read(&self) -> Result<KillSwitch, SwitchError> {
        Ok(self.0)
    }
}
