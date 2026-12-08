// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The one GitHub client of the control plane: every write goes through [`GitHubClient::write`].
//!
//! # Comments
//!
//! The question and the notice are issue comments (issue #14). Each one ends with the hidden
//! marker of its command ([`marker`](super::marker)), and the client looks for that marker on the
//! issue before it posts, so that a retry finds the comment of an earlier attempt instead of
//! posting it twice. The marker is predictable, so the client trusts only a comment whose
//! `performed_via_github_app.client_id` is the client ID of its App: GitHub sets that field, and a
//! user cannot. Should GitHub leave it out, a retry posts the comment again: a duplicate, never a
//! comment hidden by a planted marker.
//!
//! Checked against the REST API description of GitHub, version 2026-03-10, on 2026-12-03:
//! `GET /repos/{owner}/{repo}/issues/{issue_number}/comments` takes `per_page` (at most 100) and
//! `page`, and lists the comments in ascending order of their id; `POST` on the same path takes a
//! `body` and answers 201 with the comment. A comment on a pull request goes through the same
//! path: every pull request is an issue.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use krixis_core::id::{CommandId, RunId};
use krixis_core::run::GitHubWrite;
use krixis_core::units::Timestamp;

use super::apply::PlannedFile;
use super::guard::{GuardedWrite, WriteGuard, WriteKind};
use super::http::{GitHubHttp, Method};
use super::jwt::{Signer, app_jwt};
use super::push::{PullRequestPlan, check_push};
use super::read::RunBase;
use super::repository::{Repository, check_branch};
use super::route::{PullRequestText, Route, check_fork, marker, scan_comments};
use super::rules::{approval_rulesets, cannot_bypass};
use super::settings::GitHubSettings;
use super::token::{InstallationToken, Permissions, TokenRequest, token_from_reply};
use super::{API_URL, API_VERSION, GitHubError, MEDIA_TYPE, USER_AGENT};
use crate::gateway::HttpReply;

/// How many bytes of an error reply an error keeps.
const PREVIEW_LIMIT: usize = 512;
/// The comments of one page of the lookup of a marker: the most that GitHub returns.
const COMMENTS_PER_PAGE: usize = 100;
/// The pages of comments that the lookup of a marker reads, at most: 1,000 comments. A longer
/// issue fails the write instead of posting a comment that might be there already.
pub const MAX_COMMENT_PAGES: u32 = 10;

/// One write that the run asks for.
#[derive(Debug, Clone, Copy)]
pub struct WriteRequest<'a> {
    /// The run.
    pub run_id: &'a RunId,
    /// The idempotency key of the command, which a retry keeps. The writes of issues #7 and #14
    /// derive what they look up on a retry from it and from the run: see
    /// [`marker`](super::marker) and [`branch`](super::branch).
    pub key: CommandId,
    /// The write.
    pub write: &'a GitHubWrite,
    /// The managed repository of the run, from its intent (issue #20).
    pub managed: &'a Repository,
    /// The branch of the managed repository that the pull request targets, for
    /// [`GitHubWrite::OpenPullRequest`].
    pub base: Option<&'a str>,
    /// The comment of [`GitHubWrite::Question`] and [`GitHubWrite::Notice`]: the issue it goes
    /// on, and its text.
    pub comment: Option<IssueComment<'a>>,
    /// The commit of [`GitHubWrite::PushToFork`]: the final patch, and the base it applies to.
    pub push: Option<Push<'a>>,
    /// The title and the description of [`GitHubWrite::OpenPullRequest`].
    pub pull_request: Option<&'a PullRequestText>,
}

/// The commit of the run on its fork (issue #7): the final patch, as the final diff gate read it,
/// on top of the target commit.
#[derive(Debug, Clone, Copy)]
pub struct Push<'a> {
    /// The final patch: the output of `git diff --binary --full-index --no-renames` against the
    /// baseline, which the workspace was seeded from the base commit.
    pub patch: &'a [u8],
    /// The base of the run: the parent of the commit.
    pub base: &'a RunBase,
    /// The message of the commit. The loop writes it from fixed text: never model output.
    pub message: &'a str,
    /// The author and committer date, stored before the first attempt: a retry builds the same
    /// commit.
    pub committed_at: Timestamp,
}

/// A comment on an issue of the managed repository. The client adds the marker of the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssueComment<'a> {
    /// The number of the issue, from the intent of the run (issue #20).
    pub issue: u64,
    /// The text of the comment, in Markdown. The loop writes it from fixed text: never model
    /// output.
    pub body: &'a str,
}

/// The body of `POST /repos/{owner}/{repo}/issues/{issue_number}/comments`.
#[derive(serde::Serialize)]
struct NewComment {
    body: String,
}

/// What a write did. A retry of a write that already happened finds it instead of writing it
/// twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Written {
    /// The write happened now.
    Created,
    /// The write had happened: a retry found it.
    Found,
}

/// The GitHub client of the run: the App JWT, the installation tokens, and the check point of
/// every write.
///
/// - `H` sends the HTTP requests: `worker::Fetch` in the Worker.
/// - `K` signs the App JWT with the private key of the App: Web Crypto in the Worker.
/// - `G` is the check point of every write: [`ManagedGuard`](super::ManagedGuard) in the Worker.
pub struct GitHubClient<H, K, G> {
    pub(super) http: H,
    signer: K,
    pub(super) guard: G,
    pub(super) settings: GitHubSettings,
}

impl<H, K, G> fmt::Debug for GitHubClient<H, K, G> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitHubClient")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl<H: GitHubHttp, K: Signer, G: WriteGuard> GitHubClient<H, K, G> {
    /// The client of the App of `settings`.
    #[must_use]
    pub const fn new(http: H, signer: K, guard: G, settings: GitHubSettings) -> Self {
        Self {
            http,
            signer,
            guard,
            settings,
        }
    }

    /// The settings of the client.
    #[must_use]
    pub const fn settings(&self) -> &GitHubSettings {
        &self.settings
    }

    /// Makes one write, at `now`.
    ///
    /// In order: route the write, which fixes the one repository and the permissions of its token
    /// ([`Route`]); check what needs no request, such as the base branch, the issue of a comment,
    /// or the patch of a push; pass the check point, before any HTTP request; mint the token;
    /// check the fork before a push, and the rulesets of the base branch before a pull request;
    /// write; and revoke the token, whatever happened. See [the module of the push](super) for
    /// the commit and the pull request.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`]: [`GitHubError::Denied`] from the check point.
    pub async fn write(
        &self,
        request: &WriteRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        let route = Route::of(request.write, request.managed, &self.settings)?;
        let base = match (route.kind, request.base) {
            (WriteKind::OpenPullRequest, None) => return Err(GitHubError::MissingBase),
            (_, base) => base,
        };
        if let Some(base) = base {
            check_branch(base).map_err(|error| GitHubError::Route(error.into()))?;
        }
        // Everything the client can check alone is checked before the check point: it takes a
        // slot of the daily write cap.
        let checked = match route.kind {
            WriteKind::Question | WriteKind::Notice => {
                Checked::Comment(check_comment(route.kind, request)?)
            }
            WriteKind::PushToFork => {
                Checked::Push(check_push(request.push.as_ref(), request.run_id)?)
            }
            WriteKind::OpenPullRequest => {
                let text = request
                    .pull_request
                    .filter(|text| !text.title.trim().is_empty())
                    .ok_or(GitHubError::MissingPullRequest)?;
                let fork = self.settings.fork_of(request.managed)?;
                Checked::PullRequest(text, fork)
            }
        };
        self.guard
            .authorize(&GuardedWrite {
                run_id: request.run_id,
                key: request.key,
                kind: route.kind,
                managed: &route.managed,
                target: &route.target,
                now,
            })
            .await?;
        let token = self.token(&route, now).await?;
        let written = match (&checked, request.push.as_ref(), base) {
            (Checked::Comment(comment), _, _) => {
                let marker = marker(request.run_id, request.key);
                self.comment(&token, comment, &marker, now).await
            }
            (Checked::Push(files), Some(push), _) => {
                self.push(&token, &route.managed, request.run_id, push, files, now)
                    .await
            }
            (Checked::PullRequest(text, fork), _, Some(base)) => {
                let plan = PullRequestPlan {
                    fork,
                    run_id: request.run_id,
                    base,
                    text,
                    draft: matches!(request.write, GitHubWrite::OpenPullRequest { draft: true }),
                };
                match self.require_human_approval(&token, base, now).await {
                    Ok(()) => self.open_pull_request(&token, &plan, now).await,
                    Err(error) => Err(error),
                }
            }
            (Checked::Push(_), None, _) | (Checked::PullRequest(..), _, None) => {
                Err(GitHubError::MissingBase)
            }
        };
        self.revoke(&token).await;
        written
    }

    /// Posts `comment` on its issue with `marker` at its end, unless a comment of the issue holds
    /// the marker already: then an earlier attempt of the command posted it.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the token is not usable, a request fails, or the issue has
    /// too many comments to look for the marker.
    async fn comment(
        &self,
        token: &InstallationToken,
        comment: &IssueComment<'_>,
        marker: &str,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        let authorization = usable(token, now)?;
        let path = format!(
            "{}/issues/{}/comments",
            token.repository().api_path(),
            comment.issue
        );
        let what = "the comments of the issue";
        for page in 1..=MAX_COMMENT_PAGES {
            let reply = self
                .send(
                    Method::Get,
                    &format!("{path}?per_page={COMMENTS_PER_PAGE}&page={page}"),
                    &authorization,
                    None,
                    what,
                )
                .await?;
            let reply = expect_status(reply, 200, what)?;
            let (found, count) = scan_comments(&reply.body, marker, self.settings.app_client_id())
                .map_err(|error| GitHubError::Decode {
                    what,
                    detail: error.to_string(),
                })?;
            if let Some(id) = found {
                tracing::info!(
                    repository = %token.repository(),
                    issue = comment.issue,
                    comment = id,
                    "a retry found the comment of an earlier attempt"
                );
                return Ok(Written::Found);
            }
            if count < COMMENTS_PER_PAGE {
                return self
                    .post_comment(&authorization, &path, comment, marker)
                    .await;
            }
        }
        Err(GitHubError::TooManyComments {
            repository: token.repository().clone(),
            issue: comment.issue,
        })
    }

    /// Posts `comment`, with `marker` at its end, on the comments `path` of its issue.
    async fn post_comment(
        &self,
        authorization: &str,
        path: &str,
        comment: &IssueComment<'_>,
        marker: &str,
    ) -> Result<Written, GitHubError> {
        let what = "the comment";
        let body = serde_json::to_vec(&NewComment {
            body: format!("{}\n\n{marker}", comment.body),
        })
        .map_err(|error| GitHubError::Encode {
            what,
            detail: error.to_string(),
        })?;
        let reply = self
            .send(Method::Post, path, authorization, Some(body), what)
            .await?;
        expect_status(reply, 201, what)?;
        Ok(Written::Created)
    }

    /// An installation token for `route`: the one repository it reaches, and its permissions.
    ///
    /// Signs an App JWT, looks up the installation of the repository, then asks for the token.
    /// Every token is minted for one write and lives in memory only. Not public: a token is minted
    /// only by [`write`](Self::write), after the check point, for a route of [`Route::of`].
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the JWT cannot be signed, the App has no active
    /// installation on the repository, or the token reaches more or less than `route` asks for.
    pub(super) async fn token(
        &self,
        route: &Route,
        now: Timestamp,
    ) -> Result<InstallationToken, GitHubError> {
        let token = self.mint(&route.target, route.permissions, now).await?;
        tracing::info!(
            repository = %route.target,
            permissions = ?route.permissions,
            kind = ?route.kind,
            "minted an installation token for one write"
        );
        Ok(token)
    }

    /// An installation token that reaches `target` only, with `permissions` and `metadata: read`.
    /// Only [`token`](Self::token), after the check point of a write, and the reads of
    /// [`resolve_base`](Self::resolve_base) and [`archive`](Self::archive), after the check point
    /// of a read, call it.
    pub(super) async fn mint(
        &self,
        target: &Repository,
        permissions: Permissions,
        now: Timestamp,
    ) -> Result<InstallationToken, GitHubError> {
        let jwt = app_jwt(&self.signer, self.settings.app_client_id(), now)
            .await
            .map_err(GitHubError::Sign)?;
        let authorization = jwt.authorization();
        let installation = self.installation(&authorization, target).await?;
        let body = serde_json::to_vec(&TokenRequest {
            repositories: [target.name()],
            permissions,
        })
        .map_err(|error| GitHubError::Encode {
            what: "the token request",
            detail: error.to_string(),
        })?;
        let what = "the installation token request";
        let reply = self
            .send(
                Method::Post,
                &format!("/app/installations/{installation}/access_tokens"),
                &authorization,
                Some(body),
                what,
            )
            .await?;
        let reply = expect_status(reply, 201, what)?;
        token_from_reply(&reply.body, target, permissions, now)
    }

    /// The id of the installation of the App on `repository`, with the App JWT.
    async fn installation(
        &self,
        authorization: &str,
        repository: &Repository,
    ) -> Result<u64, GitHubError> {
        #[derive(serde::Deserialize)]
        struct Installation {
            id: u64,
            #[serde(default)]
            suspended_at: Option<String>,
        }

        let what = "the installation lookup";
        let path = format!("{}/installation", repository.api_path());
        let reply = self
            .send(Method::Get, &path, authorization, None, what)
            .await?;
        let reply = expect_status(reply, 200, what)?;
        let installation: Installation =
            serde_json::from_slice(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: error.to_string(),
            })?;
        if installation.suspended_at.is_some() {
            return Err(GitHubError::Suspended {
                repository: repository.clone(),
            });
        }
        Ok(installation.id)
    }

    /// Checks, with the token of the fork, that its repository is a fork of `managed`. The operator
    /// creates the fork; the client never trusts the name alone.
    ///
    /// # Errors
    ///
    /// Returns a [`GitHubError`] when the token is not usable, the request fails, or the repository
    /// is not a fork of `managed`.
    pub(super) async fn check_fork(
        &self,
        token: &InstallationToken,
        managed: &Repository,
        now: Timestamp,
    ) -> Result<(), GitHubError> {
        let authorization = usable(token, now)?;
        let what = "the fork lookup";
        let fork = token.repository();
        let reply = self
            .send(Method::Get, &fork.api_path(), &authorization, None, what)
            .await?;
        let reply = expect_status(reply, 200, what)?;
        check_fork(&reply.body, fork, managed)?;
        Ok(())
    }

    /// Checks, with the token of the managed repository, that `base` requires a human approval
    /// that the App can neither give nor bypass: an active ruleset with a `pull_request` rule that
    /// asks for at least one approval, and that the App cannot bypass.
    ///
    /// # Errors
    ///
    /// Returns [`GitHubError::NoApprovalRule`] when no active ruleset requires an approval, and
    /// [`GitHubError::AppCanBypass`] when the App can bypass each one that does.
    pub(super) async fn require_human_approval(
        &self,
        token: &InstallationToken,
        base: &str,
        now: Timestamp,
    ) -> Result<(), GitHubError> {
        check_branch(base).map_err(|error| GitHubError::Route(error.into()))?;
        let authorization = usable(token, now)?;
        let repository = token.repository();
        let what = "the rules of the base branch";
        let path = format!("{}/rules/branches/{base}", repository.api_path());
        let reply = self
            .send(Method::Get, &path, &authorization, None, what)
            .await?;
        let reply = expect_status(reply, 200, what)?;
        let ids = approval_rulesets(&reply.body).map_err(|error| GitHubError::Decode {
            what,
            detail: error.to_string(),
        })?;
        if ids.is_empty() {
            return Err(GitHubError::NoApprovalRule {
                repository: repository.clone(),
                base: base.into(),
            });
        }
        let what = "a ruleset of the base branch";
        for id in ids {
            let path = format!("{}/rulesets/{id}", repository.api_path());
            let reply = self
                .send(Method::Get, &path, &authorization, None, what)
                .await?;
            let reply = expect_status(reply, 200, what)?;
            let blocks = cannot_bypass(&reply.body).map_err(|error| GitHubError::Decode {
                what,
                detail: error.to_string(),
            })?;
            if blocks {
                return Ok(());
            }
        }
        Err(GitHubError::AppCanBypass {
            repository: repository.clone(),
            base: base.into(),
        })
    }

    /// Revokes `token` once its write is over, so that it does not outlive the write. A failure
    /// is logged and ignored: the token expires within the hour anyway.
    pub(super) async fn revoke(&self, token: &InstallationToken) {
        let what = "the token revocation";
        let result = self
            .send(
                Method::Delete,
                "/installation/token",
                &token.authorization(),
                None,
                what,
            )
            .await
            .and_then(|reply| expect_status(reply, 204, what));
        if let Err(error) = result {
            tracing::warn!(repository = %token.repository(), %error, "cannot revoke an installation token");
        }
    }

    /// Sends one request to the API, with the headers that GitHub requires.
    pub(super) async fn send(
        &self,
        method: Method,
        path: &str,
        authorization: &str,
        body: Option<Vec<u8>>,
        what: &'static str,
    ) -> Result<HttpReply, GitHubError> {
        let url = format!("{API_URL}{path}");
        let mut headers = api_headers(authorization);
        if body.is_some() {
            headers.push(("content-type", "application/json"));
        }
        self.http
            .send(method, &url, &headers, body)
            .await
            .map_err(|source| GitHubError::Unreachable { what, source })
    }
}

/// The headers that GitHub requires on every request of the API, with `authorization`.
pub(super) fn api_headers(authorization: &str) -> Vec<(&'static str, &str)> {
    Vec::from([
        ("accept", MEDIA_TYPE),
        ("authorization", authorization),
        ("user-agent", USER_AGENT),
        ("x-github-api-version", API_VERSION),
    ])
}

/// The `Authorization` header of `token`, if the client may still use it at `now`.
pub(super) fn usable(token: &InstallationToken, now: Timestamp) -> Result<String, GitHubError> {
    if token.is_usable(now) {
        Ok(token.authorization())
    } else {
        Err(GitHubError::Expired {
            repository: token.repository().clone(),
        })
    }
}

/// What the client checked of a write before the check point.
enum Checked<'a> {
    /// The comment of a `Question` or a `Notice`.
    Comment(IssueComment<'a>),
    /// The files of the commit of a `PushToFork`.
    Push(Vec<PlannedFile>),
    /// The text of an `OpenPullRequest`, and the fork its head is on.
    PullRequest(&'a PullRequestText, Repository),
}

/// The comment of a `Question` or a `Notice`, checked: an issue number, and a text.
fn check_comment<'a>(
    kind: WriteKind,
    request: &WriteRequest<'a>,
) -> Result<IssueComment<'a>, GitHubError> {
    match request.comment {
        Some(comment) if comment.issue > 0 && !comment.body.trim().is_empty() => Ok(comment),
        _ => Err(GitHubError::MissingComment { kind }),
    }
}

/// `reply` if its status is `status`, or an error that keeps the first bytes of its body.
pub(super) fn expect_status(
    reply: HttpReply,
    status: u16,
    what: &'static str,
) -> Result<HttpReply, GitHubError> {
    if reply.status == status {
        return Ok(reply);
    }
    Err(status_error(reply.status, &reply.body, what))
}

/// The error of a reply with an unexpected `status`, which keeps the first bytes of its `body`.
pub(super) fn status_error(status: u16, body: &[u8], what: &'static str) -> GitHubError {
    let end = body.len().min(PREVIEW_LIMIT);
    GitHubError::Status {
        what,
        status,
        preview: String::from_utf8_lossy(&body[..end]).into_owned(),
    }
}
