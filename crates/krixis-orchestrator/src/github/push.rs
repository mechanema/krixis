// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The commit of a run on its fork, with the Git Data API (issue #7), and the pull request from it.
//!
//! # The commit
//!
//! With the token of the fork (`contents: write`), after the check of the fork:
//!
//! 1. **The parent.** `GET /repos/{fork}/git/commits/{base}`, whose documented statuses are 200,
//!    404 and 409. A fork shares the Git data of its
//!    network: "Repositories in the network share Git data", and "commits pushed to any repository
//!    in a network can be accessible from other repositories in that network" (GitHub, "About
//!    forks", checked on 2026-12-04). The documentation does not say whether the Git Data API of
//!    the fork resolves a commit that only the upstream holds, so the client does not rely on it:
//!    on a 404 it syncs the branch of the base on the fork with
//!    `POST /repos/{fork}/merge-upstream` (`contents: write`), which brings the commits of the
//!    upstream branch, the base among them, then reads the parent again. A parent still missing
//!    fails the push.
//! 2. **The old files.** The tree of the parent is read one directory at a time
//!    (`GET /repos/{fork}/git/trees/{sha}`, not recursive, so never truncated by the limit of a
//!    recursive listing), along the paths of the patch only. Each file that the patch changes or
//!    deletes must be in the base with the mode and the blob id of the old side of the patch, and
//!    each file that it creates must not be there: the patch was computed against the target
//!    commit, or the push fails. An old file whose content the patch needs is read with
//!    `GET /repos/{fork}/git/blobs/{sha}`, checked against its blob id, up to
//!    [`MAX_BLOB_BYTES`].
//! 3. **The new files.** [`apply`](super::apply) applies the patch in the control plane, and checks
//!    each result against the blob id of the patch. Each one is created with
//!    `POST /repos/{fork}/git/blobs`, in base64, and GitHub must answer the same blob id.
//! 4. **The tree.** `POST /repos/{fork}/git/trees` with the tree of the parent as `base_tree`, and
//!    one entry per path of the patch: its mode and its blob, or a `null` blob for a deletion.
//! 5. **The branch.** The branch of the run is its `run_id`. If it exists, its commit must have the
//!    tree of step 4 and the base as its only parent: then an earlier attempt pushed, and the write
//!    is [`Written::Found`](super::Written::Found). Any other commit fails the push: the branch is
//!    never moved. If it does not exist, the commit is created
//!    (`POST /repos/{fork}/git/commits`, with the base as its parent and the stored date as its
//!    author and committer date), then the branch (`POST /repos/{fork}/git/refs`). A reply other
//!    than 201 to the branch, a 422 included, only sends the client to read the branch again.
//!
//! Blobs and trees are content-addressed, so a retry that creates them again creates the same
//! objects. A commit created by an attempt that a crash cut before its branch stays unreferenced.
//!
//! # The pull request
//!
//! With the token of the managed repository (`pull_requests: write`), after the check of the
//! rulesets of the base branch: `GET /repos/{managed}/pulls?head=<fork owner>:<run_id>&state=all`
//! first. A pull request from the branch of the run on the fork, to the base branch, is the one
//! that an earlier attempt opened: [`Written::Found`](super::Written::Found). Otherwise
//! `POST /repos/{managed}/pulls`; on any other reply than 201, the client looks the pull request
//! up again before it fails.
//!
//! Checked against the GitHub documentation on 2026-12-04: a blob takes `content` and `encoding`,
//! `utf-8` or `base64`, and answers 201 with its `sha`; `GET` of a blob returns its content in
//! base64, up to 100 MB; a tree entry takes `path`, `mode`, `type` and `sha`, a `null` `sha`
//! deletes the file, an entry overwrites the item of `base_tree` with the same path, and deleting a
//! file that does not exist is an error; a commit takes `message`, `tree`, `parents`, and `author`
//! and `committer` with `name`, `email` and a `date` as `YYYY-MM-DDTHH:MM:SSZ`; `GET` of a
//! reference takes `heads/<branch name>` and answers 404 when it does not exist; a reference is
//! created with `ref`, fully qualified, and `sha`; `GET /repos/{owner}/{repo}/pulls` filters by
//! `head` as `user:ref-name` and takes `state=all`.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use krixis_core::id::RunId;
use krixis_core::units::Timestamp;
use krixis_sandbox_agent::protocol::is_commit_id;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::GitHubError;
use super::apply::{PlannedFile, blob_id, new_content};
use super::cap::UtcDay;
use super::client::{GitHubClient, Push, Written, expect_status, status_error, usable};
use super::guard::WriteGuard;
use super::http::{GitHubHttp, Method};
use super::jwt::Signer;
use super::read::{RunBase, reference_commit};
use super::repository::Repository;
use super::route::{NewPullRequest, PullRequestText, branch, head};
use super::token::InstallationToken;
use crate::redact::JsonError;

/// The largest file that the push reads or writes, in bytes: an old file whose content the patch
/// needs, or a new one. The JSON of a blob holds it in base64, and the Worker holds that whole, so
/// the cap keeps one file well below the memory of an isolate. A larger file fails the push.
pub const MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;
/// The most files that one push changes. A larger patch fails the push.
pub const MAX_PUSH_FILES: usize = 1_000;
/// The name of the author and the committer of the commit of a run.
pub const COMMIT_NAME: &str = "Krixis";
/// The email of the author and the committer: in the reserved `.invalid` domain, so that GitHub
/// ties the commit to no account.
pub const COMMIT_EMAIL: &str = "noreply@krixis.invalid";

/// One entry of a tree, as `GET /repos/{owner}/{repo}/git/trees/{sha}` returns it.
#[derive(Debug, Clone, Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: Option<u64>,
}

/// A tree, as `GET /repos/{owner}/{repo}/git/trees/{sha}` returns it.
#[derive(Deserialize)]
struct TreeReply {
    tree: Vec<TreeEntry>,
    #[serde(default)]
    truncated: bool,
}

/// A commit, as the Git Data API returns it.
#[derive(Deserialize)]
struct CommitReply {
    sha: String,
    tree: ShaReply,
    #[serde(default)]
    parents: Vec<ShaReply>,
}

/// An object named by its `sha`.
#[derive(Deserialize)]
struct ShaReply {
    sha: String,
}

/// A blob, as `GET /repos/{owner}/{repo}/git/blobs/{sha}` returns it.
#[derive(Deserialize)]
struct BlobReply {
    content: String,
    encoding: String,
}

/// One entry of the tree of the commit.
#[derive(Debug, Serialize)]
struct NewEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: &'static str,
    /// `None` deletes the file.
    sha: Option<String>,
}

/// A pull request, as `GET /repos/{owner}/{repo}/pulls` lists it.
#[derive(Deserialize)]
struct PullReply {
    head: PullBranch,
    base: PullBranch,
}

/// The head or the base of a pull request.
#[derive(Deserialize)]
struct PullBranch {
    #[serde(rename = "ref")]
    name: String,
    #[serde(default)]
    repo: Option<PullRepository>,
}

/// The repository of the head of a pull request.
#[derive(Deserialize)]
struct PullRepository {
    full_name: String,
}

/// The pull request of a run: from its branch on the fork to the base branch.
#[derive(Debug, Clone, Copy)]
pub(super) struct PullRequestPlan<'a> {
    /// The fork of the managed repository.
    pub(super) fork: &'a Repository,
    /// The run: its branch on the fork.
    pub(super) run_id: &'a RunId,
    /// The base branch of the managed repository.
    pub(super) base: &'a str,
    /// The title and the description.
    pub(super) text: &'a PullRequestText,
    /// Whether the pull request is a draft.
    pub(super) draft: bool,
}

/// The date of `at`, as the Git Data API takes it: `YYYY-MM-DDTHH:MM:SSZ`.
#[must_use]
pub fn iso8601(at: Timestamp) -> String {
    let seconds = (at.0 / 1_000) % 86_400;
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        UtcDay::of(at),
        seconds / 3_600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

/// The mode of a side of the patch, as a tree writes it.
fn mode(mode: krixis_policy::FileMode) -> String {
    format!("{:06o}", mode.octal())
}

/// Checks a push before the check point, which takes a slot: its base, its branch, and the patch.
pub(super) fn check_push(
    push: Option<&Push<'_>>,
    run_id: &RunId,
) -> Result<Vec<PlannedFile>, GitHubError> {
    let push = push.ok_or_else(|| GitHubError::Patch("the push carries no patch".to_owned()))?;
    if !is_commit_id(&push.base.commit) {
        return Err(GitHubError::InvalidBase(format!(
            "{:?} is not a full commit id",
            push.base.commit
        )));
    }
    super::repository::check_branch(&push.base.branch)
        .map_err(|error| GitHubError::InvalidBase(error.to_string()))?;
    super::repository::check_branch(&branch(run_id))
        .map_err(|error| GitHubError::InvalidBase(error.to_string()))?;
    if push.message.trim().is_empty() {
        return Err(GitHubError::Patch("the commit has no message".to_owned()));
    }
    let files =
        super::apply::plan(push.patch).map_err(|error| GitHubError::Patch(error.to_string()))?;
    if files.len() > MAX_PUSH_FILES {
        return Err(GitHubError::Patch(format!(
            "the patch changes {} files, more than {MAX_PUSH_FILES}",
            files.len()
        )));
    }
    Ok(files)
}

impl<H: GitHubHttp, K: Signer, G: WriteGuard> GitHubClient<H, K, G> {
    /// Commits `push` on the fork that `token` reaches, and points the branch of `run_id` at it.
    pub(super) async fn push(
        &self,
        token: &InstallationToken,
        managed: &Repository,
        run_id: &RunId,
        push: &Push<'_>,
        files: &[PlannedFile],
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        self.check_fork(token, managed, now).await?;
        let fork = token.repository();
        let base_tree = self.parent_tree(token, push.base, now).await?;
        let mut trees: BTreeMap<String, Vec<TreeEntry>> = BTreeMap::new();
        let mut entries = Vec::with_capacity(files.len());
        for file in files {
            let found = self
                .lookup(token, &base_tree, &file.path, &mut trees, now)
                .await?;
            entries.push(self.entry(token, push.patch, file, found, now).await?);
        }
        let tree = self.create_tree(token, &base_tree, &entries, now).await?;
        let branch = branch(run_id);
        if let Some(found) = self.branch_commit(token, &branch, now).await? {
            self.check_branch_commit(token, &found, &tree, push.base, now)
                .await?;
            tracing::info!(%fork, %branch, commit = %found, "a retry found the commit of an earlier attempt");
            return Ok(Written::Found);
        }
        let commit = self.create_commit(token, &tree, push, now).await?;
        let authorization = usable(token, now)?;
        let what = "the branch of the run";
        let body = serde_json::to_vec(&json!({
            "ref": format!("refs/heads/{branch}"),
            "sha": commit,
        }))
        .map_err(|error| GitHubError::Encode {
            what,
            detail: error.to_string(),
        })?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/git/refs", fork.api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        if reply.status == 201 {
            tracing::info!(%fork, %branch, %commit, "pushed the commit of the run");
            return Ok(Written::Created);
        }
        // A 422 never counts as done: the branch is read again, and must hold this change.
        match self.branch_commit(token, &branch, now).await? {
            Some(found) => {
                self.check_branch_commit(token, &found, &tree, push.base, now)
                    .await?;
                Ok(Written::Found)
            }
            None => Err(status_error(reply.status, what)),
        }
    }

    /// The tree of the parent of the commit, on the fork: synced from the upstream once if the
    /// fork does not resolve it.
    async fn parent_tree(
        &self,
        token: &InstallationToken,
        base: &RunBase,
        now: Timestamp,
    ) -> Result<String, GitHubError> {
        if let Some(commit) = self.read_commit(token, &base.commit, now).await? {
            return Ok(commit.tree.sha);
        }
        let fork = token.repository();
        let authorization = usable(token, now)?;
        let what = "the sync of the fork";
        let body = serde_json::to_vec(&json!({"branch": base.branch})).map_err(|error| {
            GitHubError::Encode {
                what,
                detail: error.to_string(),
            }
        })?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/merge-upstream", fork.api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        expect_status(reply, 200, what)?;
        tracing::info!(%fork, branch = %base.branch, "synced the branch of the base on the fork");
        match self.read_commit(token, &base.commit, now).await? {
            Some(commit) => Ok(commit.tree.sha),
            None => Err(GitHubError::ParentMissing {
                fork: fork.clone(),
                commit: base.commit.clone(),
            }),
        }
    }

    /// The commit `sha` of the fork, or `None` when the fork does not resolve it.
    async fn read_commit(
        &self,
        token: &InstallationToken,
        sha: &str,
        now: Timestamp,
    ) -> Result<Option<CommitReply>, GitHubError> {
        let authorization = usable(token, now)?;
        let what = "a commit of the fork";
        let path = format!("{}/git/commits/{sha}", token.repository().api_path());
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        if reply.status == 404 {
            return Ok(None);
        }
        let reply = expect_status(reply, 200, what)?;
        let commit: CommitReply =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        if commit.sha != sha {
            return Err(GitHubError::Decode {
                what,
                detail: format!("GitHub answered commit {} for {sha}", commit.sha),
            });
        }
        Ok(Some(commit))
    }

    /// The entries of the tree `sha` of the fork, read once.
    async fn tree<'a>(
        &self,
        token: &InstallationToken,
        sha: &str,
        trees: &'a mut BTreeMap<String, Vec<TreeEntry>>,
        now: Timestamp,
    ) -> Result<&'a [TreeEntry], GitHubError> {
        if !trees.contains_key(sha) {
            let authorization = usable(token, now)?;
            let what = "a tree of the base";
            let path = format!("{}/git/trees/{sha}", token.repository().api_path());
            let reply = self
                .send(Method::Get, &path, &authorization, None, what)
                .await?;
            let reply = expect_status(reply, 200, what)?;
            let tree: TreeReply =
                serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                    what,
                    detail: JsonError::of(&error).to_string(),
                })?;
            if tree.truncated {
                return Err(GitHubError::Decode {
                    what,
                    detail: format!("GitHub truncated the tree {sha}"),
                });
            }
            trees.insert(sha.to_owned(), tree.tree);
        }
        Ok(trees.get(sha).map(Vec::as_slice).unwrap_or_default())
    }

    /// The entry of `path` in the tree `root` of the base, if the base has it.
    async fn lookup(
        &self,
        token: &InstallationToken,
        root: &str,
        path: &str,
        trees: &mut BTreeMap<String, Vec<TreeEntry>>,
        now: Timestamp,
    ) -> Result<Option<TreeEntry>, GitHubError> {
        let mut sha = root.to_owned();
        let mut segments = path.split('/').peekable();
        while let Some(segment) = segments.next() {
            let entries = self.tree(token, &sha, trees, now).await?;
            let Some(entry) = entries.iter().find(|entry| entry.path == segment) else {
                return Ok(None);
            };
            if segments.peek().is_none() {
                return Ok(Some(entry.clone()));
            }
            if entry.kind != "tree" {
                return Ok(None);
            }
            sha.clone_from(&entry.sha);
        }
        Ok(None)
    }

    /// The tree entry of `file`, once its old side is checked against `found`, its entry in the
    /// base, and its new content is applied and created.
    async fn entry(
        &self,
        token: &InstallationToken,
        patch: &[u8],
        file: &PlannedFile,
        found: Option<TreeEntry>,
        now: Timestamp,
    ) -> Result<NewEntry, GitHubError> {
        let path = &file.path;
        let mismatch = |reason: String| GitHubError::BaseMismatch(format!("{path}: {reason}"));
        let base = match (&file.old, found) {
            (None, None) => None,
            (None, Some(_)) => {
                return Err(mismatch(
                    "the patch creates it, and the base commit has it".to_owned(),
                ));
            }
            (Some(_), None) => {
                return Err(mismatch(
                    "the patch changes it, and the base commit does not have it".to_owned(),
                ));
            }
            (Some(old), Some(entry)) => {
                if entry.kind != "blob" || entry.mode != mode(old.mode) {
                    return Err(mismatch(format!(
                        "the base commit has a {} of mode {}, the patch a file of mode {}",
                        entry.kind,
                        entry.mode,
                        mode(old.mode)
                    )));
                }
                if let Some(blob) = &old.blob
                    && *blob != entry.sha
                {
                    return Err(mismatch(format!(
                        "the base commit has blob {}, the patch was computed against {blob}",
                        entry.sha
                    )));
                }
                Some(entry)
            }
        };
        let Some(new) = &file.new else {
            let old = file
                .old
                .as_ref()
                .map_or_else(String::new, |old| mode(old.mode));
            return Ok(NewEntry {
                path: path.clone(),
                mode: old,
                kind: "blob",
                sha: None,
            });
        };
        let sha = match (&new.blob, &base) {
            // Only the mode changes: the blob of the base stays.
            (None, Some(entry)) => entry.sha.clone(),
            (None, None) => {
                return Err(GitHubError::Patch(format!(
                    "{path}: the patch gives no content for a new file"
                )));
            }
            (Some(_), _) => {
                let old = match (&base, file.needs_old_content(patch)) {
                    (Some(entry), true) => Some(self.read_blob(token, entry, now).await?),
                    _ => None,
                };
                let content = new_content(patch, file, old.as_deref(), MAX_BLOB_BYTES)
                    .map_err(|error| GitHubError::Patch(error.to_string()))?;
                self.create_blob(token, &content, now).await?
            }
        };
        Ok(NewEntry {
            path: path.clone(),
            mode: mode(new.mode),
            kind: "blob",
            sha: Some(sha),
        })
    }

    /// The content of the blob of `entry`, checked against its blob id.
    ///
    /// The size comes from the tree, before the request: the HTTP port holds a whole reply, and
    /// a blob of the API can reach 100 MB. The schema of a tree entry makes `size` optional, and
    /// says nothing of it for a listing that is not recursive: an entry without one fails the
    /// push, closed, until the first call to GitHub confirms that it is there.
    async fn read_blob(
        &self,
        token: &InstallationToken,
        entry: &TreeEntry,
        now: Timestamp,
    ) -> Result<Vec<u8>, GitHubError> {
        let what = "a blob of the base";
        let size = entry.size.unwrap_or(u64::MAX);
        if usize::try_from(size).map_or(true, |size| size > MAX_BLOB_BYTES) {
            return Err(GitHubError::Patch(format!(
                "{}: the old file is larger than {MAX_BLOB_BYTES} bytes",
                entry.path
            )));
        }
        let authorization = usable(token, now)?;
        let path = format!("{}/git/blobs/{}", token.repository().api_path(), entry.sha);
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        let reply = expect_status(reply, 200, what)?;
        let blob: BlobReply =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        if blob.encoding != "base64" {
            return Err(GitHubError::Decode {
                what,
                detail: format!("the blob is in {}, not base64", blob.encoding),
            });
        }
        let encoded: String = blob
            .content
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        let content = BASE64
            .decode(encoded)
            .map_err(|error| GitHubError::Decode {
                what,
                detail: error.to_string(),
            })?;
        if blob_id(&content) != entry.sha {
            return Err(GitHubError::Decode {
                what,
                detail: format!("the content of blob {} has another blob id", entry.sha),
            });
        }
        Ok(content)
    }

    /// Creates the blob of `content` on the fork, and checks that GitHub names it as Git does.
    async fn create_blob(
        &self,
        token: &InstallationToken,
        content: &[u8],
        now: Timestamp,
    ) -> Result<String, GitHubError> {
        let what = "a blob of the commit";
        let authorization = usable(token, now)?;
        let body = serde_json::to_vec(&json!({
            "content": BASE64.encode(content),
            "encoding": "base64",
        }))
        .map_err(|error| GitHubError::Encode {
            what,
            detail: error.to_string(),
        })?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/git/blobs", token.repository().api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        let reply = expect_status(reply, 201, what)?;
        let created: ShaReply =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        let expected = blob_id(content);
        if created.sha != expected {
            return Err(GitHubError::Decode {
                what,
                detail: format!("GitHub named the blob {}, not {expected}", created.sha),
            });
        }
        Ok(created.sha)
    }

    /// Creates the tree of the commit on the fork: `entries` on top of `base_tree`.
    async fn create_tree(
        &self,
        token: &InstallationToken,
        base_tree: &str,
        entries: &[NewEntry],
        now: Timestamp,
    ) -> Result<String, GitHubError> {
        let what = "the tree of the commit";
        let authorization = usable(token, now)?;
        let body = serde_json::to_vec(&json!({"base_tree": base_tree, "tree": entries})).map_err(
            |error| GitHubError::Encode {
                what,
                detail: error.to_string(),
            },
        )?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/git/trees", token.repository().api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        let reply = expect_status(reply, 201, what)?;
        let tree: ShaReply =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        Ok(tree.sha)
    }

    /// Creates the commit of `tree` on the fork, with the base as its only parent, and checks the
    /// reply.
    async fn create_commit(
        &self,
        token: &InstallationToken,
        tree: &str,
        push: &Push<'_>,
        now: Timestamp,
    ) -> Result<String, GitHubError> {
        let what = "the commit of the run";
        let authorization = usable(token, now)?;
        let identity = json!({
            "name": COMMIT_NAME,
            "email": COMMIT_EMAIL,
            "date": iso8601(push.committed_at),
        });
        let body = serde_json::to_vec(&json!({
            "message": push.message,
            "tree": tree,
            "parents": [push.base.commit],
            "author": identity,
            "committer": identity,
        }))
        .map_err(|error| GitHubError::Encode {
            what,
            detail: error.to_string(),
        })?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/git/commits", token.repository().api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        let reply = expect_status(reply, 201, what)?;
        let commit: CommitReply =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        let parents: Vec<&str> = commit
            .parents
            .iter()
            .map(|parent| parent.sha.as_str())
            .collect();
        if commit.tree.sha != tree || parents != [push.base.commit.as_str()] {
            return Err(GitHubError::Decode {
                what,
                detail: "GitHub answered a commit with another tree or other parents".to_owned(),
            });
        }
        Ok(commit.sha)
    }

    /// The commit that the branch `branch` of the fork points at, or `None` when it does not
    /// exist.
    async fn branch_commit(
        &self,
        token: &InstallationToken,
        branch: &str,
        now: Timestamp,
    ) -> Result<Option<String>, GitHubError> {
        let authorization = usable(token, now)?;
        let what = "the branch of the run";
        let path = format!("{}/git/ref/heads/{branch}", token.repository().api_path());
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        if reply.status == 404 {
            return Ok(None);
        }
        let reply = expect_status(reply, 200, what)?;
        reference_commit(&reply.body)
            .map(Some)
            .map_err(|detail| GitHubError::Decode { what, detail })
    }

    /// Checks that the commit `found`, which the branch of the run points at, holds this change:
    /// the tree `tree`, and the base as its only parent. The branch is never moved.
    async fn check_branch_commit(
        &self,
        token: &InstallationToken,
        found: &str,
        tree: &str,
        base: &RunBase,
        now: Timestamp,
    ) -> Result<(), GitHubError> {
        let commit =
            self.read_commit(token, found, now)
                .await?
                .ok_or_else(|| GitHubError::Decode {
                    what: "the branch of the run",
                    detail: format!("the fork does not resolve the commit {found} of the branch"),
                })?;
        let parents: Vec<&str> = commit
            .parents
            .iter()
            .map(|parent| parent.sha.as_str())
            .collect();
        if commit.tree.sha == tree && parents == [base.commit.as_str()] {
            Ok(())
        } else {
            Err(GitHubError::BranchMoved {
                fork: token.repository().clone(),
                commit: found.to_owned(),
            })
        }
    }

    /// Opens the pull request of `plan`, unless an earlier attempt opened it.
    pub(super) async fn open_pull_request(
        &self,
        token: &InstallationToken,
        plan: &PullRequestPlan<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        if self.find_pull_request(token, plan, now).await? {
            tracing::info!(fork = %plan.fork, run_id = %plan.run_id, "a retry found the pull request of an earlier attempt");
            return Ok(Written::Found);
        }
        let what = "the pull request";
        let authorization = usable(token, now)?;
        let request = NewPullRequest::new(
            plan.fork,
            plan.run_id,
            plan.base,
            plan.text.clone(),
            plan.draft,
        )?;
        let body = serde_json::to_vec(&request).map_err(|error| GitHubError::Encode {
            what,
            detail: error.to_string(),
        })?;
        let reply = self
            .send(
                Method::Post,
                &format!("{}/pulls", token.repository().api_path()),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        if reply.status == 201 {
            tracing::info!(repository = %token.repository(), run_id = %plan.run_id, "opened the pull request of the run");
            return Ok(Written::Created);
        }
        // Any other reply, a 422 included, only sends the client to look the pull request up.
        if self.find_pull_request(token, plan, now).await? {
            return Ok(Written::Found);
        }
        Err(status_error(reply.status, what))
    }

    /// Whether a pull request from the branch of the run on the fork to the base exists, in any
    /// state. One from that branch to another base fails the write.
    async fn find_pull_request(
        &self,
        token: &InstallationToken,
        plan: &PullRequestPlan<'_>,
        now: Timestamp,
    ) -> Result<bool, GitHubError> {
        let authorization = usable(token, now)?;
        let what = "the pull requests of the branch";
        let branch = branch(plan.run_id);
        let path = format!(
            "{}/pulls?head={}&state=all&per_page=100",
            token.repository().api_path(),
            head(plan.fork, plan.run_id)
        );
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        let reply = expect_status(reply, 200, what)?;
        let pulls: Vec<PullReply> =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: JsonError::of(&error).to_string(),
            })?;
        let mut found = false;
        for pull in pulls {
            let from_fork = pull.head.name == branch
                && pull
                    .head
                    .repo
                    .as_ref()
                    .is_some_and(|repo| plan.fork.is_named(&repo.full_name));
            if !from_fork {
                continue;
            }
            if pull.base.name != plan.base {
                return Err(GitHubError::Patch(format!(
                    "a pull request from {} already targets {}, not {}",
                    head(plan.fork, plan.run_id),
                    pull.base.name,
                    plan.base
                )));
            }
            found = true;
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::units::Timestamp;
    use similar_asserts::assert_eq;

    use super::iso8601;

    #[test]
    fn the_date_of_a_commit_is_utc_to_the_second() {
        // 2026-12-03T00:00:00Z, then 13:05:09.999 later the same day.
        assert_eq!(
            iso8601(Timestamp(1_796_256_000_000)),
            "2026-12-03T00:00:00Z"
        );
        assert_eq!(
            iso8601(Timestamp(1_796_256_000_000 + 47_109_999)),
            "2026-12-03T13:05:09Z"
        );
    }
}
