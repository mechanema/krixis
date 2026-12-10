// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The client over a fake GitHub: the check point, the token path, the checks before a push and
//! before a pull request, and the token kept out of every output.

use alloc::borrow::ToOwned;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use krixis_core::id::{CommandId, RunId};
use krixis_core::run::{CloseReason, GitHubWrite, Phase};
use krixis_core::units::Timestamp;
use serde_json::{Value, json};
use similar_asserts::assert_eq;

use super::jwt::{SignError, Signer};
use super::token::tests::{TOKEN, reply as token_reply};
use super::{
    API_URL, ArchiveLink, DownloadReply, GitHubClient, GitHubError, GitHubHttp, GitHubSettings,
    GuardedRead, GuardedWrite, IssueComment, ManagedGuard, MemoryCap, Method, NoWritesYet,
    PullRequestText, Push, ReadRequest, RedirectReply, Repository, RunBase, WRITES_OFF,
    WriteDenied, WriteGuard, WriteKind, WriteRequest, Written,
};
use crate::gateway::{HttpError, HttpReply};
use crate::ports::{ArchiveError, ArchiveStream};
use crate::settings::GitHubWriteSettings;

/// 2026-12-03T00:00:00Z, in milliseconds.
const NOW: Timestamp = Timestamp(1_796_256_000_000);

/// One request that the fake GitHub received.
#[derive(Debug, Clone)]
struct Received {
    method: Method,
    path: String,
    headers: Vec<(String, String)>,
    body: Option<Value>,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A fake GitHub: a reply per method and path, 404 for anything else. With
/// [`FakeGitHub::with_comments`], it also keeps the comments of one issue: a `POST` adds one, and
/// a `GET` reads them a page at a time, as GitHub does.
#[derive(Debug, Default)]
struct FakeGitHub {
    routes: Vec<(Method, String, HttpReply)>,
    received: RefCell<Vec<Received>>,
    comments_path: Option<String>,
    comments: RefCell<Vec<Value>>,
    /// The redirects of `get_redirect`: the path, the status and the `Location`.
    redirects: Vec<(String, u16, Option<String>)>,
    /// The archives of `download`: the URL of the link, the status and the bytes.
    downloads: Vec<(String, u16, Vec<u8>)>,
    /// Whether a download gets no reply, with an error that quotes the link.
    download_unreachable: bool,
    /// The Git Data API of the fork, and the pull requests of the managed repository.
    git: Option<RefCell<push::FakeGit>>,
    /// The installations whose token request answers a token with the permissions it asks for,
    /// and the repository of each one.
    tokens: alloc::collections::BTreeMap<u64, String>,
}

/// The path that [`FakeGitHub`] records for a download: the link is never a path of the API.
const DOWNLOAD: &str = "<download>";

/// The archive of [`FakeGitHub`]: its bytes, in chunks of 5.
#[derive(Debug)]
struct FakeArchive(VecDeque<Vec<u8>>);

impl ArchiveStream for FakeArchive {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        Ok(self.0.pop_front())
    }
}

/// Reads `archive` to its end.
fn read_all(mut archive: impl ArchiveStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Some(chunk) =
        pollster::block_on(archive.next_chunk()).expect("the archive should read")
    {
        bytes.extend(chunk);
    }
    bytes
}

impl FakeGitHub {
    /// Keeps the comments of the issue whose comments are at `path`, starting with `comments`.
    fn with_comments(mut self, path: &str, comments: Vec<Value>) -> Self {
        self.comments_path = Some(path.to_owned());
        self.comments = RefCell::new(comments);
        self
    }

    /// The bodies of the comments of the issue.
    fn comment_bodies(&self) -> Vec<String> {
        self.comments
            .borrow()
            .iter()
            .filter_map(|comment| comment["body"].as_str().map(ToOwned::to_owned))
            .collect()
    }

    /// The reply to a request on the comments of the issue, if `path` is theirs.
    fn on_comments(&self, method: Method, path: &str, body: Option<&Value>) -> Option<HttpReply> {
        let base = self.comments_path.as_deref()?;
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        if route != base {
            return None;
        }
        let reply = |status, body: &Value| HttpReply {
            status,
            body: body.to_string().into_bytes(),
        };
        match method {
            Method::Get => {
                let parameter = |name: &str| {
                    query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
                        .and_then(|value| value.parse::<usize>().ok())
                };
                let per_page = parameter("per_page").unwrap_or(30);
                let page = parameter("page").unwrap_or(1);
                let comments = self.comments.borrow();
                let slice: Vec<Value> = comments
                    .iter()
                    .skip((page - 1) * per_page)
                    .take(per_page)
                    .cloned()
                    .collect();
                Some(reply(200, &Value::Array(slice)))
            }
            Method::Post => {
                let mut comments = self.comments.borrow_mut();
                // GitHub records the App whose token posted the comment.
                let comment = json!({
                    "id": 1_000 + comments.len(),
                    "body": body.and_then(|body| body["body"].as_str()),
                    "performed_via_github_app": {"id": 1, "client_id": "Iv23liTEST"},
                });
                comments.push(comment.clone());
                Some(reply(201, &comment))
            }
            Method::Patch | Method::Delete => None,
        }
    }

    /// A token with the permissions that the request asks for, and `metadata: read`, for an
    /// installation of [`FakeGitHub::tokens`].
    fn on_tokens(&self, method: Method, path: &str, body: Option<&Value>) -> Option<HttpReply> {
        let id: u64 = path
            .strip_prefix("/app/installations/")?
            .strip_suffix("/access_tokens")?
            .parse()
            .ok()?;
        let repository = self.tokens.get(&id)?;
        if method != Method::Post {
            return None;
        }
        let mut permissions = body?["permissions"].clone();
        permissions["metadata"] = json!("read");
        Some(HttpReply {
            status: 201,
            body: token_reply(repository, &permissions)
                .to_string()
                .into_bytes(),
        })
    }

    fn on(mut self, method: Method, path: &str, status: u16, body: &Value) -> Self {
        self.routes.push((
            method,
            path.to_owned(),
            HttpReply {
                status,
                body: body.to_string().into_bytes(),
            },
        ));
        self
    }

    fn received(&self) -> Vec<Received> {
        self.received.borrow().clone()
    }
}

impl GitHubHttp for &FakeGitHub {
    type Download = FakeArchive;

    async fn get_redirect(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<RedirectReply, HttpError> {
        let path = url
            .strip_prefix(API_URL)
            .ok_or_else(|| HttpError(format!("not the GitHub API: {url}")))?
            .to_owned();
        self.received.borrow_mut().push(Received {
            method: Method::Get,
            path: path.clone(),
            headers: owned(headers),
            body: None,
        });
        Ok(self
            .redirects
            .iter()
            .find(|(route, _, _)| *route == path)
            .map_or_else(
                || RedirectReply {
                    status: 404,
                    location: None,
                    body: br#"{"message":"Not Found"}"#.to_vec(),
                },
                |(_, status, location)| RedirectReply {
                    status: *status,
                    location: location.clone().map(ArchiveLink::new),
                    body: Vec::new(),
                },
            ))
    }

    async fn download(
        &self,
        link: &ArchiveLink,
        headers: &[(&str, &str)],
    ) -> Result<DownloadReply<Self::Download>, HttpError> {
        self.received.borrow_mut().push(Received {
            method: Method::Get,
            path: DOWNLOAD.to_owned(),
            headers: owned(headers),
            body: None,
        });
        if self.download_unreachable {
            return Err(HttpError(format!("connection reset by {}", link.url())));
        }
        let (status, bytes) = self
            .downloads
            .iter()
            .find(|(url, _, _)| url == link.url())
            .map_or((404, Vec::new()), |(_, status, bytes)| {
                (*status, bytes.clone())
            });
        Ok(DownloadReply {
            status,
            body: FakeArchive(bytes.chunks(5).map(<[u8]>::to_vec).collect()),
        })
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply, HttpError> {
        let path = url
            .strip_prefix(API_URL)
            .ok_or_else(|| HttpError(format!("not the GitHub API: {url}")))?
            .to_owned();
        let body: Option<Value> =
            body.map(|body| serde_json::from_slice(&body).expect("JSON bodies only"));
        self.received.borrow_mut().push(Received {
            method,
            path: path.clone(),
            headers: owned(headers),
            body: body.clone(),
        });
        if let Some(reply) = self.on_comments(method, &path, body.as_ref()) {
            return Ok(reply);
        }
        if let Some(git) = &self.git
            && let Some(reply) = git.borrow_mut().handle(method, &path, body.as_ref())
        {
            return Ok(reply);
        }
        if let Some(reply) = self.on_tokens(method, &path, body.as_ref()) {
            return Ok(reply);
        }
        Ok(self
            .routes
            .iter()
            .find(|(route_method, route_path, _)| *route_method == method && *route_path == path)
            .map_or_else(
                || HttpReply {
                    status: 404,
                    body: br#"{"message":"Not Found"}"#.to_vec(),
                },
                |(_, _, reply)| reply.clone(),
            ))
    }
}

/// The headers of a request, owned.
fn owned(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// Signs with a fixed signature, and counts its calls.
#[derive(Debug, Default)]
struct FakeSigner {
    calls: RefCell<u32>,
}

impl Signer for &FakeSigner {
    async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignError> {
        *self.calls.borrow_mut() += 1;
        Ok(b"fake-signature".to_vec())
    }
}

/// A check point that lets every write through, as [`ManagedGuard`] does for a managed repository
/// under its cap, and records what it saw.
#[derive(Debug, Default)]
struct AllowAll {
    seen: RefCell<Vec<(WriteKind, String, String, u64)>>,
    reads: RefCell<Vec<String>>,
}

impl WriteGuard for &AllowAll {
    async fn authorize(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        self.seen.borrow_mut().push((
            write.kind,
            write.managed.full_name(),
            write.target.full_name(),
            write.key.0,
        ));
        Ok(())
    }

    async fn authorize_read(&self, read: &GuardedRead<'_>) -> Result<(), WriteDenied> {
        self.reads.borrow_mut().push(read.managed.full_name());
        Ok(())
    }
}

fn settings() -> GitHubSettings {
    GitHubSettings::new("Iv23liTEST", "krixis-factory").expect("valid")
}

fn managed() -> Repository {
    Repository::parse("mechanema/krixis").expect("valid")
}

fn run_id() -> RunId {
    RunId::new("krixis-42").expect("valid")
}

fn writes() -> [GitHubWrite; 4] {
    [
        GitHubWrite::Question,
        GitHubWrite::PushToFork,
        GitHubWrite::OpenPullRequest { draft: false },
        GitHubWrite::Notice {
            phase: Phase::Closed(CloseReason::QuestionStored),
        },
    ]
}

/// The issue of the run.
const ISSUE: u64 = 14;
/// The path of the comments of the issue of the run.
const COMMENTS: &str = "/repos/mechanema/krixis/issues/14/comments";
/// The text of the comment of the tests.
const TEXT: &str = "Krixis needs a clarification.";

fn write<G: WriteGuard>(
    client: &GitHubClient<&FakeGitHub, &FakeSigner, G>,
    write: &GitHubWrite,
) -> Result<Written, GitHubError> {
    write_with_key(client, write, CommandId(7))
}

fn write_with_key<G: WriteGuard>(
    client: &GitHubClient<&FakeGitHub, &FakeSigner, G>,
    write: &GitHubWrite,
    key: CommandId,
) -> Result<Written, GitHubError> {
    let managed = managed();
    let run_id = run_id();
    let base = RunBase {
        branch: "main".to_owned(),
        commit: BASE_COMMIT.to_owned(),
    };
    let text = PullRequestText {
        title: "Krixis: change of run krixis-42".to_owned(),
        body: "The change of the run.".to_owned(),
    };
    pollster::block_on(client.write(
        &WriteRequest {
            run_id: &run_id,
            key,
            write,
            managed: &managed,
            base: Some("main"),
            comment: Some(IssueComment {
                issue: ISSUE,
                body: TEXT,
            }),
            push: Some(Push {
                patch: NEW_FILE_PATCH.as_bytes(),
                base: &base,
                message: "Krixis: change of run krixis-42",
                committed_at: NOW,
            }),
            pull_request: Some(&text),
        },
        NOW,
    ))
}

/// A patch that adds `src/new.txt` with `hello`, as `git diff` writes it.
const NEW_FILE_PATCH: &str = "diff --git a/src/new.txt b/src/new.txt\nnew file mode 100644\nindex \
                              0000000000000000000000000000000000000000..\
                              ce013625030ba8dba906f756967f9e9ca394464a\n--- /dev/null\n+++ \
                              b/src/new.txt\n@@ -0,0 +1 @@\n+hello\n";

/// The installation of the App on `repository`, and a token for it with `permissions`.
fn with_token(github: FakeGitHub, repository: &str, id: u64, permissions: &Value) -> FakeGitHub {
    github
        .on(
            Method::Get,
            &format!("/repos/{repository}/installation"),
            200,
            &json!({"id": id, "app_id": 1, "suspended_at": null}),
        )
        .on(
            Method::Post,
            &format!("/app/installations/{id}/access_tokens"),
            201,
            &token_reply(repository, permissions),
        )
        .on(Method::Delete, "/installation/token", 204, &Value::Null)
}

/// A fake GitHub where the fork exists, and the base branch has a ruleset that asks for one
/// approval and that the App cannot bypass.
fn github() -> FakeGitHub {
    let github = with_token(
        FakeGitHub::default(),
        "krixis-factory/krixis",
        11,
        &json!({"contents": "write", "metadata": "read"}),
    );
    github
        .on(
            Method::Get,
            "/repos/mechanema/krixis/installation",
            200,
            &json!({"id": 22, "suspended_at": null}),
        )
        .on(
            Method::Post,
            "/app/installations/22/access_tokens",
            201,
            &token_reply(
                "mechanema/krixis",
                &json!({"pull_requests": "write", "metadata": "read"}),
            ),
        )
        .on(
            Method::Get,
            "/repos/krixis-factory/krixis",
            200,
            &json!({"full_name": "krixis-factory/krixis", "fork": true,
                    "parent": {"full_name": "mechanema/krixis"}}),
        )
        .on(
            Method::Get,
            "/repos/mechanema/krixis/rules/branches/main",
            200,
            &json!([{"type": "pull_request", "ruleset_id": 9,
                     "parameters": {"required_approving_review_count": 1}}]),
        )
        .on(
            Method::Get,
            "/repos/mechanema/krixis/rulesets/9",
            200,
            &json!({"id": 9, "enforcement": "active", "current_user_can_bypass": "never"}),
        )
}

#[test]
fn a_host_without_writes_denies_every_write_before_any_request() {
    let github = github();
    let signer = FakeSigner::default();
    let client = GitHubClient::new(&github, &signer, NoWritesYet, settings());

    for kind in writes() {
        let error = write(&client, &kind).expect_err("every write is denied");

        assert!(
            matches!(error, GitHubError::Denied(_)),
            "{kind:?}: {error:?}"
        );
        assert_eq!(error.to_string(), WRITES_OFF);
    }
    assert!(github.received().is_empty(), "no request reaches GitHub");
    assert_eq!(*signer.calls.borrow(), 0, "no JWT is signed");
}

/// The check point of issue #14 on `mechanema/krixis`, with a cap of `limit`.
fn managed_guard(cap: &MemoryCap, limit: u32) -> ManagedGuard<&MemoryCap> {
    ManagedGuard::new(
        GitHubWriteSettings {
            managed_repositories: vec![Repository::parse("Mechanema/Krixis").expect("valid")],
            daily_write_cap: limit,
        },
        settings(),
        cap,
    )
}

#[test]
fn a_write_that_the_check_point_denies_reaches_no_api() {
    let github = github();
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let unmanaged = ManagedGuard::new(GitHubWriteSettings::default(), settings(), &cap);
    let full = managed_guard(&cap, 0);

    for guard in [&unmanaged, &full] {
        let client = GitHubClient::new(&github, &signer, guard, settings());
        for kind in writes() {
            let error = write(&client, &kind).expect_err("denied");

            assert!(
                matches!(error, GitHubError::Denied(_)),
                "{kind:?}: {error:?}"
            );
        }
    }
    assert!(github.received().is_empty(), "no request reaches GitHub");
    assert_eq!(*signer.calls.borrow(), 0, "no JWT is signed");
}

/// A fake GitHub where the App can comment on the issue of the run, which holds `comments`.
fn commenting(comments: Vec<Value>) -> FakeGitHub {
    with_token(
        FakeGitHub::default(),
        "mechanema/krixis",
        22,
        &json!({"issues": "write", "metadata": "read"}),
    )
    .with_comments(COMMENTS, comments)
}

#[test]
fn a_comment_is_posted_once_with_its_marker_and_a_retry_finds_it() {
    let github = commenting(vec![json!({"id": 1, "body": "a human comment"})]);
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let first = write(&client, &GitHubWrite::Question);
    let retry = write(&client, &GitHubWrite::Question);

    assert_eq!(first.expect("posted"), Written::Created);
    assert_eq!(retry.expect("found"), Written::Found);
    let marker = super::marker(&run_id(), CommandId(7));
    assert_eq!(
        github.comment_bodies(),
        ["a human comment".to_owned(), format!("{TEXT}\n\n{marker}")],
        "one comment, with the marker at its end"
    );
    assert_eq!(
        cap.count(&managed(), super::UtcDay::of(NOW)),
        1,
        "the retry is not a new write"
    );
    let received = github.received();
    let calls: Vec<(Method, &str)> = received
        .iter()
        .map(|request| (request.method, request.path.as_str()))
        .collect();
    let page = "/repos/mechanema/krixis/issues/14/comments?per_page=100&page=1";
    assert_eq!(
        calls,
        [
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, page),
            (Method::Post, COMMENTS),
            (Method::Delete, "/installation/token"),
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, page),
            (Method::Delete, "/installation/token"),
        ]
    );
    assert_eq!(
        received[1].body,
        Some(json!({"repositories": ["krixis"], "permissions": {"issues": "write"}}))
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(received[3].header("authorization"), Some(bearer.as_str()));
}

#[test]
fn the_notice_is_a_comment_too_with_the_marker_of_its_own_command() {
    let github = commenting(Vec::new());
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let notice = GitHubWrite::Notice {
        phase: Phase::Closed(CloseReason::Unanswered),
    };

    let question = write_with_key(&client, &GitHubWrite::Question, CommandId(1));
    let notice = write_with_key(&client, &notice, CommandId(2));

    assert_eq!(question.expect("posted"), Written::Created);
    assert_eq!(
        notice.expect("posted"),
        Written::Created,
        "another command has another marker"
    );
    assert_eq!(github.comment_bodies().len(), 2);
    assert_eq!(cap.count(&managed(), super::UtcDay::of(NOW)), 2);
}

#[test]
fn the_marker_is_looked_for_on_every_page_of_a_long_issue() {
    let marker = super::marker(&run_id(), CommandId(7));
    let mut comments: Vec<Value> = (0..150)
        .map(|id| json!({"id": id, "body": "a human comment"}))
        .collect();
    comments.push(json!({
        "id": 150,
        "body": format!("{TEXT}\n\n{marker}"),
        "performed_via_github_app": {"id": 1, "client_id": "Iv23liTEST"},
    }));
    let github = commenting(comments);
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let written = write(&client, &GitHubWrite::Question);

    assert_eq!(written.expect("found"), Written::Found);
    assert_eq!(github.comment_bodies().len(), 151, "nothing is posted");
}

#[test]
fn a_marker_planted_by_someone_else_does_not_hide_the_comment() {
    // Arrange: someone who can comment on the issue posts the marker of the command first.
    let marker = super::marker(&run_id(), CommandId(7));
    let planted = format!("Nothing to see.\n\n{marker}");
    let github = commenting(vec![
        json!({"id": 1, "body": planted, "user": {"login": "someone", "type": "User"}}),
        json!({"id": 2, "body": planted, "performed_via_github_app": {"id": 9, "client_id": "Iv23liOTHER"}}),
    ]);
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    // Act
    let first = write(&client, &GitHubWrite::Question);
    let retry = write(&client, &GitHubWrite::Question);

    // Assert: the factory posts its own comment once, and its retry finds that one.
    assert_eq!(first.expect("posted"), Written::Created);
    assert_eq!(retry.expect("found"), Written::Found);
    let bodies = github.comment_bodies();
    assert_eq!(bodies.len(), 3, "{bodies:?}");
    assert_eq!(bodies[2], format!("{TEXT}\n\n{marker}"));
}

#[test]
fn an_issue_too_long_to_read_is_not_commented() {
    let comments: Vec<Value> = (0..u64::from(super::MAX_COMMENT_PAGES) * 100)
        .map(|id| json!({"id": id, "body": "a human comment"}))
        .collect();
    let github = commenting(comments);
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = write(&client, &GitHubWrite::Question).expect_err("fails closed");

    assert!(
        matches!(error, GitHubError::TooManyComments { issue: ISSUE, .. }),
        "{error:?}"
    );
    assert!(
        github
            .received()
            .iter()
            .all(|request| request.method != Method::Post || !request.path.contains("/issues/")),
        "no comment is posted"
    );
    assert_eq!(
        github.received().last().map(|request| request.method),
        Some(Method::Delete),
        "the token is revoked"
    );
}

#[test]
fn a_comment_without_an_issue_or_a_text_is_refused_before_the_check_point() {
    let github = commenting(Vec::new());
    let signer = FakeSigner::default();
    let cap = MemoryCap::default();
    let guard = managed_guard(&cap, 5);
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let managed = managed();
    let run_id = run_id();

    for comment in [
        None,
        Some(IssueComment {
            issue: 0,
            body: TEXT,
        }),
        Some(IssueComment {
            issue: ISSUE,
            body: " \n",
        }),
    ] {
        let result = pollster::block_on(client.write(
            &WriteRequest {
                run_id: &run_id,
                key: CommandId(7),
                write: &GitHubWrite::Question,
                managed: &managed,
                base: None,
                comment,
                push: None,
                pull_request: None,
            },
            NOW,
        ));

        assert!(
            matches!(result, Err(GitHubError::MissingComment { .. })),
            "{comment:?}: {result:?}"
        );
    }
    assert!(github.received().is_empty());
    assert_eq!(
        cap.count(&managed, super::UtcDay::of(NOW)),
        0,
        "no slot is taken"
    );
}

#[test]
fn a_base_branch_that_needs_no_human_approval_stops_the_pull_request() {
    for (rules, ruleset, expected) in [
        (json!([]), json!({}), "no active ruleset"),
        (
            json!([{"type": "pull_request", "ruleset_id": 9,
                    "parameters": {"required_approving_review_count": 0}}]),
            json!({}),
            "no active ruleset",
        ),
        (
            json!([{"type": "pull_request", "ruleset_id": 9,
                    "parameters": {"required_approving_review_count": 1}}]),
            json!({"id": 9, "current_user_can_bypass": "always"}),
            "can bypass",
        ),
        (
            json!([{"type": "pull_request", "ruleset_id": 9,
                    "parameters": {"required_approving_review_count": 1}}]),
            json!({"id": 9}),
            "can bypass",
        ),
    ] {
        let mut github = github();
        github.routes.retain(|(_, path, _)| !path.contains("/rule"));
        let github = github
            .on(
                Method::Get,
                "/repos/mechanema/krixis/rules/branches/main",
                200,
                &rules,
            )
            .on(
                Method::Get,
                "/repos/mechanema/krixis/rulesets/9",
                200,
                &ruleset,
            );
        let signer = FakeSigner::default();
        let guard = AllowAll::default();
        let client = GitHubClient::new(&github, &signer, &guard, settings());

        let error = write(&client, &GitHubWrite::OpenPullRequest { draft: true })
            .expect_err("the pull request stops");

        assert!(error.to_string().contains(expected), "{rules}: {error}");
        assert_eq!(
            github.received().last().map(|request| request.method),
            Some(Method::Delete),
            "the token is revoked"
        );
    }
}

#[test]
fn a_fork_that_is_not_a_fork_of_the_managed_repository_stops_the_push() {
    let mut github = github();
    github.routes.retain(|(method, path, _)| {
        !(*method == Method::Get && path == "/repos/krixis-factory/krixis")
    });
    let github = github.on(
        Method::Get,
        "/repos/krixis-factory/krixis",
        200,
        &json!({"full_name": "krixis-factory/krixis", "fork": true,
                "parent": {"full_name": "attacker/krixis"}}),
    );
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = write(&client, &GitHubWrite::PushToFork).expect_err("not a fork of it");

    assert!(matches!(error, GitHubError::Fork(_)), "{error:?}");
}

#[test]
fn a_token_wider_than_its_request_is_never_used() {
    let github = with_token(
        FakeGitHub::default(),
        "krixis-factory/krixis",
        11,
        &json!({"contents": "write", "workflows": "write", "metadata": "read"}),
    );
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = write(&client, &GitHubWrite::PushToFork).expect_err("refused");

    assert!(matches!(error, GitHubError::Scope(_)), "{error:?}");
    assert_eq!(github.received().len(), 2, "the token is never sent");
}

#[test]
fn a_suspended_or_missing_installation_mints_no_token() {
    let suspended = FakeGitHub::default().on(
        Method::Get,
        "/repos/krixis-factory/krixis/installation",
        200,
        &json!({"id": 11, "suspended_at": "2026-12-01T00:00:00Z"}),
    );
    let missing = FakeGitHub::default();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();

    let error = write(
        &GitHubClient::new(&suspended, &signer, &guard, settings()),
        &GitHubWrite::PushToFork,
    )
    .expect_err("suspended");
    assert!(matches!(error, GitHubError::Suspended { .. }), "{error:?}");
    let error = write(
        &GitHubClient::new(&missing, &signer, &guard, settings()),
        &GitHubWrite::PushToFork,
    )
    .expect_err("not installed");
    assert!(
        matches!(error, GitHubError::Status { status: 404, .. }),
        "{error:?}"
    );
    assert_eq!(suspended.received().len(), 1);
    assert_eq!(missing.received().len(), 1);
}

#[test]
fn a_pull_request_without_a_base_branch_is_refused_before_any_request() {
    let github = github();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let managed = managed();
    let run_id = run_id();

    for base in [None, Some("../main"), Some("feature/x")] {
        let result = pollster::block_on(client.write(
            &WriteRequest {
                run_id: &run_id,
                key: CommandId(7),
                write: &GitHubWrite::OpenPullRequest { draft: false },
                managed: &managed,
                base,
                comment: None,
                push: None,
                pull_request: None,
            },
            NOW,
        ));

        assert!(result.is_err(), "{base:?}");
    }
    assert!(github.received().is_empty());
    assert!(guard.seen.borrow().is_empty());
}

/// Collects what the `fmt` subscriber writes.
#[derive(Debug, Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn the_token_and_the_jwt_never_show_in_debug_output_errors_or_logs() {
    // Arrange: a fork check that fails after the token is minted, a revocation that fails, and
    // a scope error: each path that holds a token ends in an error and a log.
    let mut failing = github();
    failing
        .routes
        .retain(|(method, _, _)| *method != Method::Delete);
    let wide = with_token(
        FakeGitHub::default(),
        "krixis-factory/krixis",
        11,
        &json!({"contents": "write", "administration": "write", "metadata": "read"}),
    );
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // The tests run in parallel. With one dispatcher alive, tracing-core caches the interest of a
    // callsite from the default of the thread that reaches it first: another test, with none, would
    // turn this callsite off. A second live dispatcher makes every thread ask each one of them.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    // Act
    let (errors, debug) = tracing::subscriber::with_default(subscriber, || {
        let mut errors = Vec::new();
        let mut debug = Vec::new();
        for github in [&failing, &wide] {
            let client = GitHubClient::new(github, &signer, &guard, settings());
            debug.push(format!("{client:?}"));
            for kind in writes() {
                if let Err(error) = write(&client, &kind) {
                    errors.push(format!("{error}\n{error:?}"));
                }
            }
        }
        let client = GitHubClient::new(&failing, &signer, &guard, settings());
        let route =
            super::Route::of(&GitHubWrite::PushToFork, &managed(), &settings()).expect("a route");
        let token = pollster::block_on(client.token(&route, NOW)).expect("a token");
        debug.push(format!("{token:?}"));
        (errors, debug)
    });

    // Assert
    let jwts: Vec<String> = failing
        .received()
        .iter()
        .filter(|request| request.path.ends_with("/installation"))
        .filter_map(|request| request.header("authorization"))
        .map(|value| value.trim_start_matches("Bearer ").to_owned())
        .collect();
    assert!(!jwts.is_empty(), "the JWT was sent");
    let logs = logs.text();
    assert!(
        logs.contains("minted an installation token") && logs.contains("cannot revoke"),
        "the logs were captured: {logs}"
    );
    assert!(!errors.is_empty());
    for output in errors.iter().chain(&debug).chain(core::iter::once(&logs)) {
        assert!(!output.contains(TOKEN), "the token leaked: {output}");
        for jwt in &jwts {
            assert!(!output.contains(jwt.as_str()), "the JWT leaked: {output}");
        }
    }
}

/// The commit of the read tests.
const BASE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// The link of the archive, with the kind of credential that a link of a private repository
/// carries.
const LINK: &str =
    "https://codeload.example/mechanema/krixis/legacy.tar.gz/0123456?token=LINKSECRET";

/// A fake GitHub for the reads: a token of the managed repository with `contents: read`, its
/// default branch `main`, the head of `main`, and the redirect and the bytes of its tarball.
fn reading() -> FakeGitHub {
    let mut github = with_token(
        FakeGitHub::default(),
        "mechanema/krixis",
        22,
        &json!({"contents": "read", "metadata": "read"}),
    )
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
        &json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": BASE_COMMIT}}),
    );
    github.redirects.push((
        format!("/repos/mechanema/krixis/tarball/{BASE_COMMIT}"),
        302,
        Some(LINK.to_owned()),
    ));
    github
        .downloads
        .push((LINK.to_owned(), 200, b"the gzip tarball".to_vec()));
    github
}

fn read_request<'a>(run_id: &'a RunId, managed: &'a Repository) -> ReadRequest<'a> {
    ReadRequest { run_id, managed }
}

#[test]
fn the_base_is_read_with_a_contents_read_token_through_the_check_point() {
    let github = reading();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());

    let base =
        pollster::block_on(client.resolve_base(&read_request(&run_id, &managed), None, None, NOW))
            .expect("should resolve");

    assert_eq!(
        base,
        RunBase {
            branch: "main".to_owned(),
            commit: BASE_COMMIT.to_owned(),
        }
    );
    assert_eq!(guard.reads.borrow().as_slice(), ["mechanema/krixis"]);
    assert!(guard.seen.borrow().is_empty(), "a read is not a write");
    let received = github.received();
    let calls: Vec<(Method, &str)> = received
        .iter()
        .map(|request| (request.method, request.path.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, "/repos/mechanema/krixis"),
            (Method::Get, "/repos/mechanema/krixis/git/ref/heads/main"),
            (Method::Delete, "/installation/token"),
        ]
    );
    assert_eq!(
        received[1].body,
        Some(json!({"repositories": ["krixis"], "permissions": {"contents": "read"}}))
    );
}

#[test]
fn a_base_that_the_intent_holds_whole_needs_no_request_and_a_bad_one_is_refused() {
    let github = reading();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());
    let request = read_request(&run_id, &managed);

    let whole = pollster::block_on(client.resolve_base(
        &request,
        Some("release-1"),
        Some(BASE_COMMIT),
        NOW,
    ))
    .expect("should take the intent as it is");
    let short = pollster::block_on(client.resolve_base(&request, None, Some("0123456"), NOW));
    let branch = pollster::block_on(client.resolve_base(&request, Some("a/../b"), None, NOW));

    assert_eq!(whole.branch, "release-1");
    assert!(
        matches!(short, Err(GitHubError::InvalidBase(_))),
        "{short:?}"
    );
    assert!(
        matches!(branch, Err(GitHubError::InvalidBase(_))),
        "{branch:?}"
    );
    assert!(github.received().is_empty(), "no request");
    assert!(guard.reads.borrow().is_empty(), "no check point either");
}

#[test]
fn a_reference_that_is_not_a_commit_is_refused() {
    let mut github = reading();
    github
        .routes
        .retain(|(_, path, _)| !path.ends_with("/heads/main"));
    let github = github.on(
        Method::Get,
        "/repos/mechanema/krixis/git/ref/heads/main",
        200,
        &json!({"object": {"type": "tag", "sha": BASE_COMMIT}}),
    );
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());

    let error = pollster::block_on(client.resolve_base(
        &read_request(&run_id, &managed),
        Some("main"),
        None,
        NOW,
    ))
    .expect_err("a tag is not a commit");

    assert!(error.to_string().contains("not a commit"), "{error}");
    assert_eq!(
        github.received().last().map(|request| request.path.clone()),
        Some("/installation/token".to_owned()),
        "the token is revoked"
    );
}

#[test]
fn the_archive_is_downloaded_from_its_link_after_the_token_is_revoked_and_without_it() {
    let github = reading();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());

    let archive =
        pollster::block_on(client.archive(&read_request(&run_id, &managed), BASE_COMMIT, NOW))
            .expect("should open the archive");

    assert_eq!(read_all(archive), b"the gzip tarball");
    assert_eq!(guard.reads.borrow().as_slice(), ["mechanema/krixis"]);
    let received = github.received();
    let calls: Vec<(Method, &str)> = received
        .iter()
        .map(|request| (request.method, request.path.as_str()))
        .collect();
    let redirect = format!("/repos/mechanema/krixis/tarball/{BASE_COMMIT}");
    assert_eq!(
        calls,
        [
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, redirect.as_str()),
            (Method::Delete, "/installation/token"),
            (Method::Get, DOWNLOAD),
        ],
        "the token is revoked before the download"
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(received[2].header("authorization"), Some(bearer.as_str()));
    assert_eq!(
        received[4].headers,
        [("user-agent".to_owned(), "krixis".to_owned())],
        "the download carries no credential of the client"
    );
}

#[test]
fn an_archive_that_cannot_be_downloaded_fails_without_quoting_its_link() {
    let cases = [
        {
            let mut github = reading();
            github.download_unreachable = true;
            github
        },
        {
            let mut github = reading();
            github.downloads[0].1 = 403;
            github
        },
        {
            let mut github = reading();
            github.redirects[0].2 =
                Some("http://codeload.example/plain?token=LINKSECRET".to_owned());
            github
        },
        {
            let mut github = reading();
            github.redirects[0].1 = 200;
            github
        },
    ];
    for github in cases {
        let signer = FakeSigner::default();
        let guard = AllowAll::default();
        let client = GitHubClient::new(&github, &signer, &guard, settings());
        let (run_id, managed) = (run_id(), managed());

        let error =
            pollster::block_on(client.archive(&read_request(&run_id, &managed), BASE_COMMIT, NOW))
                .expect_err("should fail");

        let text = format!("{error}\n{error:?}");
        assert!(!text.contains("LINKSECRET"), "the link leaked: {text}");
        assert!(!text.contains(TOKEN), "the token leaked: {text}");
    }
}

#[test]
fn a_host_without_reads_denies_them_before_any_request() {
    let github = reading();
    let signer = FakeSigner::default();
    let client = GitHubClient::new(&github, &signer, NoWritesYet, settings());
    let (run_id, managed) = (run_id(), managed());

    let error =
        pollster::block_on(client.archive(&read_request(&run_id, &managed), BASE_COMMIT, NOW))
            .expect_err("should be denied");

    assert!(matches!(error, GitHubError::Denied(_)), "{error:?}");
    assert!(github.received().is_empty());
}

mod gates;
mod no_token;
mod push;
