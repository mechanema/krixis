// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The GitHub client of the control plane: the factory's GitHub App, its installation tokens, its
//! fork (issue #15), and the single check point of every write with its daily write cap (issue
//! #14).
//!
//! The factory acts as an outside contributor. It commits to a fork that it owns, and opens each
//! pull request from that fork on the managed repository. It never pushes to a managed repository:
//! a branch pushed there would run the workflows of that repository with its secrets.
//!
//! # Tokens
//!
//! - The App signs a JWT with its private key ([`jwt`]), then asks for an installation token for
//!   one write: one repository, by name, and the permissions of that write ([`Route`]). The host
//!   signs: Web Crypto in the Worker. The key never reaches this crate.
//! - The fork and the managed repository belong to two accounts, so to two installations of the
//!   App, and a token reaches the repositories of one installation only. Each write gets its own
//!   token, on its own repository: `contents: write` on the fork for the commit, `pull_requests:
//!   write` on the managed repository for the pull request, `issues: write` there for a comment.
//! - A token lives one hour. The client mints one per write and keeps it in memory for that write
//!   only, then revokes it: never in SQLite, R2, an artifact, a log, an error message or the
//!   sandbox. A run that lasts longer than an hour mints a new token for each write.
//! - The client checks the reply before it uses a token: it must reach that one repository, with
//!   exactly the permissions asked for and `metadata: read`.
//!
//! # The check point
//!
//! Every write goes through [`GitHubClient::write`], and passes [`WriteGuard::authorize`] after its
//! routing and before any HTTP request. [`ManagedGuard`] is the check point of issue #14: the
//! managed repository and the target against `managed_repositories`, ignoring case, and a slot of
//! the daily write cap of the managed repository ([`WriteCap`]). [`NoWritesYet`] denies every
//! write, for a host that has no GitHub writes.
//!
//! # The writes
//!
//! - The question and the notice are issue comments, each with the hidden marker of its command:
//!   a retry finds the comment of an earlier attempt instead of posting it twice.
//! - The commit to the fork and the pull request (issue #7): the client applies the final patch to
//!   the files of the base commit, creates the blobs, the tree, the commit and the branch of the
//!   run on the fork with the Git Data API, then opens the pull request from that branch
//!   ([`apply`], and the module `push`). A retry finds the branch and the pull request of an
//!   earlier attempt.
//! - [`GitHubWriter`] is the port of the loop: the client, or [`NoGitHub`] for a host without an
//!   App.
//!
//! # The reads
//!
//! The base of a run and the tarball of its target commit (issue #7) pass the check point as
//! reads: `managed_repositories`, and no slot of the daily write cap. Each mints its own token on
//! the managed repository, with `contents: read`. The link of the tarball carries a credential, and
//! is handled as a token ([`ArchiveLink`]).
//!
//! # Facts
//!
//! Checked on 2026-12-03 against the GitHub documentation and the REST API description of GitHub,
//! version 2026-03-10, the version the client sends:
//!
//! - every request of the API carries a `User-Agent`, and `Accept: application/vnd.github+json`;
//! - `GET /repos/{owner}/{repo}/installation` takes the App JWT and returns the installation of
//!   the repository;
//! - `POST /app/installations/{installation_id}/access_tokens` takes the JWT, and `repositories`
//!   or `repository_ids` and `permissions` ([`token`]);
//! - `DELETE /installation/token` revokes the token it is called with;
//! - the Git Data API on the fork needs `contents: write`, a pull request `pull_requests: write`, an
//!   issue comment `issues: write`, and `GET /repos/{owner}/{repo}` and the rules and rulesets of a
//!   branch need `metadata: read` only;
//! - creating a fork needs `administration: write` and an installation on every repository of the
//!   destination account: the operator creates the fork instead, and the client checks it
//!   ([`check_fork`]).

pub mod apply;
mod cap;
mod client;
mod guard;
mod http;
pub mod jwt;
pub mod key;
mod push;
mod read;
mod repository;
mod route;
mod rules;
mod settings;
pub mod token;
mod writer;

use alloc::string::String;

pub use cap::{
    CapError, MemoryCap, RETENTION_DAYS, Reservation, Reserved, UtcDay, WriteCap, WriteKey, decide,
};
pub use client::{GitHubClient, IssueComment, MAX_COMMENT_PAGES, Push, WriteRequest, Written};
pub use guard::{
    CAP_REACHED_ALERT, GuardedRead, GuardedWrite, ManagedGuard, NoWritesYet, WRITES_OFF,
    WriteDenied, WriteGuard, WriteKind,
};
pub use http::{ArchiveLink, DownloadReply, GitHubHttp, Method, RedirectReply};
pub use push::{COMMIT_EMAIL, COMMIT_NAME, MAX_BLOB_BYTES, MAX_PUSH_FILES, iso8601};
pub use read::{ReadRequest, RunBase};
pub use repository::{Repository, RepositoryError};
pub use route::{
    ForkError, NewPullRequest, PullRequestText, Route, RouteError, already_exists, branch,
    check_fork, find_marker, head, marker,
};
pub use rules::{approval_rulesets, cannot_bypass};
pub use settings::{GitHubSettings, SettingsError};
pub use token::{Access, InstallationToken, Permissions};
pub use writer::{GitHubWriter, NO_GITHUB, NoArchive, NoGitHub};

use crate::gateway::HttpError;
use jwt::SignError;

/// The REST API of GitHub.com.
pub const API_URL: &str = "https://api.github.com";
/// The REST API version that the client sends in `X-GitHub-Api-Version`: the latest on
/// 2026-12-03.
pub const API_VERSION: &str = "2026-03-10";
/// The media type that GitHub recommends in `Accept`.
pub const MEDIA_TYPE: &str = "application/vnd.github+json";
/// The `User-Agent` of every request: GitHub refuses a request without one, and recommends the
/// name of the application.
pub const USER_AGENT: &str = "krixis";

/// A GitHub call that failed. No variant holds a token, a JWT or key material.
#[derive(Debug, thiserror::Error)]
pub enum GitHubError {
    /// The write cannot be routed.
    #[error("cannot route the GitHub write: {0}")]
    Route(#[from] RouteError),
    /// The check point denied the write.
    #[error(transparent)]
    Denied(#[from] WriteDenied),
    /// A pull request needs the base branch of the managed repository.
    #[error("the pull request has no base branch")]
    MissingBase,
    /// The base of the run, its branch or its target commit, is refused.
    #[error("invalid base of the run: {0}")]
    InvalidBase(String),
    /// The commit cannot be built from the patch: the push carries none, the patch holds what the
    /// final diff gate refuses, or its content does not apply.
    #[error("cannot build the commit from the patch: {0}")]
    Patch(String),
    /// The patch was not computed against the base commit: an old file differs.
    #[error("the patch does not apply to the base commit: {0}")]
    BaseMismatch(String),
    /// The fork does not resolve the parent of the commit, even once synced with the upstream.
    #[error(
        "{fork} does not hold commit {commit}, the base of the run, even after a sync of its \
         branch with the upstream"
    )]
    ParentMissing {
        /// The fork.
        fork: Repository,
        /// The base commit.
        commit: String,
    },
    /// The branch of the run on the fork points at a commit that does not hold the change of the
    /// run: it is never moved.
    #[error(
        "the branch of the run on {fork} points at commit {commit}, which does not hold the \
         change of the run: the branch is never moved"
    )]
    BranchMoved {
        /// The fork.
        fork: Repository,
        /// The commit of the branch.
        commit: String,
    },
    /// The App JWT cannot be signed.
    #[error("cannot sign the JWT of the GitHub App: {0}")]
    Sign(#[source] SignError),
    /// A request body cannot be encoded.
    #[error("cannot encode {what}: {detail}")]
    Encode {
        /// What the body is.
        what: &'static str,
        /// Why.
        detail: String,
    },
    /// No reply came.
    #[error("no reply from GitHub to {what}: {source}")]
    Unreachable {
        /// What the request was.
        what: &'static str,
        /// The error of the host.
        #[source]
        source: HttpError,
    },
    /// GitHub answered with another status. The error keeps no byte of the body, which can quote
    /// an issue or a file ([`crate::redact`]).
    #[error("GitHub answered HTTP {status} to {what}")]
    Status {
        /// What the request was.
        what: &'static str,
        /// The HTTP status.
        status: u16,
    },
    /// The reply cannot be decoded.
    #[error("cannot decode the reply to {what}: {detail}")]
    Decode {
        /// What the request was.
        what: &'static str,
        /// Why.
        detail: String,
    },
    /// The installation of the App on the repository is suspended.
    #[error("the installation of the GitHub App on {repository} is suspended")]
    Suspended {
        /// The repository.
        repository: Repository,
    },
    /// The token reaches more, or less, than the request asked for.
    #[error("the installation token does not match its request: {0}")]
    Scope(String),
    /// The token is too close to its expiry.
    #[error("the installation token for {repository} is too close to its expiry")]
    Expired {
        /// The repository of the token.
        repository: Repository,
    },
    /// The fork is not a fork of the managed repository.
    #[error(transparent)]
    Fork(#[from] ForkError),
    /// No active ruleset on the base branch requires an approval.
    #[error(
        "no active ruleset on branch {base} of {repository} requires an approval: the pull request \
         would need no human review (docs/how-to/set-up-github-app-and-fork.md)"
    )]
    NoApprovalRule {
        /// The managed repository.
        repository: Repository,
        /// The base branch.
        base: String,
    },
    /// The App can bypass every ruleset that requires an approval on the base branch.
    #[error(
        "the GitHub App can bypass every ruleset that requires an approval on branch {base} of \
         {repository}: remove it from their bypass lists"
    )]
    AppCanBypass {
        /// The managed repository.
        repository: Repository,
        /// The base branch.
        base: String,
    },
    /// A comment needs the number of its issue and a text.
    #[error("the {kind:?} write needs the number of its issue and a text")]
    MissingComment {
        /// The kind of write.
        kind: WriteKind,
    },
    /// The issue has more comments than the lookup of a marker reads: the comment is not posted,
    /// since an earlier attempt may have posted it already.
    #[error(
        "issue #{issue} of {repository} has more comments than the client reads to find the \
         comment of an earlier attempt: the comment is not posted"
    )]
    TooManyComments {
        /// The repository of the issue.
        repository: Repository,
        /// The number of the issue.
        issue: u64,
    },
    /// The host has no GitHub App, or cannot build its client.
    #[error("the GitHub App is not configured: {0}")]
    NotConfigured(String),
    /// A pull request needs its title and its description.
    #[error("the pull request has no title")]
    MissingPullRequest,
}

#[cfg(test)]
mod tests;
