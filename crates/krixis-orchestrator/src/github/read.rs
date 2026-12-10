// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The reads of the client on the managed repository of a run (issue #7): the base of the run, the
//! tarball of its target commit, which the loop streams to the sandbox, and the gate file at that
//! commit (issue #88).
//!
//! Each read passes the check point ([`WriteGuard::authorize_read`]): `managed_repositories`,
//! with no slot of the daily write cap. Each one mints its own token, for the managed repository
//! only, with `contents: read`, and revokes it when the read ends.
//!
//! Checked against the GitHub documentation on 2026-12-04:
//!
//! - `GET /repos/{owner}/{repo}` returns `default_branch`, with `metadata: read`;
//! - `GET /repos/{owner}/{repo}/git/ref/{ref}` takes `heads/<branch name>`, returns `object` with
//!   its `sha` and `type`, and answers 404 when the reference does not exist; it needs
//!   `contents: read`;
//! - `GET /repos/{owner}/{repo}/tarball/{ref}` answers `302 Found`, with the archive at the
//!   `Location` of the redirect; "for private repositories, these links are temporary and expire
//!   after five minutes"; it needs `contents: read`.
//!
//! The documentation does not say what the link holds. A link that opens the archive of a private
//! repository with no `Authorization` header must carry its own credential, so the client treats
//! it as a token ([`ArchiveLink`]): the redirect is never followed with the token of the request,
//! since the Workers runtime forwards every header to the target of a redirect, and the link is
//! downloaded with no credential of the client, after the token is revoked.
//!
//! Checked against the GitHub documentation, version 2026-03-10, and against the API, on
//! 2026-12-10:
//!
//! - `GET /repos/{owner}/{repo}/contents/{path}` takes `ref`, "the name of the commit/branch/tag";
//!   it needs `contents: read`, and answers 404 for a path that the commit does not hold, and for
//!   a commit that does not exist;
//! - for a file, the reply holds `type` `file`, `path`, `size`, `sha`, `encoding` `base64` and
//!   `content`, the base64 of the file with a line break every 60 characters; "all features of
//!   this endpoint are supported" for a file of 1 MB or less;
//! - for a directory, the reply is an array; for a submodule, its `type` is `submodule`;
//! - for a symbolic link whose target is a file of the repository, "the API responds with the
//!   content of the file": `type` is `file` and `path` is the path of the link, but `sha` is the
//!   blob id of the link, not of the content. A probe of `crates/cargo-platform/LICENSE-MIT` in
//!   `rust-lang/cargo`, at commit `540b2d80a24353e7ca6096f2a7cf5d963abc8daa`, showed it. The
//!   client checks the blob id of the content against `sha`, so that it never reads a file
//!   through a link.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use krixis_core::id::RunId;
use krixis_core::units::Timestamp;
use krixis_sandbox_agent::protocol::is_commit_id;
use serde::{Deserialize, Serialize};

use super::apply::blob_id;
use super::client::{GitHubClient, api_headers, expect_status, status_error, usable};
use super::guard::{GuardedRead, WriteGuard};
use super::http::{GitHubHttp, Method};
use super::jwt::Signer;
use super::repository::{Repository, check_branch};
use super::token::{InstallationToken, Permissions};
use super::{API_URL, GitHubError, USER_AGENT};
use crate::gateway::HttpError;
use crate::hard_gates::{HARD_GATES_PATH, MAX_HARD_GATES_BYTES};
use crate::redact::JsonError;

/// Why the download of an archive failed, whatever the host said: its message could quote the
/// link, which carries a credential.
const DOWNLOAD_FAILED: &str = "the request of the archive got no reply";

/// The base of a run: the branch of the managed repository that the pull request targets, and the
/// target commit, which the workspace is seeded from and which the commit of the run has as its
/// parent. The loop resolves it once, and keeps it with the state of the run, so that a retry and
/// the pull request use the same commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBase {
    /// The branch of the managed repository: plain ASCII letters, digits, `.`, `-` and `_`.
    pub branch: String,
    /// The target commit: 40 lowercase hexadecimal digits.
    pub commit: String,
}

/// A read of the client on the managed repository of a run.
#[derive(Debug, Clone, Copy)]
pub struct ReadRequest<'a> {
    /// The run.
    pub run_id: &'a RunId,
    /// The managed repository of the run: the one repository that the read reaches.
    pub managed: &'a Repository,
}

/// What `GET /repos/{owner}/{repo}` says of the default branch.
#[derive(Deserialize)]
struct RepositoryReply {
    default_branch: String,
}

/// The reply of `GET /repos/{owner}/{repo}/git/ref/heads/<branch>`.
#[derive(Deserialize)]
struct ReferenceReply {
    object: ReferenceObject,
}

/// The object of a reference.
#[derive(Deserialize)]
struct ReferenceObject {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

/// What `GET /repos/{owner}/{repo}/contents/{path}` answers: an entry, or a directory.
#[derive(Deserialize)]
#[serde(untagged)]
enum ContentsReply {
    /// A file, a symbolic link or a submodule.
    Entry(ContentsEntry),
    /// A directory: one entry per item, unread.
    Directory(
        #[expect(
            dead_code,
            reason = "only the shape of the reply matters, not its items"
        )]
        Vec<serde::de::IgnoredAny>,
    ),
}

/// One entry of the contents of a commit. The other fields of the reply, such as `download_url`,
/// are never read: the link of a private repository can carry a credential.
#[derive(Deserialize)]
struct ContentsEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: u64,
    sha: String,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

/// The bytes of the file at `path` that `reply` holds, the body of
/// `GET /repos/{owner}/{repo}/contents/{path}`: a file of at most `max_bytes`, whose content is
/// the blob that the commit holds at `path`, not the target of a symbolic link.
///
/// The error quotes no byte of the reply.
pub(super) fn file_content(reply: &[u8], path: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    let entry = match serde_json::from_slice(reply) {
        Ok(ContentsReply::Entry(entry)) => entry,
        Ok(ContentsReply::Directory(_)) => return Err(format!("{path} is a directory")),
        Err(error) => return Err(JsonError::of(&error).to_string()),
    };
    if entry.kind != "file" {
        let kind = match entry.kind.as_str() {
            "dir" | "symlink" | "submodule" => entry.kind.as_str(),
            _ => "entry of another type",
        };
        return Err(format!("{path} is a {kind}, not a file"));
    }
    if entry.path != path {
        return Err(format!("the reply names another path than {path}"));
    }
    if entry.size > max_bytes {
        return Err(format!(
            "{path} holds {} bytes, above the {max_bytes} bytes that the client reads",
            entry.size
        ));
    }
    if entry.encoding.as_deref() != Some("base64") {
        return Err(format!("the content of {path} is not in base64"));
    }
    // GitHub breaks the base64 into lines, which the decoder refuses.
    let encoded: Vec<u8> = entry
        .content
        .unwrap_or_default()
        .bytes()
        .filter(|byte| !matches!(byte, b'\n' | b'\r'))
        .collect();
    let content = BASE64
        .decode(&encoded)
        .map_err(|_| format!("the content of {path} is not valid base64"))?;
    if u64::try_from(content.len()).ok() != Some(entry.size) {
        return Err(format!(
            "the content of {path} does not have the size that the reply gives"
        ));
    }
    if !entry.sha.eq_ignore_ascii_case(&blob_id(&content)) {
        return Err(format!(
            "the content of {path} is not the blob that the commit holds there: {path} is a \
             symbolic link"
        ));
    }
    Ok(content)
}

/// The commit that the reply of a reference points at, if it is a commit.
pub(super) fn reference_commit(reply: &[u8]) -> Result<String, String> {
    let reply: ReferenceReply =
        serde_json::from_slice(reply).map_err(|error| JsonError::of(&error).to_string())?;
    if reply.object.kind != "commit" {
        return Err(format!(
            "the reference points at a {}, not a commit",
            reply.object.kind
        ));
    }
    if !is_commit_id(&reply.object.sha) {
        return Err("the reference names no full commit id".to_owned());
    }
    Ok(reply.object.sha)
}

impl<H: GitHubHttp, K: Signer, G: WriteGuard> GitHubClient<H, K, G> {
    /// The base of the run: `branch`, or the default branch of the managed repository, and
    /// `commit`, or the commit that the branch points at now.
    ///
    /// The caller passes what the intent of the run already holds; the client reads the rest,
    /// with one token for the managed repository and `contents: read`.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`]: [`GitHubError::Denied`] from the check point,
    /// [`GitHubError::InvalidBase`] for a branch or a commit that the client refuses.
    pub async fn resolve_base(
        &self,
        request: &ReadRequest<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        if let Some(commit) = commit
            && !is_commit_id(commit)
        {
            return Err(GitHubError::InvalidBase(format!(
                "{commit:?} is not a full commit id"
            )));
        }
        if let Some(branch) = branch {
            check_branch(branch).map_err(|error| GitHubError::InvalidBase(error.to_string()))?;
        }
        if let (Some(branch), Some(commit)) = (branch, commit) {
            // The intent knows both: no request, no token.
            return Ok(RunBase {
                branch: branch.to_owned(),
                commit: commit.to_owned(),
            });
        }
        let token = self.read_token(request, now).await?;
        let base = self.read_base(&token, branch, commit, now).await;
        self.revoke(&token).await;
        let base = base?;
        tracing::info!(
            repository = %request.managed,
            branch = %base.branch,
            commit = %base.commit,
            "resolved the base of the run"
        );
        Ok(base)
    }

    /// The tarball of `commit` in the managed repository, as a stream: the redirect is read with a
    /// token of the managed repository and `contents: read`, which is revoked before the download;
    /// the link of the redirect is downloaded with no credential of the client.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`]: [`GitHubError::Denied`] from the check point, and no error that
    /// quotes the link of the archive.
    pub async fn archive(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<H::Download, GitHubError> {
        if !is_commit_id(commit) {
            return Err(GitHubError::InvalidBase(format!(
                "{commit:?} is not a full commit id"
            )));
        }
        let token = self.read_token(request, now).await?;
        let link = self.archive_link(&token, commit, now).await;
        self.revoke(&token).await;
        let link = link?;
        let what = "the download of the archive";
        // The error of the host is dropped: it could quote the link.
        let reply = self
            .http
            .download(&link, &[("user-agent", USER_AGENT)])
            .await
            .map_err(|_| GitHubError::Unreachable {
                what,
                source: HttpError(DOWNLOAD_FAILED.to_owned()),
            })?;
        if reply.status != 200 {
            // No byte of the body is kept: an error page could quote the link.
            return Err(GitHubError::Status {
                what,
                status: reply.status,
            });
        }
        tracing::info!(repository = %request.managed, %commit, "downloading the archive of the target commit");
        Ok(reply.body)
    }

    /// The gate file of the managed repository at `commit` (issue #88): the bytes of
    /// [`HARD_GATES_PATH`], or `None` when the commit holds no such path. The read passes the
    /// check point, with a token of the managed repository and `contents: read`, which is revoked
    /// when the read ends.
    ///
    /// GitHub answers 404 for a commit that does not exist too: the caller reads the file once the
    /// archive of the commit was downloaded, so that the commit is known to exist.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`]: [`GitHubError::Denied`] from the check point,
    /// [`GitHubError::Decode`] for a path that is not a file of at most [`MAX_HARD_GATES_BYTES`],
    /// or that is a symbolic link.
    pub async fn hard_gate_file(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        if !is_commit_id(commit) {
            return Err(GitHubError::InvalidBase(format!(
                "{commit:?} is not a full commit id"
            )));
        }
        let token = self.read_token(request, now).await?;
        let file = self.read_hard_gate_file(&token, commit, now).await;
        self.revoke(&token).await;
        let file = file?;
        tracing::info!(
            repository = %request.managed,
            %commit,
            found = file.is_some(),
            "read the gate file of the repository"
        );
        Ok(file)
    }

    /// Reads [`HARD_GATES_PATH`] at `commit`, with `token`.
    async fn read_hard_gate_file(
        &self,
        token: &InstallationToken,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        let authorization = usable(token, now)?;
        let what = "the gate file of the repository";
        let path = format!(
            "{}/contents/{HARD_GATES_PATH}?ref={commit}",
            token.repository().api_path()
        );
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        if reply.status == 404 {
            return Ok(None);
        }
        let reply = expect_status(reply, 200, what)?;
        file_content(&reply.body, HARD_GATES_PATH, MAX_HARD_GATES_BYTES)
            .map(Some)
            .map_err(|detail| GitHubError::Decode { what, detail })
    }

    /// Passes the check point of a read, then mints its token.
    async fn read_token(
        &self,
        request: &ReadRequest<'_>,
        now: Timestamp,
    ) -> Result<InstallationToken, GitHubError> {
        self.guard
            .authorize_read(&GuardedRead {
                run_id: request.run_id,
                managed: request.managed,
            })
            .await?;
        let token = self
            .mint(request.managed, Permissions::CONTENTS_READ, now)
            .await?;
        tracing::info!(repository = %request.managed, "minted an installation token for one read");
        Ok(token)
    }

    /// Reads the branch and the commit that the caller does not know, with `token`.
    async fn read_base(
        &self,
        token: &InstallationToken,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        let authorization = usable(token, now)?;
        let repository = token.repository();
        let branch = match branch {
            Some(branch) => branch.to_owned(),
            None => {
                let what = "the repository";
                let reply = self
                    .send(
                        Method::Get,
                        &repository.api_path(),
                        &authorization,
                        None,
                        what,
                    )
                    .await?;
                let reply = expect_status(reply, 200, what)?;
                let reply: RepositoryReply =
                    serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                        what,
                        detail: JsonError::of(&error).to_string(),
                    })?;
                check_branch(&reply.default_branch)
                    .map_err(|error| GitHubError::InvalidBase(error.to_string()))?;
                reply.default_branch
            }
        };
        let commit = match commit {
            Some(commit) => commit.to_owned(),
            None => {
                let what = "the branch of the base";
                let path = format!("{}/git/ref/heads/{branch}", repository.api_path());
                let reply = self
                    .send(Method::Get, &path, &authorization, None, what)
                    .await?;
                let reply = expect_status(reply, 200, what)?;
                reference_commit(&reply.body)
                    .map_err(|detail| GitHubError::Decode { what, detail })?
            }
        };
        Ok(RunBase { branch, commit })
    }

    /// The link of the tarball of `commit`, from the redirect that GitHub answers.
    async fn archive_link(
        &self,
        token: &InstallationToken,
        commit: &str,
        now: Timestamp,
    ) -> Result<super::ArchiveLink, GitHubError> {
        let authorization = usable(token, now)?;
        let what = "the redirect of the archive";
        let url = format!(
            "{API_URL}{}/tarball/{commit}",
            token.repository().api_path()
        );
        let reply = self
            .http
            .get_redirect(&url, &api_headers(&authorization))
            .await
            .map_err(|source| GitHubError::Unreachable { what, source })?;
        if reply.status != 302 {
            return Err(status_error(reply.status, what));
        }
        match reply.location {
            Some(link) if link.is_https() => Ok(link),
            Some(_) => Err(GitHubError::Decode {
                what,
                detail: "the redirect does not lead to an HTTPS link".to_owned(),
            }),
            None => Err(GitHubError::Decode {
                what,
                detail: "the redirect has no Location".to_owned(),
            }),
        }
    }
}
