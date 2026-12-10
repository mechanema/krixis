// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The read of the gate file of the managed repository (issue #88): one request of the contents
//! API at the commit of the base, with a `contents: read` token through the check point; the
//! reply must be the blob of a file, not the target of a symbolic link.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use similar_asserts::assert_eq;

use super::{
    AllowAll, BASE_COMMIT, FakeGitHub, FakeSigner, Method, managed, read_request, reading, run_id,
    settings,
};
use crate::github::apply::blob_id;
use crate::github::token::tests::TOKEN;
use crate::github::{GitHubClient, GitHubError, NoWritesYet};
use crate::hard_gates::{HARD_GATES_PATH, MAX_HARD_GATES_BYTES};

/// The path of the request of the gate file at [`BASE_COMMIT`].
fn contents_path() -> String {
    format!("/repos/mechanema/krixis/contents/{HARD_GATES_PATH}?ref={BASE_COMMIT}")
}

/// The gate file of the tests.
const FILE: &[u8] = br#"{"version": 1, "format": ["cargo", "fmt"], "lint": ["cargo", "clippy"], "tests": ["cargo", "test"]}"#;

/// The reply of the contents API for `content` at the gate file, as GitHub writes it: base64 in
/// lines of 60 characters, the blob id of the content, and a download link with a token.
fn file_reply(content: &[u8]) -> Value {
    let encoded = BASE64.encode(content);
    let lines: Vec<String> = encoded
        .as_bytes()
        .chunks(60)
        .map(|line| format!("{}\n", String::from_utf8_lossy(line)))
        .collect();
    json!({
        "type": "file",
        "encoding": "base64",
        "size": content.len(),
        "name": "hard-gates.json",
        "path": HARD_GATES_PATH,
        "content": lines.concat(),
        "sha": blob_id(content),
        "download_url": "https://raw.example/mechanema/krixis/hard-gates.json?token=RAWSECRET",
    })
}

/// A fake GitHub for the reads that answers `reply` with `status` for the gate file.
fn answering(status: u16, reply: &Value) -> FakeGitHub {
    reading().on(Method::Get, &contents_path(), status, reply)
}

/// Reads the gate file from `github` with a check point that allows every read.
fn read(github: &FakeGitHub) -> Result<Option<Vec<u8>>, GitHubError> {
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());
    pollster::block_on(client.hard_gate_file(
        &read_request(&run_id, &managed),
        BASE_COMMIT,
        super::NOW,
    ))
}

#[test]
fn the_gate_file_is_read_at_the_commit_with_a_contents_read_token_through_the_check_point() {
    // Arrange
    let github = answering(200, &file_reply(FILE));
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let (run_id, managed) = (run_id(), managed());

    // Act
    let file = pollster::block_on(client.hard_gate_file(
        &read_request(&run_id, &managed),
        BASE_COMMIT,
        super::NOW,
    ))
    .expect("should read the file");

    // Assert
    assert_eq!(file.as_deref(), Some(FILE));
    assert_eq!(guard.reads.borrow().as_slice(), ["mechanema/krixis"]);
    assert!(guard.seen.borrow().is_empty(), "a read is not a write");
    let received = github.received();
    let calls: Vec<(Method, &str)> = received
        .iter()
        .map(|request| (request.method, request.path.as_str()))
        .collect();
    let contents = contents_path();
    assert_eq!(
        calls,
        [
            (Method::Get, "/repos/mechanema/krixis/installation"),
            (Method::Post, "/app/installations/22/access_tokens"),
            (Method::Get, contents.as_str()),
            (Method::Delete, "/installation/token"),
        ]
    );
    assert_eq!(
        received[1].body,
        Some(json!({"repositories": ["krixis"], "permissions": {"contents": "read"}}))
    );
}

#[test]
fn a_commit_without_a_gate_file_reads_as_none() {
    let github = reading();

    let file = read(&github).expect("a 404 is no file");

    assert_eq!(file, None);
    assert_eq!(
        github.received().last().map(|request| request.path.clone()),
        Some("/installation/token".to_owned()),
        "the token is revoked"
    );
}

#[test]
fn a_reply_that_is_not_the_blob_of_a_file_is_refused_without_quoting_it() {
    let link = {
        // GitHub answers the content of the target, with the blob id of the link.
        let mut reply = file_reply(FILE);
        reply["sha"] = json!(blob_id(b"../ci/gates.json"));
        reply
    };
    let large = {
        let content = vec![b' '; usize::try_from(MAX_HARD_GATES_BYTES).expect("fits") + 1];
        file_reply(&content)
    };
    let cases: [(&str, Value, &str); 7] = [
        ("a symbolic link", link, "is a symbolic link"),
        (
            "a directory",
            json!([{"type": "file", "name": "a.json", "path": ".krixis/hard-gates.json/a.json"}]),
            "is a directory",
        ),
        (
            "a submodule",
            json!({"type": "submodule", "path": HARD_GATES_PATH, "size": 0, "sha": BASE_COMMIT}),
            "is a submodule, not a file",
        ),
        ("a file above the cap", large, "above the 16384 bytes"),
        (
            "another path",
            {
                let mut reply = file_reply(FILE);
                reply["path"] = json!("README.md");
                reply
            },
            "another path",
        ),
        (
            "no base64",
            {
                let mut reply = file_reply(FILE);
                reply["encoding"] = json!("none");
                reply["content"] = json!("");
                reply
            },
            "not in base64",
        ),
        (
            "another size",
            {
                let mut reply = file_reply(FILE);
                reply["size"] = json!(3);
                reply
            },
            "does not have the size",
        ),
    ];
    for (case, reply, expected) in cases {
        let github = answering(200, &reply);

        let error = read(&github).expect_err(case);

        let text = format!("{error}\n{error:?}");
        assert!(
            matches!(error, GitHubError::Decode { .. }),
            "{case}: {text}"
        );
        assert!(text.contains(expected), "{case}: {text}");
        for secret in ["cargo", "RAWSECRET", TOKEN] {
            assert!(
                !text.contains(secret),
                "{case}: the error quotes {secret}: {text}"
            );
        }
    }
}

#[test]
fn another_status_fails_the_read() {
    let github = answering(
        403,
        &json!({"message": "Resource not accessible by integration"}),
    );

    let error = read(&github).expect_err("a 403 is not a missing file");

    assert!(
        matches!(error, GitHubError::Status { status: 403, .. }),
        "{error:?}"
    );
}

#[test]
fn a_bad_commit_or_a_host_without_reads_makes_no_request() {
    let github = answering(200, &file_reply(FILE));
    let signer = FakeSigner::default();
    let guard = AllowAll::default();
    let client = GitHubClient::new(&github, &signer, &guard, settings());
    let denied = GitHubClient::new(&github, &signer, NoWritesYet, settings());
    let (run_id, managed) = (run_id(), managed());
    let request = read_request(&run_id, &managed);

    let short = pollster::block_on(client.hard_gate_file(&request, "0123456", super::NOW));
    let off = pollster::block_on(denied.hard_gate_file(&request, BASE_COMMIT, super::NOW));

    assert!(
        matches!(short, Err(GitHubError::InvalidBase(_))),
        "{short:?}"
    );
    assert!(matches!(off, Err(GitHubError::Denied(_))), "{off:?}");
    assert!(github.received().is_empty(), "no request");
}
