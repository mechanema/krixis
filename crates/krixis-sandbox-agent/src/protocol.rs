// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The HTTP protocol between `krixis-sandbox-client` and `krixis-sandbox-agent`.
//!
//! Requests and responses are JSON, except the patch, as raw bytes, that [`DIFF`] returns and
//! [`SECRET_SCAN`] takes, and the gzip tarballs, as raw bytes, that [`SEED`] and [`CRATES`] take.
//! Every error is an [`ErrorBody`].
//!
//! A command runs as a job, so that each step of the run's Durable Object fits in one alarm:
//!
//! 1. [`EXEC`] starts the job under an id that the caller chooses, its idempotency key. When a job
//!    with this id already exists, the agent returns it and starts nothing.
//! 2. The caller asks for the job with [`job_path`], and may wait for its end up to `wait_ms`
//!    milliseconds per request.
//! 3. A job that runs past its timeout is killed, with every process of its process group.
//!
//! Each agent process has a boot id. When it changes, the container restarted: its jobs, its
//! workspace and its diff baseline are gone.
//!
//! This module builds for `wasm32-unknown-unknown`: it depends on `serde` and `base64` only.

use core::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

/// `GET`: whether the agent is up, with its version and boot id.
pub const HEALTH: &str = "/v1/health";
/// `POST` an [`ExecRequest`]: start a job, or return the job that already has this id.
pub const EXEC: &str = "/v1/exec";
/// The prefix of the job paths. See [`job_path`].
pub const JOBS: &str = "/v1/jobs";
/// `POST` a [`ReadRequest`]: read a file of the workspace.
pub const READ: &str = "/v1/files/read";
/// `POST` a [`WriteRequest`]: write a file of the workspace.
pub const WRITE: &str = "/v1/files/write";
/// `POST`, no body: record the workspace as the baseline of [`DIFF`].
pub const BASELINE: &str = "/v1/diff/baseline";
/// `POST` a [`DiffRequest`]: the binary-safe patch from the baseline to the workspace, as raw
/// bytes.
pub const DIFF: &str = "/v1/diff";
/// `POST` a patch, as raw bytes: the secret scan of the `SecretScan` hard gate, on the lines
/// that the patch adds. Answers a [`SecretScanResponse`].
///
/// The request carries the patch and nothing else: the agent fixes the scanner, its arguments and
/// its configuration, so that no caller and no file of the workspace can change them.
pub const SECRET_SCAN: &str = "/v1/secret-scan";
/// The content type of the patch that [`DIFF`] returns and [`SECRET_SCAN`] takes.
pub const PATCH_CONTENT_TYPE: &str = "text/x-diff";
/// `POST` a gzip tarball of the repository at one commit, as raw bytes, on [`seed_path`]: extract
/// it into the empty workspace. Answers a [`SeedResponse`].
///
/// The control plane downloads the tarball from GitHub and streams it here: the sandbox reaches
/// no host and holds no credential. The agent strips the one top-level directory that GitHub
/// writes, and refuses absolute paths, `..`, links that leave the workspace, device files and
/// special modes, with caps on the archive, its entries and their bytes. It extracts into a
/// staging directory first, so a refused or cut archive leaves the workspace empty.
///
/// The same commit twice, in one boot, is the same seed: the agent answers what it extracted the
/// first time and reads nothing. A non-empty workspace that this boot did not seed is refused.
pub const SEED: &str = "/v1/workspace/seed";
/// The content type of the tarball that [`SEED`] takes.
pub const ARCHIVE_CONTENT_TYPE: &str = "application/gzip";
/// The query parameter of [`seed_path`] that names the commit of the tarball.
pub const COMMIT: &str = "commit";
/// `GET`: the crates that the agent holds, as a [`CratesResponse`]. `POST` one `.crate` file of
/// crates.io, a gzip tarball, as raw bytes, on [`crate_path`]: check it and unpack it into the
/// crate directory. Answers a [`CrateResponse`] (issue #51).
///
/// The control plane reads the lockfile of the workspace, downloads each crate and streams it
/// here: the sandbox reaches no host. The agent checks the SHA-256 of the body against the
/// checksum of the path, then unpacks the crate outside the workspace with the checks of [`SEED`],
/// under caps of its own: one top-level directory, `<name>-<version>`, and no symbolic link. It
/// writes the `.cargo-checksum.json` of the crate, then the source replacement and `net.offline`
/// in the `config.toml` of the Cargo home.
///
/// A crate that the agent holds already, with the same checksum, is the same crate: the agent
/// answers it again, and keeps the copy it holds.
pub const CRATES: &str = "/v1/crates";
/// The query parameter of [`crate_path`] that names the crate.
pub const CRATE_NAME: &str = "name";
/// The query parameter of [`crate_path`] that names the version of the crate.
pub const CRATE_VERSION: &str = "version";
/// The query parameter of [`crate_path`] that holds the checksum of the crate.
pub const CRATE_CHECKSUM: &str = "checksum";
/// The longest crate name or version that the agent takes, in bytes.
pub const CRATE_PART_MAX_LEN: usize = 64;
/// The content type of every other body.
pub const JSON_CONTENT_TYPE: &str = "application/json";
/// The query parameter of [`job_path`] that sets how long the request waits for the job to end.
pub const WAIT_MS: &str = "wait_ms";

/// The exit code of a network probe of the agent binary, `probe-tcp` or `probe-http`, when its
/// address answered. The run's Durable Object runs the probes as jobs, through [`EXEC`].
pub const PROBE_REACHED: u8 = 0;
/// The exit code of a network probe when its address did not answer: no connection, or, for
/// `probe-http`, no byte back. Any other exit code is not a probe result, such as `2` for a
/// command line that does not parse.
pub const PROBE_UNREACHED: u8 = 1;

/// The path of one job: `GET` returns its status, `DELETE` kills it and forgets it.
pub fn job_path(job_id: &JobId) -> String {
    format!("{JOBS}/{job_id}")
}

/// The path of a seed of the workspace from the tarball of `commit`. The caller checks the commit
/// with [`is_commit_id`] first: it goes into the query of the URL.
pub fn seed_path(commit: &str) -> String {
    format!("{SEED}?{COMMIT}={commit}")
}

/// Whether `value` is the id of a Git commit as GitHub names it: 40 lowercase hexadecimal digits,
/// a SHA-1.
pub fn is_commit_id(value: &str) -> bool {
    value.len() == 40 && is_lower_hex(value)
}

/// The path of [`CRATES`] that takes the crate `name` at `version`, whose `.crate` file has the
/// SHA-256 `checksum`. The `+` of a version is escaped: a query string reads it as a space.
pub fn crate_path(name: &str, version: &str, checksum: &str) -> String {
    let version = version.replace('+', "%2B");
    format!("{CRATES}?{CRATE_NAME}={name}&{CRATE_VERSION}={version}&{CRATE_CHECKSUM}={checksum}")
}

/// The directory of the crate `name` at `version` in the crate directory: `<name>-<version>`, as
/// `cargo vendor` names it, and as the top-level directory of its `.crate` file.
pub fn crate_directory(name: &str, version: &str) -> String {
    format!("{name}-{version}")
}

/// Whether `value` is a crate name that Krixis takes: 1 to [`CRATE_PART_MAX_LEN`] ASCII letters,
/// digits, `-` or `_`, the first one a letter. It is a segment of a URL and of a path.
pub fn is_crate_name(value: &str) -> bool {
    value.len() <= CRATE_PART_MAX_LEN
        && value
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Whether `value` is a crate version that Krixis takes: up to [`CRATE_PART_MAX_LEN`] bytes, three
/// decimal numbers separated by `.`, then an optional `-` pre-release and an optional `+` build,
/// each of ASCII letters, digits, `.` or `-`. It is a segment of a URL and of a path.
pub fn is_crate_version(value: &str) -> bool {
    let is_label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    };
    if value.len() > CRATE_PART_MAX_LEN {
        return false;
    }
    let (rest, build) = match value.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (value, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let mut numbers = 0;
    for number in core.split('.') {
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        numbers += 1;
    }
    numbers == 3 && pre.is_none_or(is_label) && build.is_none_or(is_label)
}

/// Whether `value` is the checksum of a crate as `Cargo.lock` writes it: the SHA-256 of its
/// `.crate` file, in 64 lowercase hexadecimal digits.
pub fn is_checksum(value: &str) -> bool {
    value.len() == 64 && is_lower_hex(value)
}

/// `bytes` in lowercase hexadecimal, as [`is_checksum`] reads a checksum.
pub fn lower_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    hex
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The longest job id, in bytes.
pub const JOB_ID_MAX_LEN: usize = 128;

/// The id of a job, chosen by the caller: 1 to 128 ASCII letters, digits, `-` or `_`.
///
/// It is the idempotency key of the command that started the job, and a segment of a URL path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JobId(String);

impl JobId {
    /// Checks and wraps a job id.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidJobId`] when the id is empty, longer than [`JOB_ID_MAX_LEN`], or holds a
    /// character other than an ASCII letter, a digit, `-` or `_`.
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidJobId> {
        let id = id.into();
        let valid_chars = id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if id.is_empty() || id.len() > JOB_ID_MAX_LEN || !valid_chars {
            return Err(InvalidJobId(id));
        }
        Ok(Self(id))
    }

    /// The id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for JobId {
    type Error = InvalidJobId;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        Self::new(id)
    }
}

impl From<JobId> for String {
    fn from(id: JobId) -> Self {
        id.0
    }
}

/// A job id that [`JobId::new`] refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid job id {0:?}: expected 1 to 128 ASCII letters, digits, '-' or '_'")]
pub struct InvalidJobId(pub String);

/// Bytes that travel in JSON: UTF-8 text as is, anything else as base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "encoding", content = "data", rename_all = "snake_case")]
pub enum Content {
    /// Valid UTF-8 text.
    Utf8(String),
    /// Any bytes, base64-encoded with the standard alphabet and padding.
    Base64(String),
}

impl Content {
    /// Wraps bytes: as text when they are valid UTF-8, as base64 otherwise.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::Utf8(text),
            Err(err) => Self::Base64(BASE64.encode(err.into_bytes())),
        }
    }

    /// Wraps text.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Utf8(text.into())
    }

    /// The bytes this content holds.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] when base64 data does not decode.
    pub fn to_bytes(&self) -> Result<Vec<u8>, ContentError> {
        match self {
            Self::Utf8(text) => Ok(text.clone().into_bytes()),
            Self::Base64(data) => BASE64.decode(data).map_err(ContentError),
        }
    }
}

/// Base64 data that did not decode.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid base64 content: {0}")]
pub struct ContentError(#[source] pub base64::DecodeError);

/// The answer of [`HEALTH`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    /// The version of `krixis-sandbox-agent`.
    pub version: String,
    /// The boot id of this agent process.
    pub boot_id: String,
}

/// The body of [`EXEC`]: one command, run as a job.
///
/// Two requests are the same job when every field but `wait_ms` is equal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// The id of the job, chosen by the caller.
    pub job_id: JobId,
    /// The program and its arguments. The program is looked up in `PATH`. No shell runs unless
    /// the argv names one.
    pub argv: Vec<String>,
    /// The working directory, relative to the workspace. `None` is the workspace itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// How long the job may run, in milliseconds. Then its process group is killed.
    pub timeout_ms: u64,
    /// How many bytes of standard output the agent keeps. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_limit: Option<u64>,
    /// How many bytes of standard error the agent keeps. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_limit: Option<u64>,
    /// How long this request waits for the job to end, in milliseconds. The agent caps it.
    #[serde(default)]
    pub wait_ms: u64,
}

/// The status of a job, from [`EXEC`] and from [`job_path`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    /// The id of the job.
    pub job_id: JobId,
    /// The boot id of the agent that runs the job.
    pub boot_id: String,
    /// How long the job ran, or has run so far, in milliseconds.
    pub elapsed_ms: u64,
    /// Whether the job still runs, and how it ended.
    pub state: JobState,
}

impl JobStatus {
    /// Whether the job ended.
    pub fn is_finished(&self) -> bool {
        matches!(self.state, JobState::Finished { .. })
    }
}

/// Whether a job still runs, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobState {
    /// The job runs.
    Running,
    /// The job ended. Its output is final.
    Finished {
        /// Why the job ended.
        end: JobEnd,
        /// What the job wrote to its standard output.
        stdout: Output,
        /// What the job wrote to its standard error.
        stderr: Output,
    },
}

/// Why a job ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum JobEnd {
    /// The process exited with this code.
    Exited {
        /// The exit code.
        code: i32,
    },
    /// A signal that the agent did not send ended the process.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// The job ran past its timeout, and the agent killed its process group.
    TimedOut,
    /// A `DELETE` on the job killed its process group.
    Killed,
    /// The agent lost track of the process.
    Failed {
        /// What went wrong.
        message: String,
    },
}

/// The output of a job on one stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    /// The first bytes of the stream, up to its limit.
    pub content: Content,
    /// Whether the stream had more bytes than its limit.
    pub truncated: bool,
    /// How many bytes the job wrote to the stream.
    pub total_bytes: u64,
}

/// The body of [`READ`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    /// The file, relative to the workspace.
    pub path: String,
    /// How many bytes to return at most. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// The answer of [`READ`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResponse {
    /// The real path that was read, relative to the workspace, after symbolic links.
    pub path: String,
    /// The size of the file, in bytes.
    pub size: u64,
    /// Whether the file has more bytes than `content`.
    pub truncated: bool,
    /// The first bytes of the file.
    pub content: Content,
}

/// The body of [`WRITE`]. Missing parent directories are created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteRequest {
    /// The file, relative to the workspace.
    pub path: String,
    /// The new content of the file.
    pub content: Content,
}

/// The answer of [`WRITE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteResponse {
    /// The real path that was written, relative to the workspace, after symbolic links.
    pub path: String,
    /// How many bytes were written.
    pub bytes_written: u64,
}

/// The answer of [`BASELINE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineResponse {
    /// The boot id of the agent that holds the baseline.
    pub boot_id: String,
    /// The Git tree id of the baseline.
    pub tree: String,
}

/// The answer of [`SEED`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedResponse {
    /// The boot id of the agent that holds the workspace. The baseline must come from the same
    /// boot: another boot id means that the container restarted, and the workspace is gone.
    pub boot_id: String,
    /// The commit of the tarball, as the request named it.
    pub commit: String,
    /// How many regular files the workspace received.
    pub files: u64,
    /// How many directories, the workspace itself left out.
    pub directories: u64,
    /// How many symbolic links, each one inside the workspace.
    pub symlinks: u64,
    /// How many bytes the files hold.
    pub bytes: u64,
}

/// The answer of a `GET` of [`CRATES`]: the crates of the crate directory. A retry of the
/// control plane skips them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CratesResponse {
    /// The boot id of the agent: the crates of another boot are gone.
    pub boot_id: String,
    /// The crates, in the order of their directory names.
    pub crates: Vec<HeldCrate>,
}

/// One crate of the crate directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldCrate {
    /// Its directory, as [`crate_directory`] names it.
    pub directory: String,
    /// The checksum that its `.cargo-checksum.json` holds.
    pub checksum: String,
}

/// The answer of a `POST` of [`CRATES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateResponse {
    /// The boot id of the agent. It must be the boot id of the seed: another one means that the
    /// container restarted, and the workspace is gone.
    pub boot_id: String,
    /// The directory of the crate, as [`crate_directory`] names it.
    pub directory: String,
    /// The checksum of the crate, which its body hashed to.
    pub checksum: String,
    /// The bytes of the body, the `.crate` file, as the agent received them.
    pub bytes: u64,
    /// Whether the agent held the crate already, from an earlier request of this boot.
    pub held: bool,
}

/// The body of [`DIFF`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffRequest {
    /// The largest patch to return, in bytes. A larger patch is an error. `None` is the agent
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// The answer of [`SECRET_SCAN`]: what the secret scanner reports on the lines that the patch
/// adds.
///
/// It never holds a secret: a finding names the rule, the file and the line, never the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretScanResponse {
    /// The boot id of the agent that ran the scan.
    pub boot_id: String,
    /// How long the scan ran, in milliseconds.
    pub elapsed_ms: u64,
    /// How many lines the patch adds to text files: the lines that the scanner read.
    pub added_lines: u64,
    /// What the scanner found, in the order of the files and the lines.
    pub findings: Vec<SecretFinding>,
    /// The files that the patch creates or changes and that the scanner cannot read.
    pub refused: Vec<RefusedFile>,
}

impl SecretScanResponse {
    /// Whether the gate passes: no finding and no refused file.
    pub fn passed(&self) -> bool {
        self.findings.is_empty() && self.refused.is_empty()
    }
}

/// One secret that the scanner found in an added line. The value is never kept.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SecretFinding {
    /// The file, as the patch names it: Git quotes a path that holds unusual characters. `None`
    /// when the scanner reports a line that no added line maps to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The line in the new file, from 1, under the same condition as `file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// The id of the rule that matched, such as `github-pat`.
    pub rule: String,
}

/// A file that the patch creates or changes, and that the secret scan cannot read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedFile {
    /// The file, as the patch names it.
    pub file: String,
    /// Why the scan cannot read it.
    pub reason: String,
}

/// The body of every error answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// What kind of error.
    pub code: ErrorCode,
    /// A message for humans and logs.
    pub message: String,
    /// The boot id of the agent that answered.
    pub boot_id: String,
}

/// The kind of an error, and its HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request is malformed or a field is out of range. HTTP 400.
    InvalidRequest,
    /// The path is empty, absolute, holds a `..` segment or a NUL byte. HTTP 400.
    InvalidPath,
    /// The path leads outside the workspace, through a symbolic link. HTTP 403.
    OutsideWorkspace,
    /// The file or directory does not exist, or is not of the expected type. HTTP 404.
    NotFound,
    /// No job has this id: it never existed, was deleted, or the agent restarted. HTTP 404.
    JobNotFound,
    /// A job with this id exists with a different request. HTTP 409.
    JobConflict,
    /// [`BASELINE`] was not called since the agent started. HTTP 409.
    NoBaseline,
    /// The request body is too large. HTTP 413.
    PayloadTooLarge,
    /// The patch is larger than `max_bytes`. HTTP 413.
    PatchTooLarge,
    /// The program could not start. HTTP 422.
    SpawnFailed,
    /// Too many jobs run, or too many are kept. HTTP 429.
    TooManyJobs,
    /// Git failed to compute the baseline or the patch. HTTP 500.
    DiffFailed,
    /// The secret scanner gave no verdict: it is missing, its files are not protected, or it
    /// crashed, timed out, exited with an unexpected code or wrote a report that does not parse.
    /// HTTP 500.
    SecretScanFailed,
    /// [`SEED`] found a workspace that is not empty, or that this boot seeded from another commit.
    /// HTTP 409.
    WorkspaceNotEmpty,
    /// [`SEED`] refused the tarball: not a gzip tarball, or an entry that the agent does not
    /// extract. HTTP 422.
    InvalidArchive,
    /// The tarball of [`SEED`] is larger than a cap of the agent: its bytes, its entries or the
    /// bytes of its files. HTTP 413. The caps of a crate of [`CRATES`] answer it too.
    ArchiveTooLarge,
    /// The body of [`CRATES`] does not hash to the checksum of its path. HTTP 422.
    ChecksumMismatch,
    /// A file system error. HTTP 500.
    Io,
}

impl ErrorCode {
    /// The HTTP status of the error.
    pub const fn status(self) -> u16 {
        match self {
            Self::InvalidRequest | Self::InvalidPath => 400,
            Self::OutsideWorkspace => 403,
            Self::NotFound | Self::JobNotFound => 404,
            Self::JobConflict | Self::NoBaseline | Self::WorkspaceNotEmpty => 409,
            Self::PayloadTooLarge | Self::PatchTooLarge | Self::ArchiveTooLarge => 413,
            Self::SpawnFailed | Self::InvalidArchive | Self::ChecksumMismatch => 422,
            Self::TooManyJobs => 429,
            Self::DiffFailed | Self::SecretScanFailed | Self::Io => 500,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{
        Content, ErrorCode, ExecRequest, JOB_ID_MAX_LEN, JobEnd, JobId, JobState, JobStatus,
        Output, RefusedFile, SecretFinding, SecretScanResponse, crate_directory, crate_path,
        is_checksum, is_commit_id, is_crate_name, is_crate_version, job_path, lower_hex, seed_path,
    };

    #[test]
    fn job_id_accepts_letters_digits_dash_and_underscore() {
        let id = JobId::new("run-42_step-7").expect("should accept a valid job id");

        assert_eq!(id.as_str(), "run-42_step-7");
        assert_eq!(job_path(&id), "/v1/jobs/run-42_step-7");
    }

    #[test]
    fn job_id_refuses_empty_long_and_path_like_ids() {
        let too_long = "a".repeat(JOB_ID_MAX_LEN + 1);
        for id in ["", "..", "a/b", "a b", "é", too_long.as_str()] {
            assert!(JobId::new(id).is_err(), "should refuse job id {id:?}");
        }
    }

    #[test]
    fn job_id_is_checked_when_deserialized() {
        let result = serde_json::from_value::<JobId>(json!("../etc"));

        assert!(result.is_err(), "should refuse an invalid job id in JSON");
    }

    #[test]
    fn content_keeps_text_as_utf8_and_other_bytes_as_base64() {
        let text = Content::from_bytes(b"hello\n".to_vec());
        let binary = Content::from_bytes(vec![0xff, 0x00, 0x01]);

        assert_eq!(text, Content::Utf8("hello\n".to_owned()));
        assert_eq!(binary, Content::Base64("/wAB".to_owned()));
        assert_eq!(
            binary.to_bytes().expect("should decode base64"),
            vec![0xff, 0x00, 0x01]
        );
    }

    #[test]
    fn content_refuses_invalid_base64() {
        let content = Content::Base64("not base64!".to_owned());

        assert!(content.to_bytes().is_err(), "should refuse invalid base64");
    }

    #[test]
    fn content_serializes_with_its_encoding() {
        let value = serde_json::to_value(Content::text("hi")).expect("should serialize");

        assert_eq!(value, json!({"encoding": "utf8", "data": "hi"}));
    }

    #[test]
    fn exec_request_defaults_its_optional_fields() {
        let request: ExecRequest = serde_json::from_value(json!({
            "job_id": "j1",
            "argv": ["true"],
            "timeout_ms": 1000,
        }))
        .expect("should deserialize a minimal exec request");

        assert_eq!(request.cwd, None);
        assert_eq!(request.stdout_limit, None);
        assert_eq!(request.wait_ms, 0);
    }

    #[test]
    fn job_status_round_trips_through_json() {
        let status = JobStatus {
            job_id: JobId::new("j1").expect("should accept job id"),
            boot_id: "boot".to_owned(),
            elapsed_ms: 12,
            state: JobState::Finished {
                end: JobEnd::Exited { code: 3 },
                stdout: Output {
                    content: Content::text("out"),
                    truncated: false,
                    total_bytes: 3,
                },
                stderr: Output {
                    content: Content::text(""),
                    truncated: false,
                    total_bytes: 0,
                },
            },
        };

        let value = serde_json::to_value(&status).expect("should serialize");
        let back: JobStatus = serde_json::from_value(value.clone()).expect("should deserialize");

        assert_eq!(back, status);
        assert_eq!(value["state"]["kind"], json!("finished"));
        assert_eq!(
            value["state"]["end"],
            json!({"reason": "exited", "code": 3})
        );
    }

    #[test]
    fn a_secret_scan_passes_with_no_finding_and_no_refused_file() {
        let mut response: SecretScanResponse = serde_json::from_value(json!({
            "boot_id": "b",
            "elapsed_ms": 3,
            "added_lines": 2,
            "findings": [],
            "refused": [],
        }))
        .expect("should deserialize a secret scan");
        assert!(response.passed(), "should pass: {response:?}");

        response.findings.push(SecretFinding {
            file: Some("a.rs".to_owned()),
            line: Some(2),
            rule: "github-pat".to_owned(),
        });
        let value = serde_json::to_value(&response).expect("should serialize");

        assert!(!response.passed(), "a finding should fail the scan");
        assert_eq!(
            value["findings"],
            json!([{"file": "a.rs", "line": 2, "rule": "github-pat"}])
        );
        let refused = SecretScanResponse {
            findings: Vec::new(),
            refused: vec![RefusedFile {
                file: "a.bin".to_owned(),
                reason: "binary".to_owned(),
            }],
            ..response
        };
        assert!(!refused.passed(), "a refused file should fail the scan");
    }

    #[test]
    fn error_codes_map_to_http_statuses() {
        assert_eq!(ErrorCode::InvalidPath.status(), 400);
        assert_eq!(ErrorCode::OutsideWorkspace.status(), 403);
        assert_eq!(ErrorCode::JobNotFound.status(), 404);
        assert_eq!(ErrorCode::TooManyJobs.status(), 429);
        assert_eq!(ErrorCode::SecretScanFailed.status(), 500);
        assert_eq!(ErrorCode::WorkspaceNotEmpty.status(), 409);
        assert_eq!(ErrorCode::ArchiveTooLarge.status(), 413);
        assert_eq!(ErrorCode::InvalidArchive.status(), 422);
        assert_eq!(ErrorCode::ChecksumMismatch.status(), 422);
    }

    #[test]
    fn a_seed_names_a_full_lowercase_commit_id() {
        let commit = "0123456789abcdef0123456789abcdef01234567";

        assert!(is_commit_id(commit));
        assert_eq!(
            seed_path(commit),
            "/v1/workspace/seed?commit=0123456789abcdef0123456789abcdef01234567"
        );
        for value in [
            "",
            "0123456",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "0123456789abcdef0123456789abcdef0123456g",
            "0123456789abcdef0123456789abcdef012345678",
            "0123456789abcdef0123456789abcdef0123456&",
        ] {
            assert!(!is_commit_id(value), "should refuse {value:?}");
        }
    }

    const CHECKSUM: &str = "3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4";

    #[test]
    fn a_crate_path_names_the_crate_its_version_and_its_checksum() {
        assert_eq!(
            crate_path("itoa", "1.0.19", CHECKSUM),
            format!("/v1/crates?name=itoa&version=1.0.19&checksum={CHECKSUM}")
        );
        assert_eq!(crate_directory("itoa", "1.0.19"), "itoa-1.0.19");
    }

    #[test]
    fn the_plus_of_a_version_is_escaped_in_the_query() {
        let path = crate_path("demo", "1.0.0+build.5", CHECKSUM);

        assert!(
            path.contains("version=1.0.0%2Bbuild.5&"),
            "a query reads a bare + as a space: {path}"
        );
    }

    #[test]
    fn crate_names_are_plain_ascii_and_start_with_a_letter() {
        for name in ["itoa", "serde_json", "windows-sys", "a", &"a".repeat(64)] {
            assert!(is_crate_name(name), "should take {name:?}");
        }
        for name in [
            "",
            "1password",
            "_private",
            "-dash",
            "../etc",
            "a/b",
            "a b",
            "a.b",
            "caf\u{e9}",
            &"a".repeat(65),
        ] {
            assert!(!is_crate_name(name), "should refuse {name:?}");
        }
    }

    #[test]
    fn crate_versions_are_three_numbers_with_an_optional_pre_release_and_build() {
        for version in [
            "1.0.19",
            "0.0.0",
            "10.200.3000",
            "1.0.0-alpha.1",
            "1.0.0-rc-2",
            "1.0.0+build.5",
            "1.0.0-beta+exp.sha.5114f85",
        ] {
            assert!(is_crate_version(version), "should take {version:?}");
        }
        for version in [
            "",
            "1",
            "1.0",
            "1.0.0.0",
            "1..0",
            "v1.0.0",
            "1.0.0-",
            "1.0.0+",
            "1.0.0-a/b",
            "1.0.0/../x",
            "1.0.0 ",
            "1.0.0-a_b",
            &format!("1.0.0-{}", "a".repeat(60)),
        ] {
            assert!(!is_crate_version(version), "should refuse {version:?}");
        }
    }

    #[test]
    fn a_checksum_is_64_lowercase_hexadecimal_digits() {
        assert!(is_checksum(CHECKSUM));
        assert!(!is_checksum(&CHECKSUM.to_uppercase()));
        assert!(!is_checksum(&CHECKSUM[1..]));
        assert!(!is_checksum(&format!("{CHECKSUM}0")));
        assert!(!is_checksum(&CHECKSUM.replace('3', "g")));
        assert_eq!(lower_hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
    }
}
