// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The client of the role lookup App: a GitHub App of its own, with the "Metadata" permission
//! (read) only, never the factory's App (ADR-0003, adopted default 5).
//!
//! One lookup makes four requests, each checked before the next:
//!
//! 1. `GET /repos/{owner}/{repo}/installation`, with the App JWT: the installation on the
//!    repository.
//! 2. `POST /app/installations/{installation_id}/access_tokens`, with the JWT, for that one
//!    repository and `metadata: read`. The reply must reach that repository only, with no other
//!    permission: anything more is refused before the token is used.
//! 3. `GET /repos/{owner}/{repo}/collaborators/{username}/permission`, with the token. Only
//!    `role_name` is read; `permission` is never decoded. A `404` means that the login is not a
//!    collaborator.
//! 4. `DELETE /installation/token`, with the token, once the role is read. A failure there changes
//!    nothing to the answer: it is kept as a warning, and the token expires within the hour.
//!
//! The token and the JWT live in memory for one lookup: never in a log, an error or the queue. The
//! host signs the JWT with the Web Crypto API of the Workers runtime, so the private key stays out
//! of this module.
//!
//! This is a thin copy of the token client of `krixis-orchestrator` (`github::jwt`, `github::key`,
//! `github::token`), which the ingress does not depend on: its JWT and token headers and its reply
//! check are private to that crate, its `Permissions` has no `metadata`, and the crate pulls the
//! whole run loop. Merging the two is a follow-up of issue #20.
//!
//! Checked against the REST API description of GitHub on 2026-12-04: the three endpoints exist
//! with these methods; the permission reply requires `permission`, `role_name` and `user`, and
//! documents that `permission` maps the Maintain role to `write` and the Triage role to `read`;
//! the permission endpoint answers `200` or `404`; `metadata` is a permission of an installation
//! token.

use core::cell::RefCell;
use core::fmt;
use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use krixis_core::units::Timestamp;
use serde::{Deserialize, Serialize};

use crate::authorize::{LookupError, RoleLookup, RoleReply};
use crate::names::Repository;

/// The REST API of GitHub.com.
pub const API_URL: &str = "https://api.github.com";
/// The REST API version that the client sends, as `krixis-orchestrator` does.
pub const API_VERSION: &str = "2026-03-10";
/// The media type that GitHub recommends in `Accept`.
const MEDIA_TYPE: &str = "application/vnd.github+json";
/// The `User-Agent` of every request: GitHub refuses a request without one.
const USER_AGENT: &str = "krixis-ingress";
/// How far `iat` lies in the past, in seconds: GitHub recommends 60, against clock drift.
const ISSUED_BEFORE_S: u64 = 60;
/// How far `exp` lies in the future, in seconds: GitHub accepts at most 10 minutes.
const EXPIRES_AFTER_S: u64 = 9 * 60;
/// The header of every JWT of the App.
const JWT_HEADER: &str = r#"{"alg":"RS256","typ":"JWT"}"#;

/// The HTTP methods of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `DELETE`.
    Delete,
}

/// The reply to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: Vec<u8>,
}

/// One HTTP request, as the host sends it: `worker::Fetch` in the Worker.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and the Worker \
              awaits on one thread"
)]
pub trait Http {
    /// Sends one request and reads the whole reply.
    ///
    /// The headers hold a credential: the host never logs them, and never puts them in an error.
    ///
    /// # Errors
    ///
    /// Returns an [`HttpError`] when no reply came. An HTTP error status is a reply.
    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply, HttpError>;
}

/// An HTTP request that got no reply. Its message holds no credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HttpError(pub String);

/// A signature that failed. Its message holds no key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SignError(pub String);

/// A private key that the host cannot use. No variant holds key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// The value is not one PEM block.
    #[error("the private key of the role lookup App is not one PEM block")]
    NotPem,
    /// The key is the PKCS#1 file that GitHub hands out.
    #[error(
        "the private key of the role lookup App is in PKCS#1, as GitHub hands it out: convert it \
         to PKCS#8 with `openssl pkcs8 -topk8 -nocrypt` first"
    )]
    Pkcs1,
    /// The PEM block is not an unencrypted PKCS#8 private key.
    #[error("the PEM block is not an unencrypted PKCS#8 private key")]
    OtherLabel,
    /// The body of the PEM block is not base64, or not a DER structure.
    #[error("the body of the PEM block is not a DER-encoded key")]
    Body,
}

/// Signs with the private key of the App: RSASSA-PKCS1-v1_5 with SHA-256 (`RS256`).
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of Web Crypto are not Send"
)]
pub trait Signer {
    /// The `RS256` signature of `message`.
    ///
    /// # Errors
    ///
    /// Returns a [`SignError`] when the key cannot be loaded or the signature fails.
    async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignError>;
}

/// The private key of the role lookup App, as the Worker secret holds it: a PKCS#8 PEM block,
/// converted from the PKCS#1 file that GitHub hands out, as for the factory's App.
///
/// The labels of the PEM armor are built from pieces, never written whole: the prek hook
/// `detect-private-key` and gitleaks flag the whole label in any file.
pub struct Pkcs8Der(Vec<u8>);

impl Pkcs8Der {
    /// The DER bytes, for the key import of the host.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Pkcs8Der {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Pkcs8Der(<redacted>)")
    }
}

/// The DER bytes of the unencrypted PKCS#8 PEM block `pem`.
///
/// # Errors
///
/// Returns a [`KeyError`] when `pem` is not one such block, without quoting it. A PKCS#1 key, as
/// GitHub hands it out, gets [`KeyError::Pkcs1`], which names the conversion.
pub fn pkcs8_der(pem: &str) -> Result<Pkcs8Der, KeyError> {
    let pkcs8 = concat!("PRIVATE", " KEY");
    let pkcs1 = concat!("RSA PRIVATE", " KEY");
    let mut lines = pem.trim().lines().map(str::trim);
    let label = lines
        .next()
        .and_then(|line| line.strip_prefix("-----BEGIN "))
        .and_then(|line| line.strip_suffix("-----"))
        .ok_or(KeyError::NotPem)?;
    if label == pkcs1 {
        return Err(KeyError::Pkcs1);
    }
    if label != pkcs8 {
        return Err(KeyError::OtherLabel);
    }
    let end = format!("-----END {label}-----");
    let mut body = String::new();
    let mut ended = false;
    for line in lines {
        if ended {
            if !line.is_empty() {
                return Err(KeyError::NotPem);
            }
        } else if line == end {
            ended = true;
        } else {
            body.push_str(line);
        }
    }
    if !ended {
        return Err(KeyError::NotPem);
    }
    // The decode error is dropped: its message quotes a byte of the input.
    let der = STANDARD.decode(body).map_err(|_| KeyError::Body)?;
    if der.first() != Some(&0x30) {
        return Err(KeyError::Body);
    }
    Ok(Pkcs8Der(der))
}

/// The claims of the App JWT.
#[derive(Debug, Serialize)]
struct Claims<'a> {
    iat: u64,
    exp: u64,
    iss: &'a str,
}

/// A credential for one lookup: the App JWT or the installation token. It never shows in a
/// `Debug` output, and has no `Display`.
struct Bearer(String);

impl Bearer {
    fn header(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for Bearer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Bearer(<redacted>)")
    }
}

#[derive(Deserialize)]
struct InstallationReply {
    id: u64,
}

#[derive(Serialize)]
struct TokenRequest<'a> {
    repositories: [&'a str; 1],
    permissions: TokenPermissions,
}

#[derive(Serialize)]
struct TokenPermissions {
    metadata: &'static str,
}

/// The 201 reply to a token request. It holds the token: it has no `Debug`, and its decode errors
/// are never kept.
#[derive(Deserialize)]
struct TokenReply {
    token: String,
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
    repositories: Vec<TokenRepository>,
}

#[derive(Deserialize)]
struct TokenRepository {
    full_name: String,
}

/// The permission reply: only `role_name`. `permission` is not a field, so it is never read.
#[derive(Deserialize)]
struct PermissionReply {
    role_name: String,
}

/// The role lookup App, for one delivery.
pub struct RoleLookupApp<H, S> {
    http: H,
    signer: S,
    client_id: String,
    now: Timestamp,
    warnings: RefCell<Vec<String>>,
}

impl<H, S> fmt::Debug for RoleLookupApp<H, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RoleLookupApp")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl<H: Http, S: Signer> RoleLookupApp<H, S> {
    /// The App `client_id`, whose JWT is issued at `now` and signed by `signer`.
    pub fn new(http: H, signer: S, client_id: &str, now: Timestamp) -> Self {
        Self {
            http,
            signer,
            client_id: client_id.to_owned(),
            now,
            warnings: RefCell::new(Vec::new()),
        }
    }

    /// What went wrong without changing an answer, such as a token that could not be revoked.
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.borrow().clone()
    }

    async fn jwt(&self) -> Result<Bearer, LookupError> {
        let seconds = self.now.0 / 1_000;
        let claims = Claims {
            iat: seconds.saturating_sub(ISSUED_BEFORE_S),
            exp: seconds.saturating_add(EXPIRES_AFTER_S),
            iss: &self.client_id,
        };
        let claims = serde_json::to_vec(&claims).map_err(|error| {
            LookupError::Failed(format!("cannot encode the JWT claims: {error}"))
        })?;
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(JWT_HEADER),
            URL_SAFE_NO_PAD.encode(claims)
        );
        let signature = self
            .signer
            .sign_rs256(input.as_bytes())
            .await
            .map_err(|error| LookupError::Failed(format!("cannot sign the App JWT: {error}")))?;
        if signature.is_empty() {
            return Err(LookupError::Failed(
                "the signer returned an empty signature".into(),
            ));
        }
        Ok(Bearer(format!(
            "{input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        )))
    }

    async fn call(
        &self,
        what: &str,
        method: Method,
        path: &str,
        bearer: &Bearer,
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply, LookupError> {
        let authorization = bearer.header();
        let mut headers = vec![
            ("Accept", MEDIA_TYPE),
            ("Authorization", authorization.as_str()),
            ("User-Agent", USER_AGENT),
            ("X-GitHub-Api-Version", API_VERSION),
        ];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        self.http
            .send(method, &format!("{API_URL}{path}"), &headers, body)
            .await
            .map_err(|error| {
                LookupError::Failed(format!("no reply from GitHub to {what}: {error}"))
            })
    }

    async fn token(&self, repository: &Repository) -> Result<Bearer, LookupError> {
        let jwt = self.jwt().await?;
        let path = format!(
            "/repos/{}/{}/installation",
            repository.owner(),
            repository.name()
        );
        let reply = self
            .call("the installation lookup", Method::Get, &path, &jwt, None)
            .await?;
        expect_status("the installation lookup", &reply, 200)?;
        let installation: InstallationReply = decode("the installation lookup", &reply)?;
        let request = TokenRequest {
            repositories: [repository.name()],
            permissions: TokenPermissions { metadata: "read" },
        };
        let body = serde_json::to_vec(&request).map_err(|error| {
            LookupError::Failed(format!("cannot encode the token request: {error}"))
        })?;
        let path = format!("/app/installations/{}/access_tokens", installation.id);
        let reply = self
            .call("the token request", Method::Post, &path, &jwt, Some(body))
            .await?;
        expect_status("the token request", &reply, 201)?;
        token_from_reply(&reply.body, repository)
    }
}

impl<H: Http, S: Signer> RoleLookup for RoleLookupApp<H, S> {
    async fn role(&self, repository: &Repository, login: &str) -> Result<RoleReply, LookupError> {
        let token = self.token(repository).await?;
        let path = format!(
            "/repos/{}/{}/collaborators/{login}/permission",
            repository.owner(),
            repository.name()
        );
        let result = self
            .call("the permission lookup", Method::Get, &path, &token, None)
            .await
            .and_then(|reply| {
                if reply.status == 404 {
                    return Ok(RoleReply::NotCollaborator);
                }
                expect_status("the permission lookup", &reply, 200)?;
                let permission: PermissionReply = decode("the permission lookup", &reply)?;
                Ok(RoleReply::RoleName(permission.role_name))
            });
        // The answer stands whatever the revocation does.
        match self
            .call(
                "the token revocation",
                Method::Delete,
                "/installation/token",
                &token,
                None,
            )
            .await
        {
            Ok(reply) if reply.status == 204 => {}
            Ok(reply) => self.warnings.borrow_mut().push(format!(
                "GitHub answered HTTP {} to the token revocation",
                reply.status
            )),
            Err(error) => self.warnings.borrow_mut().push(error.to_string()),
        }
        result
    }
}

fn expect_status(what: &str, reply: &HttpReply, status: u16) -> Result<(), LookupError> {
    if reply.status == status {
        Ok(())
    } else {
        Err(LookupError::Failed(format!(
            "GitHub answered HTTP {} to {what}",
            reply.status
        )))
    }
}

/// Decodes a reply that holds no credential. The serde message is dropped all the same.
fn decode<T: for<'a> Deserialize<'a>>(what: &str, reply: &HttpReply) -> Result<T, LookupError> {
    serde_json::from_slice(&reply.body)
        .map_err(|_| LookupError::Failed(format!("cannot decode the reply to {what}")))
}

/// The token of a 201 reply for `repository`, checked before any use: it must reach that one
/// repository, with `metadata: read` and nothing else.
fn token_from_reply(body: &[u8], repository: &Repository) -> Result<Bearer, LookupError> {
    // The serde error is dropped: it can quote a value of the reply, and the reply holds the token.
    let reply: TokenReply = serde_json::from_slice(body)
        .map_err(|_| LookupError::Failed("cannot decode the reply to the token request".into()))?;
    let valid_token = !reply.token.is_empty()
        && reply
            .token
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\');
    if !valid_token {
        return Err(LookupError::Failed(
            "the token is empty or holds a character outside printable ASCII".into(),
        ));
    }
    if reply.repository_selection.as_deref() != Some("selected") {
        return Err(LookupError::Failed(format!(
            "the token reaches {:?} repositories, not the one selected",
            reply.repository_selection.as_deref().unwrap_or("unknown")
        )));
    }
    let reached: Vec<&str> = reply
        .repositories
        .iter()
        .map(|reached| reached.full_name.as_str())
        .collect();
    if reached.len() != 1 || !repository.is_named(reached[0]) {
        return Err(LookupError::Failed(format!(
            "the token reaches {reached:?}, not only {repository}"
        )));
    }
    let mut granted = reply.permissions;
    if granted.get("metadata").map(String::as_str) == Some("read") {
        granted.remove("metadata");
    }
    if !granted.is_empty() {
        return Err(LookupError::Failed(format!(
            "the token has the permissions {granted:?} besides metadata: read"
        )));
    }
    Ok(Bearer(reply.token))
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;
    use std::collections::VecDeque;

    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use krixis_core::units::Timestamp;
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;

    use super::{
        Http, HttpError, HttpReply, KeyError, Method, RoleLookupApp, SignError, Signer, pkcs8_der,
    };
    use crate::authorize::{LookupError, RoleLookup, RoleReply};
    use crate::names::Repository;

    /// A token in the stateless format that GitHub rolls out.
    const TOKEN: &str = "ghs_123456_eyJhbGciOiJSUzI1NiJ9.test-installation-token.sig";
    /// 2026-12-04T00:00:00Z, in milliseconds.
    const NOW: Timestamp = Timestamp(1_796_342_400_000);

    /// One request that the fake received: the method, the URL, the authorization and the body.
    type Sent = (Method, String, String, Option<Value>);

    /// Replies in order, and keeps every request.
    #[derive(Default)]
    struct FakeHttp {
        replies: RefCell<VecDeque<Result<HttpReply, HttpError>>>,
        sent: RefCell<Vec<Sent>>,
    }

    impl FakeHttp {
        fn replying(replies: Vec<Result<HttpReply, HttpError>>) -> Self {
            Self {
                replies: RefCell::new(replies.into()),
                sent: RefCell::new(Vec::new()),
            }
        }
    }

    impl Http for &FakeHttp {
        async fn send(
            &self,
            method: Method,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<Vec<u8>>,
        ) -> Result<HttpReply, HttpError> {
            let authorization = headers
                .iter()
                .find(|(name, _)| *name == "Authorization")
                .map(|(_, value)| (*value).to_owned())
                .unwrap_or_default();
            let body = body.map(|body| serde_json::from_slice(&body).expect("should be JSON"));
            self.sent
                .borrow_mut()
                .push((method, url.to_owned(), authorization, body));
            self.replies
                .borrow_mut()
                .pop_front()
                .expect("should have a reply for each request")
        }
    }

    struct FakeSigner;

    impl Signer for FakeSigner {
        async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignError> {
            Ok(b"fake-signature".to_vec())
        }
    }

    fn reply(status: u16, body: &Value) -> Result<HttpReply, HttpError> {
        Ok(HttpReply {
            status,
            body: serde_json::to_vec(body).expect("should serialize"),
        })
    }

    fn token_reply(full_name: &str, permissions: &Value) -> Result<HttpReply, HttpError> {
        reply(
            201,
            &json!({
                "token": TOKEN,
                "expires_at": "2026-12-04T01:00:00Z",
                "permissions": permissions,
                "repository_selection": "selected",
                "repositories": [{"id": 7, "name": "krixis", "full_name": full_name}],
            }),
        )
    }

    fn repository() -> Repository {
        Repository::parse("mechanema/krixis").expect("valid")
    }

    fn lookup(http: &FakeHttp) -> (Result<RoleReply, LookupError>, Vec<String>) {
        let app = RoleLookupApp::new(http, FakeSigner, "Iv23liROLES", NOW);
        let result = pollster::block_on(app.role(&repository(), "octocat"));
        (result, app.warnings())
    }

    #[test]
    fn a_lookup_mints_a_metadata_token_reads_role_name_and_revokes_it() {
        let http = FakeHttp::replying(vec![
            reply(200, &json!({"id": 99, "app_id": 1})),
            token_reply("Mechanema/Krixis", &json!({"metadata": "read"})),
            reply(
                200,
                &json!({"permission": "read", "role_name": "triage", "user": {"login": "octocat"}}),
            ),
            Ok(HttpReply {
                status: 204,
                body: Vec::new(),
            }),
        ]);

        let (result, warnings) = lookup(&http);

        assert_eq!(result, Ok(RoleReply::RoleName("triage".to_owned())));
        assert!(warnings.is_empty());
        let sent = http.sent.borrow();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[0].0, Method::Get);
        assert_eq!(
            sent[0].1,
            "https://api.github.com/repos/mechanema/krixis/installation"
        );
        let jwt = sent[0].2.strip_prefix("Bearer ").expect("a bearer JWT");
        let parts: Vec<&str> = jwt.split('.').collect();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).expect("base64url"))
                .expect("JSON");
        assert_eq!(claims["iss"], "Iv23liROLES");
        assert_eq!(claims["iat"], NOW.0 / 1_000 - 60);
        assert_eq!(sent[1].0, Method::Post);
        assert_eq!(
            sent[1].1,
            "https://api.github.com/app/installations/99/access_tokens"
        );
        assert_eq!(
            sent[1].3,
            Some(json!({"repositories": ["krixis"], "permissions": {"metadata": "read"}}))
        );
        assert_eq!(
            sent[2].1,
            "https://api.github.com/repos/mechanema/krixis/collaborators/octocat/permission"
        );
        assert_eq!(sent[2].2, format!("Bearer {TOKEN}"));
        assert_eq!(sent[3].0, Method::Delete);
        assert_eq!(sent[3].1, "https://api.github.com/installation/token");
    }

    #[test]
    fn the_permission_field_is_never_read() {
        let http = FakeHttp::replying(vec![
            reply(200, &json!({"id": 99})),
            token_reply("mechanema/krixis", &json!({"metadata": "read"})),
            reply(
                200,
                &json!({"permission": "admin", "role_name": "security-reviewer"}),
            ),
            reply(204, &json!(null)),
        ]);

        let (result, _) = lookup(&http);

        assert_eq!(
            result,
            Ok(RoleReply::RoleName("security-reviewer".to_owned())),
            "a custom role stays a custom role, whatever `permission` says"
        );
        let http = FakeHttp::replying(vec![
            reply(200, &json!({"id": 99})),
            token_reply("mechanema/krixis", &json!({"metadata": "read"})),
            reply(200, &json!({"permission": "admin"})),
            reply(204, &json!(null)),
        ]);
        assert!(lookup(&http).0.is_err(), "no role_name, no role");
    }

    #[test]
    fn a_404_is_not_a_collaborator_and_other_statuses_are_errors() {
        let http = FakeHttp::replying(vec![
            reply(200, &json!({"id": 99})),
            token_reply("mechanema/krixis", &json!({})),
            reply(404, &json!({"message": "Not Found"})),
            reply(204, &json!(null)),
        ]);
        assert_eq!(lookup(&http).0, Ok(RoleReply::NotCollaborator));

        let not_installed = FakeHttp::replying(vec![reply(404, &json!({}))]);
        let (result, _) = lookup(&not_installed);
        assert_eq!(
            result,
            Err(LookupError::Failed(
                "GitHub answered HTTP 404 to the installation lookup".into()
            ))
        );
        let unreachable = FakeHttp::replying(vec![Err(HttpError("connection reset".into()))]);
        assert!(lookup(&unreachable).0.is_err());
    }

    #[test]
    fn a_token_that_reaches_more_is_refused_before_any_use() {
        for token in [
            token_reply(
                "mechanema/krixis",
                &json!({"metadata": "read", "issues": "write"}),
            ),
            token_reply("mechanema/krixis", &json!({"metadata": "write"})),
            token_reply("mechanema/other", &json!({"metadata": "read"})),
            reply(
                201,
                &json!({"token": TOKEN, "expires_at": "x", "repository_selection": "all",
                        "repositories": [{"full_name": "mechanema/krixis"}]}),
            ),
            reply(
                201,
                &json!({"token": TOKEN, "repository_selection": "selected"}),
            ),
        ] {
            let http = FakeHttp::replying(vec![reply(200, &json!({"id": 99})), token]);

            let (result, _) = lookup(&http);

            let error = result.expect_err("should refuse the token");
            assert!(!error.to_string().contains(TOKEN), "{error}");
            assert_eq!(http.sent.borrow().len(), 2, "the token is never used");
        }
    }

    #[test]
    fn a_failed_revocation_keeps_the_answer_and_warns() {
        let http = FakeHttp::replying(vec![
            reply(200, &json!({"id": 99})),
            token_reply("mechanema/krixis", &json!({"metadata": "read"})),
            reply(200, &json!({"role_name": "write"})),
            reply(500, &json!({})),
        ]);

        let (result, warnings) = lookup(&http);

        assert_eq!(result, Ok(RoleReply::RoleName("write".to_owned())));
        assert_eq!(
            warnings,
            ["GitHub answered HTTP 500 to the token revocation"]
        );
    }

    /// A PEM block with `label` around `der`, built from pieces as the module does.
    fn pem(label: &str, der: &[u8]) -> String {
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            STANDARD.encode(der)
        )
    }

    #[test]
    fn a_pkcs8_block_gives_its_der_bytes_and_pkcs1_names_the_conversion() {
        let der = [0x30, 0x82, 0x01, 0x00, 0x02];
        let pkcs8 = concat!("PRIVATE", " KEY");
        let pkcs1 = concat!("RSA PRIVATE", " KEY");

        let key = pkcs8_der(&pem(pkcs8, &der)).expect("should read a PKCS#8 block");

        assert_eq!(key.as_bytes(), der);
        assert_eq!(format!("{key:?}"), "Pkcs8Der(<redacted>)");
        let error = pkcs8_der(&pem(pkcs1, &der)).expect_err("PKCS#1 is refused");
        assert_eq!(error, KeyError::Pkcs1);
        assert!(
            error.to_string().contains("openssl pkcs8 -topk8 -nocrypt"),
            "{error}"
        );
        assert!(pkcs8_der("not a key").is_err());
        assert!(pkcs8_der(&pem(pkcs8, b"\x04not a sequence")).is_err());
        let two = format!("{}{}", pem(pkcs8, &der), pem(pkcs8, &der));
        assert!(pkcs8_der(&two).is_err());
    }
}
