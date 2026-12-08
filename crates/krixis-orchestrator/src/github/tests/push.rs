// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The commit on the fork and the pull request (issue #7), over a fake GitHub that keeps a Git
//! database: the patches come from `git diff`, generated at test time, and the files of the commit
//! are read back from the trees that the client created.

use alloc::borrow::ToOwned;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use krixis_core::id::CommandId;
use krixis_core::run::GitHubWrite;
use krixis_policy::FileMode;
use serde_json::{Value, json};
use similar_asserts::assert_eq;

use super::{
    AllowAll, BASE_COMMIT, FakeGitHub, FakeSigner, NOW, github, managed, run_id, settings,
};
use crate::gateway::HttpReply;
use crate::github::apply::blob_id;
use crate::github::apply::tests::{TestFile, git_patch};
use crate::github::{
    GitHubClient, GitHubError, Method, PullRequestText, Push, RunBase, WriteGuard, WriteRequest,
    Written,
};

/// The path of the fork in the API.
const FORK: &str = "/repos/krixis-factory/krixis";
/// The path of the managed repository in the API.
const MANAGED: &str = "/repos/mechanema/krixis";

/// A node of a tree being written: a blob with its mode, or a tree.
#[derive(Debug, Clone)]
enum Node {
    Blob { mode: String, sha: String },
    Tree(BTreeMap<String, Node>),
}

/// An entry of a stored tree: its mode, its type and its object.
#[derive(Debug, Clone)]
struct Entry {
    mode: String,
    kind: &'static str,
    sha: String,
}

/// The Git database of the fork, and the pull requests of the managed repository.
#[derive(Debug, Default)]
pub(super) struct FakeGit {
    blobs: BTreeMap<String, Vec<u8>>,
    trees: BTreeMap<String, BTreeMap<String, Entry>>,
    commits: BTreeMap<String, (String, Vec<String>)>,
    /// The commits that the fork resolves.
    visible: BTreeSet<String>,
    /// The commits that a sync with the upstream brings.
    upstream: BTreeSet<String>,
    refs: BTreeMap<String, String>,
    pulls: Vec<Value>,
    syncs: u32,
    commits_created: u32,
    blobs_created: u32,
    last_commit: Option<Value>,
    /// The first branch created answers 422, as if its reply were lost.
    ref_race: bool,
    /// The first pull request created answers 422, as if its reply were lost.
    pull_race: bool,
}

fn reply(status: u16, body: &Value) -> HttpReply {
    HttpReply {
        status,
        body: body.to_string().into_bytes(),
    }
}

fn not_found() -> HttpReply {
    reply(404, &json!({"message": "Not Found"}))
}

impl FakeGit {
    /// A fork whose base commit [`BASE_COMMIT`] holds `files`, which the fork resolves if `visible`,
    /// and a sync brings otherwise.
    pub(super) fn with_base(files: &[TestFile<'_>], visible: bool) -> Self {
        let mut git = Self::default();
        let mut root = BTreeMap::new();
        for (path, content, executable) in files {
            let sha = blob_id(content);
            git.blobs.insert(sha.clone(), content.to_vec());
            let mode = if *executable { "100755" } else { "100644" };
            insert(&mut root, path, Some(mode.to_owned()), Some(sha)).expect("a fresh path");
        }
        let tree = git.store(root);
        git.commits
            .insert(BASE_COMMIT.to_owned(), (tree, Vec::new()));
        if visible {
            git.visible.insert(BASE_COMMIT.to_owned());
        } else {
            git.upstream.insert(BASE_COMMIT.to_owned());
        }
        git
    }

    /// Stores a tree, its subtrees first, and returns its id: a digest of its entries.
    fn store(&mut self, nodes: BTreeMap<String, Node>) -> String {
        let mut entries = BTreeMap::new();
        let mut serial = String::new();
        for (name, node) in nodes {
            let entry = match node {
                Node::Blob { mode, sha } => Entry {
                    mode,
                    kind: "blob",
                    sha,
                },
                Node::Tree(children) => Entry {
                    mode: "040000".to_owned(),
                    kind: "tree",
                    sha: self.store(children),
                },
            };
            serial.push_str(&format!("{} {} {}\n", entry.mode, name, entry.sha));
            entries.insert(name, entry);
        }
        let sha = blob_id(format!("tree\n{serial}").as_bytes());
        self.trees.insert(sha.clone(), entries);
        sha
    }

    /// The nodes of the stored tree `sha`, its subtrees loaded.
    fn load(&self, sha: &str) -> BTreeMap<String, Node> {
        self.trees[sha]
            .iter()
            .map(|(name, entry)| {
                let node = if entry.kind == "tree" {
                    Node::Tree(self.load(&entry.sha))
                } else {
                    Node::Blob {
                        mode: entry.mode.clone(),
                        sha: entry.sha.clone(),
                    }
                };
                (name.clone(), node)
            })
            .collect()
    }

    /// The files of the tree `sha`: their content and their mode, by path.
    fn files(&self, sha: &str) -> BTreeMap<String, (Vec<u8>, FileMode)> {
        let mut files = BTreeMap::new();
        self.collect(sha, "", &mut files);
        files
    }

    fn collect(&self, sha: &str, prefix: &str, files: &mut BTreeMap<String, (Vec<u8>, FileMode)>) {
        for (name, entry) in &self.trees[sha] {
            let path = format!("{prefix}{name}");
            if entry.kind == "tree" {
                self.collect(&entry.sha, &format!("{path}/"), files);
            } else {
                let mode = if entry.mode == "100755" {
                    FileMode::Executable
                } else {
                    FileMode::Regular
                };
                files.insert(path, (self.blobs[&entry.sha].clone(), mode));
            }
        }
    }

    /// How many pull requests were opened.
    pub(super) fn pull_count(&self) -> usize {
        self.pulls.len()
    }

    /// The files of the commit that the branch `branch` points at.
    pub(super) fn branch_files(&self, branch: &str) -> BTreeMap<String, (Vec<u8>, FileMode)> {
        let commit = &self.refs[branch];
        self.files(&self.commits[commit].0)
    }

    fn commit_json(&self, sha: &str) -> Value {
        let (tree, parents) = &self.commits[sha];
        json!({
            "sha": sha,
            "tree": {"sha": tree},
            "parents": parents.iter().map(|parent| json!({"sha": parent})).collect::<Vec<_>>(),
        })
    }

    /// The reply to a request of the Git Data API of the fork, or of the pull requests of the
    /// managed repository.
    pub(super) fn handle(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Option<HttpReply> {
        if let Some(rest) = path.strip_prefix(&format!("{MANAGED}/pulls")) {
            return Some(self.on_pulls(method, rest, body));
        }
        let rest = path.strip_prefix(FORK)?;
        let reply = match (method, rest) {
            (Method::Post, "/merge-upstream") => {
                self.syncs += 1;
                let upstream = core::mem::take(&mut self.upstream);
                self.visible.extend(upstream);
                reply(
                    200,
                    &json!({"merge_type": "fast-forward", "base_branch": "main"}),
                )
            }
            (Method::Get, rest) if rest.starts_with("/git/commits/") => {
                let sha = &rest["/git/commits/".len()..];
                if self.visible.contains(sha) {
                    reply(200, &self.commit_json(sha))
                } else {
                    not_found()
                }
            }
            (Method::Get, rest) if rest.starts_with("/git/trees/") => {
                let sha = &rest["/git/trees/".len()..];
                let Some(entries) = self.trees.get(sha) else {
                    return Some(not_found());
                };
                let tree: Vec<Value> = entries
                    .iter()
                    .map(|(name, entry)| {
                        let mut value = json!({"path": name, "mode": entry.mode,
                                               "type": entry.kind, "sha": entry.sha});
                        if entry.kind == "blob" {
                            value["size"] = json!(self.blobs[&entry.sha].len());
                        }
                        value
                    })
                    .collect();
                reply(200, &json!({"sha": sha, "tree": tree, "truncated": false}))
            }
            (Method::Get, rest) if rest.starts_with("/git/blobs/") => {
                let sha = &rest["/git/blobs/".len()..];
                let Some(content) = self.blobs.get(sha) else {
                    return Some(not_found());
                };
                // GitHub cuts the base64 of a blob in lines.
                let encoded = BASE64.encode(content);
                let lines: Vec<&str> = encoded
                    .as_bytes()
                    .chunks(60)
                    .map(|chunk| core::str::from_utf8(chunk).expect("base64 is ASCII"))
                    .collect();
                reply(
                    200,
                    &json!({"sha": sha, "size": content.len(), "encoding": "base64",
                            "content": lines.join("\n")}),
                )
            }
            (Method::Post, "/git/blobs") => {
                let body = body.expect("a blob");
                assert_eq!(body["encoding"], "base64");
                let content = BASE64
                    .decode(body["content"].as_str().expect("content"))
                    .expect("base64");
                let sha = blob_id(&content);
                self.blobs.insert(sha.clone(), content);
                self.blobs_created += 1;
                reply(201, &json!({"sha": sha}))
            }
            (Method::Post, "/git/trees") => {
                let body = body.expect("a tree");
                let base = body["base_tree"].as_str().expect("a base tree");
                assert!(self.trees.contains_key(base), "an unknown base tree");
                let mut root = self.load(base);
                for entry in body["tree"].as_array().expect("entries") {
                    let path = entry["path"].as_str().expect("a path");
                    let sha = entry["sha"].as_str().map(ToOwned::to_owned);
                    assert_eq!(entry["type"], "blob");
                    if let Some(sha) = &sha {
                        assert!(self.blobs.contains_key(sha), "{path}: unknown blob {sha}");
                    }
                    let mode = entry["mode"].as_str().map(ToOwned::to_owned);
                    if insert(&mut root, path, mode, sha).is_err() {
                        return Some(reply(
                            422,
                            &json!({"message": "tree.path contains a malformed path component"}),
                        ));
                    }
                }
                let sha = self.store(root);
                reply(201, &json!({"sha": sha}))
            }
            (Method::Post, "/git/commits") => {
                let body = body.expect("a commit").clone();
                let tree = body["tree"].as_str().expect("a tree").to_owned();
                let parents: Vec<String> = body["parents"]
                    .as_array()
                    .expect("parents")
                    .iter()
                    .map(|parent| parent.as_str().expect("a sha").to_owned())
                    .collect();
                let sha = blob_id(format!("commit\n{body}").as_bytes());
                self.commits.insert(sha.clone(), (tree, parents));
                self.visible.insert(sha.clone());
                self.commits_created += 1;
                self.last_commit = Some(body);
                reply(201, &self.commit_json(&sha))
            }
            (Method::Get, rest) if rest.starts_with("/git/ref/heads/") => {
                let branch = &rest["/git/ref/heads/".len()..];
                match self.refs.get(branch) {
                    Some(sha) => reply(
                        200,
                        &json!({"ref": format!("refs/heads/{branch}"),
                                "object": {"type": "commit", "sha": sha}}),
                    ),
                    None => not_found(),
                }
            }
            (Method::Post, "/git/refs") => {
                let body = body.expect("a reference");
                let branch = body["ref"]
                    .as_str()
                    .and_then(|name| name.strip_prefix("refs/heads/"))
                    .expect("a branch")
                    .to_owned();
                let sha = body["sha"].as_str().expect("a sha").to_owned();
                if self.refs.contains_key(&branch) {
                    return Some(reply(
                        422,
                        &json!({"message": "Reference already exists",
                                "errors": [{"code": "already_exists"}]}),
                    ));
                }
                self.refs.insert(branch, sha);
                if core::mem::take(&mut self.ref_race) {
                    return Some(reply(502, &json!({"message": "Bad Gateway"})));
                }
                reply(201, &json!({"ref": "created"}))
            }
            _ => return None,
        };
        Some(reply)
    }

    fn on_pulls(&mut self, method: Method, rest: &str, body: Option<&Value>) -> HttpReply {
        match method {
            Method::Get => {
                let head = rest
                    .trim_start_matches('?')
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("head="))
                    .expect("a head filter");
                let state = rest.contains("state=all");
                let found: Vec<Value> = self
                    .pulls
                    .iter()
                    .filter(|pull| state && pull["label"] == head)
                    .cloned()
                    .collect();
                reply(200, &Value::Array(found))
            }
            Method::Post => {
                let body = body.expect("a pull request");
                let (owner, branch) = body["head"]
                    .as_str()
                    .and_then(|head| head.split_once(':'))
                    .expect("owner:branch");
                let pull = json!({
                    "number": self.pulls.len() + 1,
                    "label": format!("{owner}:{branch}"),
                    "head": {"ref": branch, "repo": {"full_name": format!("{owner}/krixis")}},
                    "base": {"ref": body["base"]},
                    "draft": body["draft"],
                    "body": body["body"],
                    "maintainer_can_modify": body["maintainer_can_modify"],
                });
                self.pulls.push(pull);
                if core::mem::take(&mut self.pull_race) {
                    return reply(422, &json!({"message": "Validation Failed"}));
                }
                reply(201, &json!({"number": self.pulls.len()}))
            }
            Method::Patch | Method::Delete => not_found(),
        }
    }
}

/// Sets, or removes when `sha` is `None`, the blob at `path` of `root`. Removing a path that does
/// not exist is an error, as GitHub answers it.
fn insert(
    root: &mut BTreeMap<String, Node>,
    path: &str,
    mode: Option<String>,
    sha: Option<String>,
) -> Result<(), ()> {
    let (name, rest) = match path.split_once('/') {
        Some((name, rest)) => (name, Some(rest)),
        None => (path, None),
    };
    match (rest, sha) {
        (None, Some(sha)) => {
            root.insert(
                name.to_owned(),
                Node::Blob {
                    mode: mode.ok_or(())?,
                    sha,
                },
            );
            Ok(())
        }
        (None, None) => root.remove(name).map(|_| ()).ok_or(()),
        (Some(rest), sha) => {
            let deleting = sha.is_none();
            let entry = root
                .entry(name.to_owned())
                .or_insert_with(|| Node::Tree(BTreeMap::new()));
            let Node::Tree(children) = entry else {
                return Err(());
            };
            insert(children, rest, mode, sha)?;
            if deleting && children.is_empty() {
                root.remove(name);
            }
            Ok(())
        }
    }
}

/// The files before and after the change of the tests.
fn files() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let lines: String = (1..=40).map(|line| format!("line {line}\n")).collect();
    let changed = lines
        .replace("line 3\n", "line three\n")
        .replace("line 30\n", "");
    let mut state = 7_u32;
    let logo: Vec<u8> = (0..8_192)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let mut new_logo = logo.clone();
    new_logo[4_000] ^= 0xff;
    (lines.into_bytes(), changed.into_bytes(), logo, new_logo)
}

/// The base of the tests: the fork resolves [`BASE_COMMIT`].
fn base() -> RunBase {
    RunBase {
        branch: "main".to_owned(),
        commit: BASE_COMMIT.to_owned(),
    }
}

/// Pushes `patch` with the idempotency key `key`.
fn push<G: WriteGuard>(
    client: &GitHubClient<&FakeGitHub, &FakeSigner, G>,
    patch: &[u8],
    key: u64,
) -> Result<Written, GitHubError> {
    let managed = managed();
    let run_id = run_id();
    let base = base();
    pollster::block_on(client.write(
        &WriteRequest {
            run_id: &run_id,
            key: CommandId(key),
            write: &GitHubWrite::PushToFork,
            managed: &managed,
            base: None,
            comment: None,
            push: Some(Push {
                patch,
                base: &base,
                message: "Krixis: change of run krixis-42",
                committed_at: NOW,
            }),
            pull_request: None,
        },
        NOW,
    ))
}

/// A fake GitHub where the fork resolves the base of `before`, unless `visible` is false.
fn forked(before: &[TestFile<'_>], visible: bool) -> FakeGitHub {
    let mut github = github();
    github.git = Some(RefCell::new(FakeGit::with_base(before, visible)));
    github
}

fn git(github: &FakeGitHub) -> core::cell::Ref<'_, FakeGit> {
    github.git.as_ref().expect("a Git database").borrow()
}

/// The files of `after`, by path, as the fake reads them back.
fn expected(after: &[TestFile<'_>]) -> BTreeMap<String, (Vec<u8>, FileMode)> {
    after
        .iter()
        .map(|(path, content, executable)| {
            let mode = if *executable {
                FileMode::Executable
            } else {
                FileMode::Regular
            };
            ((*path).to_owned(), (content.to_vec(), mode))
        })
        .collect()
}

#[test]
fn a_push_commits_exactly_the_files_that_the_patch_gives_on_top_of_the_base() {
    // Arrange: a text change, a deletion, a new executable mode, a binary delta, a new binary
    // file and a new empty file.
    let (lines, changed, logo, new_logo) = files();
    let before: [TestFile<'_>; 4] = [
        ("src/lib.rs", &lines, false),
        ("gone.txt", b"bye\n", false),
        ("run.sh", b"#!/bin/sh\n", false),
        ("assets/logo.png", &logo, false),
    ];
    let after: [TestFile<'_>; 6] = [
        ("src/lib.rs", &changed, false),
        ("run.sh", b"#!/bin/sh\n", true),
        ("assets/logo.png", &new_logo, false),
        ("assets/new.bin", &[0, 159, 146, 150, 255], false),
        ("src/empty.txt", b"", false),
        ("tests/greet.rs", b"#[test]\nfn greets() {}\n", false),
    ];
    let patch = git_patch(&before, &after);
    let github = forked(&before, true);
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    // Act
    let written = push(&client, &patch, 7).expect("should push");

    // Assert: the branch of the run holds the files of `after`, on top of the base.
    assert_eq!(written, Written::Created);
    let git = git(&github);
    assert_eq!(git.branch_files("krixis-42"), expected(&after));
    let commit = git.last_commit.clone().expect("a commit");
    assert_eq!(commit["parents"], json!([BASE_COMMIT]));
    assert_eq!(commit["message"], "Krixis: change of run krixis-42");
    let identity = json!({"name": "Krixis", "email": "noreply@krixis.invalid",
                          "date": "2026-12-03T00:00:00Z"});
    assert_eq!(commit["author"], identity);
    assert_eq!(commit["committer"], identity);
    assert_eq!(git.syncs, 0, "the fork resolves the base");
    let received = github.received();
    assert_eq!(
        (received[0].path.as_str(), received[2].path.as_str()),
        ("/repos/krixis-factory/krixis/installation", FORK),
        "the fork is checked first"
    );
    assert!(
        received.iter().all(|request| request.path.starts_with(FORK)
            || request.path.starts_with("/app/")
            || request.path == "/installation/token"),
        "a push reaches the fork only"
    );
    assert_eq!(
        received.last().map(|request| request.path.as_str()),
        Some("/installation/token")
    );
    assert_eq!(guard.seen.borrow().len(), 1, "one slot");
}

#[test]
fn a_retry_finds_the_branch_of_an_earlier_attempt_and_commits_nothing_more() {
    let (lines, changed, _, _) = files();
    let before: [TestFile<'_>; 1] = [("src/lib.rs", &lines, false)];
    let after: [TestFile<'_>; 1] = [("src/lib.rs", &changed, false)];
    let patch = git_patch(&before, &after);
    let github = forked(&before, true);
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let first = push(&client, &patch, 7).expect("should push");
    let branch = git(&github).refs["krixis-42"].clone();
    let retry = push(&client, &patch, 7).expect("should find it");

    assert_eq!((first, retry), (Written::Created, Written::Found));
    let git = git(&github);
    assert_eq!(git.commits_created, 1, "no second commit");
    assert_eq!(git.refs["krixis-42"], branch, "the branch did not move");
}

#[test]
fn a_branch_that_points_at_another_commit_is_never_moved() {
    let (lines, changed, _, _) = files();
    let before: [TestFile<'_>; 1] = [("src/lib.rs", &lines, false)];
    let after: [TestFile<'_>; 1] = [("src/lib.rs", &changed, false)];
    let patch = git_patch(&before, &after);
    let github = forked(&before, true);
    {
        let mut git = github.git.as_ref().expect("a Git database").borrow_mut();
        git.refs
            .insert("krixis-42".to_owned(), BASE_COMMIT.to_owned());
    }
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = push(&client, &patch, 7).expect_err("another commit");

    assert!(
        matches!(error, GitHubError::BranchMoved { .. }),
        "{error:?}"
    );
    assert_eq!(git(&github).refs["krixis-42"], BASE_COMMIT);
    assert_eq!(git(&github).commits_created, 0);
}

#[test]
fn a_lost_reply_to_the_branch_is_found_by_reading_the_branch_again() {
    let (lines, changed, _, _) = files();
    let before: [TestFile<'_>; 1] = [("src/lib.rs", &lines, false)];
    let after: [TestFile<'_>; 1] = [("src/lib.rs", &changed, false)];
    let patch = git_patch(&before, &after);
    let github = forked(&before, true);
    github
        .git
        .as_ref()
        .expect("a Git database")
        .borrow_mut()
        .ref_race = true;
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let written = push(&client, &patch, 7).expect("should find the branch");

    assert_eq!(written, Written::Found);
    assert_eq!(git(&github).branch_files("krixis-42"), expected(&after));
}

#[test]
fn a_fork_without_the_parent_is_synced_once_and_fails_if_the_sync_does_not_bring_it() {
    let (lines, changed, _, _) = files();
    let before: [TestFile<'_>; 1] = [("src/lib.rs", &lines, false)];
    let after: [TestFile<'_>; 1] = [("src/lib.rs", &changed, false)];
    let patch = git_patch(&before, &after);
    let synced = forked(&before, false);
    let stale = forked(&before, false);
    stale
        .git
        .as_ref()
        .expect("a Git database")
        .borrow_mut()
        .upstream
        .clear();
    let signer = FakeSigner::default();
    let guard = AllowAll::default();

    let written = push(
        &GitHubClient::new(&synced, &signer, &guard, settings()),
        &patch,
        7,
    )
    .expect("should push after the sync");
    let error = push(
        &GitHubClient::new(&stale, &signer, &guard, settings()),
        &patch,
        7,
    )
    .expect_err("no parent");

    assert_eq!(written, Written::Created);
    assert_eq!(git(&synced).syncs, 1);
    let sync = synced
        .received()
        .into_iter()
        .find(|request| request.path.ends_with("/merge-upstream"))
        .expect("a sync");
    assert_eq!(sync.body, Some(json!({"branch": "main"})));
    assert!(
        matches!(error, GitHubError::ParentMissing { .. }),
        "{error:?}"
    );
    assert_eq!(git(&stale).commits_created, 0);
}

#[test]
fn a_patch_computed_against_another_base_fails_and_writes_nothing() {
    let (lines, changed, _, _) = files();
    let before: [TestFile<'_>; 1] = [("src/lib.rs", &lines, false)];
    let after: [TestFile<'_>; 1] = [("src/lib.rs", &changed, false)];
    let patch = git_patch(&before, &after);
    let cases: [&[TestFile<'_>]; 3] = [
        &[("src/lib.rs", b"something else\n", false)],
        &[("src/lib.rs", &lines, true)],
        &[("src/other.rs", &lines, false)],
    ];
    for base in cases {
        let github = forked(base, true);
        let signer = FakeSigner::default();
        let guard = AllowAll::default();
        let client = GitHubClient::new(&github, &signer, &guard, settings());

        let error = push(&client, &patch, 7).expect_err("another base");

        assert!(matches!(error, GitHubError::BaseMismatch(_)), "{error:?}");
        let git = git(&github);
        assert_eq!(
            (git.blobs_created, git.commits_created, git.refs.len()),
            (0, 0, 0),
            "nothing is written"
        );
    }
}

#[test]
fn a_new_file_that_the_base_already_has_fails() {
    let after: [TestFile<'_>; 1] = [("src/new.txt", b"hello\n", false)];
    let patch = git_patch(&[], &after);
    let github = forked(&[("src/new.txt", b"hello\n", false)], true);
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = push(&client, &patch, 7).expect_err("the base has it");

    assert!(matches!(error, GitHubError::BaseMismatch(_)), "{error:?}");
}

#[test]
fn a_patch_that_the_gate_refuses_takes_no_slot_and_reaches_no_api() {
    let symlink = format!(
        "diff --git a/link b/link\nnew file mode 120000\nindex {}..{}\n--- /dev/null\n\
         +++ b/link\n@@ -0,0 +1 @@\n+target\n\\ No newline at end of file\n",
        "0".repeat(40),
        blob_id(b"target")
    );
    for patch in [symlink.as_bytes(), b"", b"not a patch\n"] {
        let github = forked(&[], true);
        let signer = FakeSigner::default();
        let guard = AllowAll::default();
        let client = GitHubClient::new(&github, &signer, &guard, settings());

        let error = push(&client, patch, 7).expect_err("refused");

        assert!(matches!(error, GitHubError::Patch(_)), "{error:?}");
        assert!(guard.seen.borrow().is_empty(), "no slot");
        assert!(github.received().is_empty(), "no request");
    }
}

/// Opens the pull request of the run with the idempotency key `key`.
fn open<G: WriteGuard>(
    client: &GitHubClient<&FakeGitHub, &FakeSigner, G>,
    base: &str,
    key: u64,
) -> Result<Written, GitHubError> {
    let managed = managed();
    let run_id = run_id();
    let text = PullRequestText {
        title: "Krixis: change of run krixis-42 for issue #14".to_owned(),
        body: "The change of the run.".to_owned(),
    };
    pollster::block_on(client.write(
        &WriteRequest {
            run_id: &run_id,
            key: CommandId(key),
            write: &GitHubWrite::OpenPullRequest { draft: true },
            managed: &managed,
            base: Some(base),
            comment: None,
            push: None,
            pull_request: Some(&text),
        },
        NOW,
    ))
}

#[test]
fn a_pull_request_is_opened_once_from_the_branch_of_the_run() {
    // Arrange
    let github = forked(&[], true);
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    // Act
    let first = open(&client, "main", 8).expect("should open");
    let retry = open(&client, "main", 8).expect("should find it");

    // Assert
    assert_eq!((first, retry), (Written::Created, Written::Found));
    let git = git(&github);
    assert_eq!(git.pulls.len(), 1, "one pull request");
    let pull = &git.pulls[0];
    assert_eq!(pull["label"], "krixis-factory:krixis-42");
    assert_eq!(pull["base"]["ref"], "main");
    assert_eq!(pull["draft"], true);
    assert_eq!(pull["maintainer_can_modify"], false);
    let received = github.received();
    let calls: Vec<(Method, &str)> = received
        .iter()
        .take(7)
        .map(|request| (request.method, request.path.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, "/repos/mechanema/krixis/rules/branches/main"),
            (Method::Get, "/repos/mechanema/krixis/rulesets/9"),
            (
                Method::Get,
                "/repos/mechanema/krixis/pulls?head=krixis-factory:krixis-42&state=all&per_page=100"
            ),
            (Method::Post, "/repos/mechanema/krixis/pulls"),
            (Method::Delete, "/installation/token"),
        ]
    );
    assert_eq!(
        received[1].body,
        Some(json!({"repositories": ["krixis"], "permissions": {"pull_requests": "write"}}))
    );
}

#[test]
fn a_lost_reply_to_the_pull_request_is_found_by_looking_it_up_again() {
    let github = forked(&[], true);
    github
        .git
        .as_ref()
        .expect("a Git database")
        .borrow_mut()
        .pull_race = true;
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let written = open(&client, "main", 8).expect("should find it");

    assert_eq!(written, Written::Found);
    assert_eq!(git(&github).pulls.len(), 1);
}

#[test]
fn a_pull_request_of_the_branch_to_another_base_fails() {
    let github = forked(&[], true);
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    open(&client, "main", 8).expect("should open");
    let mut github = github;
    github.routes.retain(|(_, path, _)| !path.contains("/rule"));
    let github = github
        .on(
            Method::Get,
            "/repos/mechanema/krixis/rules/branches/develop",
            200,
            &json!([{"type": "pull_request", "ruleset_id": 9,
                     "parameters": {"required_approving_review_count": 1}}]),
        )
        .on(
            Method::Get,
            "/repos/mechanema/krixis/rulesets/9",
            200,
            &json!({"id": 9, "current_user_can_bypass": "never"}),
        );
    let client = GitHubClient::new(&github, &signer, &guard, settings());

    let error = open(&client, "develop", 9).expect_err("another base");

    assert!(
        error.to_string().contains("already targets main"),
        "{error}"
    );
    assert_eq!(git(&github).pulls.len(), 1);
}
