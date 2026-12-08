// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The installation access token: the request that scopes it, and the reply that the client checks
//! before it uses the token.
//!
//! Checked against the REST API description of GitHub, version 2026-03-10, on 2026-12-03
//! (`POST /app/installations/{installation_id}/access_tokens`): the body takes `repositories` (the
//! names of the repositories, without their owner) or `repository_ids`, up to 500, and
//! `permissions`; the token cannot get a repository or a permission that the installation lacks;
//! the 201 reply holds `token` and `expires_at`, and `permissions`, `repository_selection` and
//! `repositories`; the token expires one hour after it is created. Since 2026-04-27 GitHub rolls
//! out a longer, stateless token format: the client never assumes a token length.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use krixis_core::units::{DurationMs, Timestamp};
use serde::{Deserialize, Serialize};

use super::GitHubError;
use super::repository::Repository;

/// How long an installation token lives: one hour after GitHub creates it.
pub const TOKEN_LIFETIME: DurationMs = DurationMs(60 * 60 * 1_000);
/// The client stops using a token this long before it expires: longer than the wall time of an
/// alarm handler (15 minutes), so that a write that starts with a usable token ends with one.
pub const TOKEN_MARGIN: DurationMs = DurationMs(20 * 60 * 1_000);

/// The access level of one permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Read only.
    Read,
    /// Read and write.
    Write,
}

/// The repository permissions of one installation token. Only the permissions that a write of
/// the factory needs are here: a token never asks for another one.
///
/// The `metadata` permission (read) comes with every token: GitHub grants it whether or not the
/// request names it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Permissions {
    /// The Git Data API on the fork: blobs, trees, commits, references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<Access>,
    /// The comments on an issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues: Option<Access>,
    /// The pull requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_requests: Option<Access>,
}

impl Permissions {
    /// `contents: write`: a commit and a branch on the fork.
    pub const CONTENTS_WRITE: Self = Self {
        contents: Some(Access::Write),
        issues: None,
        pull_requests: None,
    };
    /// `contents: read`: the base of a run and the tarball of its target commit, on the managed
    /// repository (issue #7). The only permission that a read asks for.
    pub const CONTENTS_READ: Self = Self {
        contents: Some(Access::Read),
        issues: None,
        pull_requests: None,
    };
    /// `issues: write`: a comment on an issue of the managed repository.
    pub const ISSUES_WRITE: Self = Self {
        contents: None,
        issues: Some(Access::Write),
        pull_requests: None,
    };
    /// `pull_requests: write`: a pull request on the managed repository.
    pub const PULL_REQUESTS_WRITE: Self = Self {
        contents: None,
        issues: None,
        pull_requests: Some(Access::Write),
    };

    /// The permissions as GitHub names them, with their access level.
    fn entries(self) -> impl Iterator<Item = (&'static str, Access)> {
        [
            ("contents", self.contents),
            ("issues", self.issues),
            ("pull_requests", self.pull_requests),
        ]
        .into_iter()
        .filter_map(|(name, access)| access.map(|access| (name, access)))
    }
}

/// The body of the token request: one repository, and the permissions of one write.
#[derive(Debug, Serialize)]
pub(crate) struct TokenRequest<'a> {
    /// The repository, by name: the owner is the account of the installation.
    pub(crate) repositories: [&'a str; 1],
    /// The permissions.
    pub(crate) permissions: Permissions,
}

/// An installation access token, scoped to one repository and the permissions of one write.
///
/// It lives in memory for one write: never stored in SQLite, R2, an artifact, a log, an error
/// message or the sandbox. It never shows in a `Debug` output, and has no `Display`.
pub struct InstallationToken {
    secret: String,
    repository: Repository,
    permissions: Permissions,
    minted_at: Timestamp,
}

impl InstallationToken {
    /// The repository the token reaches: the only one.
    #[must_use]
    pub const fn repository(&self) -> &Repository {
        &self.repository
    }

    /// The permissions of the token.
    #[must_use]
    pub const fn permissions(&self) -> Permissions {
        self.permissions
    }

    /// When the client stops using the token: [`TOKEN_MARGIN`] before it expires.
    #[must_use]
    pub const fn usable_until(&self) -> Timestamp {
        Timestamp(
            self.minted_at
                .saturating_add(TOKEN_LIFETIME)
                .0
                .saturating_sub(TOKEN_MARGIN.0),
        )
    }

    /// Whether the client may still use the token at `now`.
    #[must_use]
    pub const fn is_usable(&self, now: Timestamp) -> bool {
        now.0 < self.usable_until().0
    }

    /// The value of the `Authorization` header.
    pub(crate) fn authorization(&self) -> String {
        format!("Bearer {}", self.secret)
    }
}

impl fmt::Debug for InstallationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstallationToken")
            .field("token", &"<redacted>")
            .field("repository", &self.repository)
            .field("permissions", &self.permissions)
            .field("minted_at", &self.minted_at)
            .finish()
    }
}

/// The 201 reply to a token request. It holds the token: it has no `Debug`, and its decode errors
/// are never kept.
#[derive(Deserialize)]
struct TokenReply {
    token: String,
    /// Required by the API: its absence fails the decode. The client counts the lifetime from
    /// the mint instead of parsing it.
    #[expect(
        dead_code,
        reason = "required by the reply, read only to fail closed when missing"
    )]
    expires_at: String,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
    #[serde(default)]
    repository_selection: Option<String>,
    #[serde(default)]
    repositories: Vec<RepositoryReply>,
}

/// A repository of the token reply.
#[derive(Deserialize)]
struct RepositoryReply {
    full_name: String,
}

/// The token of a 201 reply to a request for `repository` with `permissions`, minted at `now`.
///
/// The client checks the reply before it uses the token, and fails closed: the token must reach
/// `repository` and nothing else, with exactly `permissions` and `metadata: read`.
///
/// # Errors
///
/// Returns [`GitHubError::Decode`] when the reply is not a token reply, and
/// [`GitHubError::Scope`] when the token reaches more, or less, than the request asked for.
pub(crate) fn token_from_reply(
    body: &[u8],
    repository: &Repository,
    permissions: Permissions,
    now: Timestamp,
) -> Result<InstallationToken, GitHubError> {
    // The serde error is dropped: it can quote a value of the reply, and the reply holds the token.
    let reply: TokenReply = serde_json::from_slice(body).map_err(|_| GitHubError::Decode {
        what: "the installation token",
        detail: String::from("not a token reply"),
    })?;
    let valid_token = !reply.token.is_empty()
        && reply
            .token
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\');
    if !valid_token {
        return Err(GitHubError::Decode {
            what: "the installation token",
            detail: String::from("the token is empty or holds a character outside printable ASCII"),
        });
    }
    if reply.repository_selection.as_deref() != Some("selected") {
        return Err(GitHubError::Scope(format!(
            "the token reaches {:?} repositories, not the one selected",
            reply.repository_selection.as_deref().unwrap_or("unknown")
        )));
    }
    let repositories: Vec<&str> = reply
        .repositories
        .iter()
        .map(|reached| reached.full_name.as_str())
        .collect();
    if repositories.len() != 1 || !repository.is_named(repositories[0]) {
        return Err(GitHubError::Scope(format!(
            "the token reaches {repositories:?}, not only {repository}"
        )));
    }
    let expected: BTreeMap<String, String> = permissions
        .entries()
        .map(|(name, access)| (name.to_owned(), access_name(access).to_owned()))
        .collect();
    // `metadata: read` comes with every token. The reply may list it: anything more is refused.
    let mut granted = reply.permissions;
    if granted.get("metadata").map(String::as_str) == Some("read") {
        granted.remove("metadata");
    }
    if granted != expected {
        return Err(GitHubError::Scope(format!(
            "the token has the permissions {granted:?} besides metadata, not {expected:?}"
        )));
    }
    Ok(InstallationToken {
        secret: reply.token,
        repository: repository.clone(),
        permissions,
        minted_at: now,
    })
}

/// The name of `access` in the API.
const fn access_name(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::Write => "write",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::format;

    use krixis_core::units::Timestamp;
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;

    use super::{InstallationToken, Permissions, TokenRequest, token_from_reply};
    use crate::github::{GitHubError, Repository};

    /// A token in the stateless format that GitHub rolls out: longer than 40 characters.
    pub(crate) const TOKEN: &str = "ghs_123456_eyJhbGciOiJSUzI1NiJ9.test-installation-token.sig";

    /// 2026-12-03T00:00:00Z, in milliseconds.
    const NOW: Timestamp = Timestamp(1_796_256_000_000);

    /// A 201 reply for `full_name` with `permissions`.
    pub(crate) fn reply(full_name: &str, permissions: &Value) -> Value {
        json!({
            "token": TOKEN,
            "expires_at": "2026-12-03T01:00:00Z",
            "permissions": permissions,
            "repository_selection": "selected",
            "repositories": [{"id": 1, "name": "krixis", "full_name": full_name}],
        })
    }

    fn fork() -> Repository {
        Repository::parse("krixis-factory/krixis").expect("valid")
    }

    fn mint(body: &Value) -> Result<InstallationToken, GitHubError> {
        token_from_reply(
            body.to_string().as_bytes(),
            &fork(),
            Permissions::CONTENTS_WRITE,
            NOW,
        )
    }

    #[test]
    fn the_request_names_one_repository_and_the_permissions_of_one_write() {
        let request = TokenRequest {
            repositories: ["krixis"],
            permissions: Permissions::CONTENTS_WRITE,
        };

        assert_eq!(
            serde_json::to_value(&request).expect("serializes"),
            json!({"repositories": ["krixis"], "permissions": {"contents": "write"}})
        );
        assert_eq!(
            serde_json::to_value(Permissions::PULL_REQUESTS_WRITE).expect("serializes"),
            json!({"pull_requests": "write"})
        );
        assert_eq!(
            serde_json::to_value(Permissions::ISSUES_WRITE).expect("serializes"),
            json!({"issues": "write"})
        );
    }

    #[test]
    fn a_reply_that_matches_the_request_gives_the_token() {
        let token = mint(&reply(
            "Krixis-Factory/Krixis",
            &json!({"contents": "write", "metadata": "read"}),
        ))
        .expect("a token");

        assert_eq!(token.repository(), &fork());
        assert_eq!(token.permissions(), Permissions::CONTENTS_WRITE);
        assert_eq!(token.authorization(), format!("Bearer {TOKEN}"));
        assert!(
            mint(&reply(
                "krixis-factory/krixis",
                &json!({"contents": "write"})
            ))
            .is_ok(),
            "a reply may leave out metadata"
        );
        assert!(
            mint(&reply(
                "krixis-factory/krixis",
                &json!({"contents": "write", "metadata": "write"})
            ))
            .is_err(),
            "but never widen it"
        );
    }

    #[test]
    fn a_token_that_reaches_more_than_the_request_is_refused() {
        for body in [
            reply(
                "krixis-factory/krixis",
                &json!({"contents": "write", "metadata": "read", "workflows": "write"}),
            ),
            reply(
                "krixis-factory/krixis",
                &json!({"contents": "write", "metadata": "read", "issues": "write"}),
            ),
            reply("krixis-factory/krixis", &json!({"metadata": "read"})),
            reply(
                "mechanema/krixis",
                &json!({"contents": "write", "metadata": "read"}),
            ),
            {
                let mut body = reply(
                    "krixis-factory/krixis",
                    &json!({"contents": "write", "metadata": "read"}),
                );
                body["repository_selection"] = json!("all");
                body
            },
            {
                let mut body = reply(
                    "krixis-factory/krixis",
                    &json!({"contents": "write", "metadata": "read"}),
                );
                body["repositories"]
                    .as_array_mut()
                    .expect("an array")
                    .push(json!({"full_name": "krixis-factory/other"}));
                body
            },
        ] {
            assert!(
                matches!(mint(&body), Err(GitHubError::Scope(_))),
                "{body} should be refused"
            );
        }
    }

    #[test]
    fn a_reply_that_is_not_a_token_is_refused_without_quoting_it() {
        let mut body = reply(
            "krixis-factory/krixis",
            &json!({"contents": "write", "metadata": "read"}),
        );
        body["expires_at"] = Value::Null;

        let error = mint(&body).expect_err("no expiry");

        assert!(matches!(error, GitHubError::Decode { .. }));
        assert!(!format!("{error} {error:?}").contains(TOKEN));
        let mut body = reply(
            "krixis-factory/krixis",
            &json!({"contents": "write", "metadata": "read"}),
        );
        body["token"] = json!("ghs_bad token");
        assert!(matches!(mint(&body), Err(GitHubError::Decode { .. })));
    }

    #[test]
    fn a_token_is_used_until_twenty_minutes_before_it_expires() {
        let token = mint(&reply(
            "krixis-factory/krixis",
            &json!({"contents": "write", "metadata": "read"}),
        ))
        .expect("a token");

        assert!(token.is_usable(NOW));
        assert!(token.is_usable(Timestamp(NOW.0 + 39 * 60 * 1_000)));
        assert!(!token.is_usable(Timestamp(NOW.0 + 40 * 60 * 1_000)));
    }

    #[test]
    fn the_token_never_shows_in_debug_output() {
        let token = mint(&reply(
            "krixis-factory/krixis",
            &json!({"contents": "write", "metadata": "read"}),
        ))
        .expect("a token");

        let debug = format!("{token:?}");

        assert!(!debug.contains(TOKEN), "{debug}");
        assert!(debug.contains("<redacted>"));
    }
}
