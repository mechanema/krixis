// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Where each write goes: the repository its token reaches and the permissions it gets, the pull
//! request from the fork, and what makes a retried write find the one that already happened.
//!
//! | Write             | Token reaches              | Permissions           |
//! | ----------------- | -------------------------- | --------------------- |
//! | `Question`        | the managed repository     | `issues: write`       |
//! | `Notice`          | the managed repository     | `issues: write`       |
//! | `PushToFork`      | the fork, never the other  | `contents: write`     |
//! | `OpenPullRequest` | the managed repository     | `pull_requests: write`|
//!
//! Every token also has `metadata: read`. No token asks for `workflows`: GitHub refuses a
//! reference update that touches a workflow file without it, behind the final diff gate.
//!
//! Checked against the REST API description of GitHub, version 2026-03-10, on 2026-12-03:
//! a pull request across repositories takes `head` as `username:branch`, and `base` names a branch
//! of the repository it is opened on; `maintainer_can_modify` lets the maintainers push to the head
//! branch, and the token of the managed repository has no write access to the fork, so it is
//! `false`; the 422 reply of a validation error lists `errors` with a `code`, and `already_exists`
//! is the code of a value that must be unique ("Troubleshooting the REST API").

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use krixis_core::id::{CommandId, RunId};
use krixis_core::run::GitHubWrite;
use serde::{Deserialize, Serialize};

use super::guard::WriteKind;
use super::repository::{Repository, RepositoryError};
use super::settings::GitHubSettings;
use super::token::Permissions;
use crate::gateway::HttpReply;
use crate::redact::JsonError;

/// A write that the client cannot route.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
    /// The fork owner owns the managed repository.
    #[error(
        "the fork owner owns {managed}: the fork must belong to the factory's own account, not to \
         the owner of the managed repository"
    )]
    SameOwner {
        /// The managed repository.
        managed: Repository,
    },
    /// A repository or a branch is invalid.
    #[error(transparent)]
    Repository(#[from] RepositoryError),
}

/// The route of one write. [`Route::of`] is its only constructor, so that `contents: write` only
/// ever goes with the fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The kind of write.
    pub(super) kind: WriteKind,
    /// The managed repository of the run.
    pub(super) managed: Repository,
    /// The repository that the token reaches: the managed repository, or its fork.
    pub(super) target: Repository,
    /// The permissions of the token.
    pub(super) permissions: Permissions,
}

impl Route {
    /// The kind of write.
    #[must_use]
    pub const fn kind(&self) -> WriteKind {
        self.kind
    }

    /// The managed repository of the run.
    #[must_use]
    pub const fn managed(&self) -> &Repository {
        &self.managed
    }

    /// The repository that the token reaches: the managed repository, or its fork.
    #[must_use]
    pub const fn target(&self) -> &Repository {
        &self.target
    }

    /// The permissions of the token.
    #[must_use]
    pub const fn permissions(&self) -> Permissions {
        self.permissions
    }

    /// The route of `write` for the run on `managed`.
    ///
    /// # Errors
    ///
    /// Returns a [`RouteError`] when the fork of `managed` cannot be named.
    pub fn of(
        write: &GitHubWrite,
        managed: &Repository,
        settings: &GitHubSettings,
    ) -> Result<Self, RouteError> {
        let kind = WriteKind::from(write);
        let (target, permissions) = match kind {
            WriteKind::Question | WriteKind::Notice => (managed.clone(), Permissions::ISSUES_WRITE),
            WriteKind::OpenPullRequest => (managed.clone(), Permissions::PULL_REQUESTS_WRITE),
            WriteKind::PushToFork => (settings.fork_of(managed)?, Permissions::CONTENTS_WRITE),
        };
        Ok(Self {
            kind,
            managed: managed.clone(),
            target,
            permissions,
        })
    }
}

/// The branch of a run on the fork: the run id. It starts with `krixis-` and uses only
/// `[a-z0-9-]`, so it is the same on every retry and safe in a URL path.
#[must_use]
pub fn branch(run_id: &RunId) -> String {
    run_id.as_str().to_owned()
}

/// The `head` of the pull request: `fork_owner:branch`.
#[must_use]
pub fn head(fork: &Repository, run_id: &RunId) -> String {
    format!("{}:{}", fork.owner(), branch(run_id))
}

/// The body of `POST /repos/{owner}/{repo}/pulls` on the managed repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewPullRequest {
    /// The title.
    pub title: String,
    /// `fork_owner:branch`.
    pub head: String,
    /// The branch of the managed repository that the pull request targets.
    pub base: String,
    /// The description.
    pub body: String,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Always `false`: the token of the managed repository cannot write to the fork, and the
    /// branch of the fork belongs to the factory.
    pub maintainer_can_modify: bool,
}

impl NewPullRequest {
    /// The pull request of the run `run_id`, from its branch on `fork` to `base`.
    ///
    /// # Errors
    ///
    /// Returns a [`RouteError`] when `base` is not a branch name that the client accepts.
    pub fn new(
        fork: &Repository,
        run_id: &RunId,
        base: &str,
        text: PullRequestText,
        draft: bool,
    ) -> Result<Self, RouteError> {
        super::repository::check_branch(base)?;
        Ok(Self {
            title: text.title,
            head: head(fork, run_id),
            base: base.to_owned(),
            body: text.body,
            draft,
            maintainer_can_modify: false,
        })
    }
}

/// The title and the description of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestText {
    /// The title.
    pub title: String,
    /// The description.
    pub body: String,
}

/// The hidden marker that a comment of the factory ends with: the run and the idempotency key of
/// the command. A retry of the command looks for it on the issue before it posts.
///
/// The marker is predictable: anyone who can comment on the issue can write it. A retry trusts
/// only a comment that the App of the factory wrote ([`find_marker`]), so a marker planted by
/// someone else cannot hide the comment of the factory.
#[must_use]
pub fn marker(run_id: &RunId, key: CommandId) -> String {
    format!(
        "<!-- krixis-write run={} command={} -->",
        run_id.as_str(),
        key.0
    )
}

/// A comment of `GET /repos/{owner}/{repo}/issues/{issue_number}/comments`.
#[derive(Deserialize)]
struct Comment {
    id: u64,
    #[serde(default)]
    body: Option<String>,
    /// The GitHub App that wrote the comment, if an App did. GitHub sets it; a user cannot.
    #[serde(default)]
    performed_via_github_app: Option<CommentApp>,
}

/// The App of a comment: `performed_via_github_app`, a nullable GitHub App whose `client_id` is a
/// string (REST API description of GitHub, version 2026-03-10, checked on 2026-12-03).
#[derive(Deserialize)]
struct CommentApp {
    #[serde(default)]
    client_id: Option<String>,
}

impl Comment {
    /// Whether the App whose client ID is `app_client_id` wrote this comment and its body holds
    /// `marker`.
    fn is_marked_by(&self, marker: &str, app_client_id: &str) -> bool {
        let by_the_app = self
            .performed_via_github_app
            .as_ref()
            .and_then(|app| app.client_id.as_deref())
            .is_some_and(|client_id| client_id == app_client_id);
        by_the_app
            && self
                .body
                .as_deref()
                .is_some_and(|body| body.contains(marker))
    }
}

/// The id of the comment of `comments`, a page of the comments of an issue, that holds `marker`
/// and that the App whose client ID is `app_client_id` wrote. A comment by anyone else is never
/// taken for the comment of the factory, whatever its body.
///
/// # Errors
///
/// Returns the serde error when the page is not a list of comments.
pub fn find_marker(
    comments: &[u8],
    marker: &str,
    app_client_id: &str,
) -> Result<Option<u64>, serde_json::Error> {
    scan_comments(comments, marker, app_client_id).map(|(found, _)| found)
}

/// The id of the comment of `comments` that [`find_marker`] finds, and how many comments the page
/// holds: a page shorter than asked for is the last one.
///
/// # Errors
///
/// Returns the serde error when the page is not a list of comments.
pub(super) fn scan_comments(
    comments: &[u8],
    marker: &str,
    app_client_id: &str,
) -> Result<(Option<u64>, usize), serde_json::Error> {
    let comments: Vec<Comment> = serde_json::from_slice(comments)?;
    let found = comments
        .iter()
        .find(|comment| comment.is_marked_by(marker, app_client_id))
        .map(|comment| comment.id);
    Ok((found, comments.len()))
}

/// The body of a validation error.
#[derive(Deserialize)]
struct ValidationError {
    #[serde(default)]
    errors: Vec<ValidationItem>,
}

/// One error of a validation error.
#[derive(Deserialize)]
struct ValidationItem {
    #[serde(default)]
    code: String,
}

/// Whether `reply` is a 422 whose errors include the code `already_exists`: the branch, or another
/// unique value, exists. It only says to look the write up: a write is done once the lookup finds
/// it, never on this code alone.
#[must_use]
pub fn already_exists(reply: &HttpReply) -> bool {
    reply.status == 422
        && serde_json::from_slice::<ValidationError>(&reply.body).is_ok_and(|error| {
            error
                .errors
                .iter()
                .any(|item| item.code == "already_exists")
        })
}

/// What `GET /repos/{owner}/{repo}` says about a fork.
#[derive(Deserialize)]
struct RepositoryReply {
    full_name: String,
    fork: bool,
    #[serde(default)]
    parent: Option<ParentReply>,
}

/// The parent of a fork.
#[derive(Deserialize)]
struct ParentReply {
    full_name: String,
}

/// Why a repository is not the fork of a managed repository.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForkError {
    /// The reply is not a repository.
    #[error("the reply is not a repository: {0}")]
    Decode(String),
    /// The reply names another repository.
    #[error("GitHub answered for {found}, not {fork}")]
    Other {
        /// The repository asked for.
        fork: Repository,
        /// The repository of the reply.
        found: String,
    },
    /// The repository is not a fork.
    #[error("{fork} is not a fork: the operator creates it as a fork of {managed}")]
    NotAFork {
        /// The repository asked for.
        fork: Repository,
        /// The managed repository.
        managed: Repository,
    },
    /// The repository is the fork of another repository.
    #[error("{fork} is a fork of {parent}, not of {managed}")]
    OtherParent {
        /// The repository asked for.
        fork: Repository,
        /// The parent of the fork.
        parent: String,
        /// The managed repository.
        managed: Repository,
    },
}

/// Checks that `reply`, the body of `GET /repos/{fork}`, is a fork of `managed`: `fork` is true,
/// and `parent`, the repository it was forked from, is `managed`, ignoring case.
///
/// # Errors
///
/// Returns a [`ForkError`] when the repository is not the fork of `managed`.
pub fn check_fork(reply: &[u8], fork: &Repository, managed: &Repository) -> Result<(), ForkError> {
    let reply: RepositoryReply = serde_json::from_slice(reply)
        .map_err(|error| ForkError::Decode(JsonError::of(&error).to_string()))?;
    if !fork.is_named(&reply.full_name) {
        return Err(ForkError::Other {
            fork: fork.clone(),
            found: reply.full_name,
        });
    }
    if !reply.fork {
        return Err(ForkError::NotAFork {
            fork: fork.clone(),
            managed: managed.clone(),
        });
    }
    match reply.parent {
        Some(parent) if managed.is_named(&parent.full_name) => Ok(()),
        parent => Err(ForkError::OtherParent {
            fork: fork.clone(),
            parent: parent.map_or_else(|| "nothing".to_owned(), |parent| parent.full_name),
            managed: managed.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;

    use krixis_core::id::{CommandId, RunId};
    use krixis_core::run::{CloseReason, GitHubWrite, Phase};
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{
        ForkError, NewPullRequest, PullRequestText, Route, already_exists, check_fork, find_marker,
        marker,
    };
    use crate::gateway::HttpReply;
    use crate::github::{GitHubSettings, Permissions, Repository, WriteKind};

    fn settings() -> GitHubSettings {
        GitHubSettings::new("Iv23liTEST", "krixis-factory").expect("valid")
    }

    fn managed() -> Repository {
        Repository::parse("mechanema/krixis").expect("valid")
    }

    fn fork() -> Repository {
        Repository::parse("krixis-factory/krixis").expect("valid")
    }

    fn run_id() -> RunId {
        RunId::new("krixis-42").expect("valid")
    }

    #[test]
    fn each_write_gets_one_repository_and_its_own_permissions() {
        let cases = [
            (GitHubWrite::Question, managed(), Permissions::ISSUES_WRITE),
            (
                GitHubWrite::Notice {
                    phase: Phase::Closed(CloseReason::QuestionStored),
                },
                managed(),
                Permissions::ISSUES_WRITE,
            ),
            (
                GitHubWrite::OpenPullRequest { draft: false },
                managed(),
                Permissions::PULL_REQUESTS_WRITE,
            ),
            (GitHubWrite::PushToFork, fork(), Permissions::CONTENTS_WRITE),
        ];
        for (write, target, permissions) in cases {
            let route = Route::of(&write, &managed(), &settings()).expect("a route");

            assert_eq!(route.target, target, "{write:?}");
            assert_eq!(route.permissions, permissions, "{write:?}");
            assert_eq!(route.managed, managed());
            assert_eq!(route.kind, WriteKind::from(&write));
        }
    }

    #[test]
    fn contents_are_written_only_on_the_fork() {
        for write in [
            GitHubWrite::Question,
            GitHubWrite::PushToFork,
            GitHubWrite::OpenPullRequest { draft: true },
            GitHubWrite::Notice {
                phase: Phase::Closed(CloseReason::QuestionStored),
            },
        ] {
            let route = Route::of(&write, &managed(), &settings()).expect("a route");

            assert_eq!(
                route.permissions.contents.is_some(),
                route.target == fork(),
                "{write:?}: contents only on the fork, and nothing else there"
            );
            assert!(!route.target.same_as(&managed()) || route.permissions.contents.is_none());
        }
    }

    #[test]
    fn the_pull_request_goes_from_the_fork_to_the_base_of_the_managed_repository() {
        let request = NewPullRequest::new(
            &fork(),
            &run_id(),
            "main",
            PullRequestText {
                title: "Fix the parser".to_owned(),
                body: "Closes #1".to_owned(),
            },
            true,
        )
        .expect("a pull request");

        assert_eq!(
            serde_json::to_value(&request).expect("serializes"),
            json!({
                "title": "Fix the parser",
                "head": "krixis-factory:krixis-42",
                "base": "main",
                "body": "Closes #1",
                "draft": true,
                "maintainer_can_modify": false,
            })
        );
        assert!(
            NewPullRequest::new(
                &fork(),
                &run_id(),
                "../main",
                PullRequestText {
                    title: String::new(),
                    body: String::new(),
                },
                false
            )
            .is_err()
        );
    }

    #[test]
    fn a_retry_finds_its_comment_by_the_marker_of_its_command() {
        let mark = marker(&run_id(), CommandId(7));
        let app = json!({"id": 1, "client_id": "Iv23liTEST"});
        let page = json!([
            {"id": 1, "body": "a human comment"},
            {"id": 2, "body": alloc::format!("The question.\n\n{}", marker(&run_id(), CommandId(70))),
             "performed_via_github_app": app},
            {"id": 3, "body": alloc::format!("The question.\n\n{mark}"), "performed_via_github_app": app},
            {"id": 4, "body": null},
        ]);

        let found = find_marker(page.to_string().as_bytes(), &mark, "Iv23liTEST").expect("a page");

        assert_eq!(mark, "<!-- krixis-write run=krixis-42 command=7 -->");
        assert_eq!(found, Some(3), "command 70 is another command");
        assert_eq!(
            find_marker(b"[]", &mark, "Iv23liTEST").expect("a page"),
            None
        );
        assert!(find_marker(b"{}", &mark, "Iv23liTEST").is_err());
    }

    #[test]
    fn a_marker_that_the_app_did_not_write_is_ignored() {
        let mark = marker(&run_id(), CommandId(7));
        let body = alloc::format!("Nothing to see.\n\n{mark}");
        let page = json!([
            {"id": 1, "body": body},
            {"id": 2, "body": body, "performed_via_github_app": null},
            {"id": 3, "body": body, "performed_via_github_app": {"id": 9, "client_id": "Iv23liOTHER"}},
            {"id": 4, "body": body, "performed_via_github_app": {"id": 9}},
            {"id": 5, "body": body, "performed_via_github_app": {"id": 1, "client_id": "iv23litest"}},
        ]);

        let found = find_marker(page.to_string().as_bytes(), &mark, "Iv23liTEST").expect("a page");

        assert_eq!(
            found, None,
            "a user, another App, or an App with no client ID cannot plant the marker"
        );
    }

    #[test]
    fn already_exists_is_only_the_documented_code_on_a_422() {
        let reply = |status, body: serde_json::Value| HttpReply {
            status,
            body: body.to_string().into_bytes(),
        };

        assert!(already_exists(&reply(
            422,
            json!({"message": "Validation Failed", "errors": [{"code": "already_exists"}]})
        )));
        assert!(!already_exists(&reply(
            422,
            json!({"message": "Validation Failed", "errors": [{"code": "invalid"}]})
        )));
        assert!(!already_exists(&reply(
            409,
            json!({"errors": [{"code": "already_exists"}]})
        )));
        assert!(!already_exists(&reply(422, json!("not an error"))));
    }

    #[test]
    fn the_fork_must_be_a_fork_of_the_managed_repository() {
        let check =
            |body: serde_json::Value| check_fork(body.to_string().as_bytes(), &fork(), &managed());

        assert_eq!(
            check(json!({
                "full_name": "Krixis-Factory/krixis", "fork": true,
                "parent": {"full_name": "Mechanema/Krixis"},
                "source": {"full_name": "someone/else"},
            })),
            Ok(())
        );
        assert!(matches!(
            check(json!({"full_name": "krixis-factory/krixis", "fork": false})),
            Err(ForkError::NotAFork { .. })
        ));
        assert!(matches!(
            check(json!({
                "full_name": "krixis-factory/krixis", "fork": true,
                "parent": {"full_name": "attacker/krixis"},
            })),
            Err(ForkError::OtherParent { .. })
        ));
        assert!(matches!(
            check(json!({"full_name": "krixis-factory/krixis", "fork": true})),
            Err(ForkError::OtherParent { .. })
        ));
        assert!(matches!(
            check(json!({"full_name": "krixis-factory/other", "fork": true})),
            Err(ForkError::Other { .. })
        ));
        assert!(matches!(check(json!([])), Err(ForkError::Decode(_))));
    }
}
