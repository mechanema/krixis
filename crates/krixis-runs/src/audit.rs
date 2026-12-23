// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The write audit job (issue #16): each hour, at the cron [`AUDIT_CRON`](crate::cron::AUDIT_CRON),
//! it checks that the factory's GitHub App writes only where and what the factory meant. It only
//! reads: the kill switch does not stop it, so it keeps reporting during a shut-off.
//!
//! # The installations of the App
//!
//! `GET /app/installations`, with the JWT of the App, lists every account that the App is
//! installed on. Each installation raises the alert [`INSTALLATION_ALERT`] when:
//!
//! - its account owns no managed repository and is not the fork owner;
//! - it grants every repository of its account (`repository_selection` is `all`): the App is
//!   installed on selected repositories only.
//!
//! A suspended installation (`suspended_at` set) is listed in the log line of the job and raises
//! no alert: suspending the App is a step of the shut-off (`docs/how-to/shut-off-the-factory.md`).
//!
//! # The comments of the App
//!
//! [`check_comments`] holds the rule: a comment that the App wrote (`performed_via_github_app`)
//! must hold the marker of a command, and the key of that command, `<run_id>/<command id>`, must
//! be in the ledger of the daily write cap of its repository. Any other comment of the App raises
//! the alert [`COMMENT_ALERT`]. Listing the comments of each managed repository (`GET
//! /repos/{owner}/{repo}/issues/comments`, with `since`) and reading the ledger are open
//! (docs/specification.md, "Audit Job, Stuck-Run Detector and Kill Switch").
//!
//! A job that cannot run, for want of a credential or a reply, logs the alert
//! [`UNREADABLE_ALERT`].

use std::collections::BTreeSet;

use krixis_core::units::Timestamp;
use krixis_orchestrator::Settings;
use krixis_orchestrator::github::jwt::{Signer, app_jwt};
use krixis_orchestrator::github::{
    API_URL, API_VERSION, GitHubHttp, MEDIA_TYPE, Method, Repository, USER_AGENT,
};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use worker::{Env, console_error, console_log};

use crate::github::app;
use crate::ports::FetchHttp;
use crate::run::SETTINGS_VAR;

/// The alert of an installation of the App that the factory does not expect.
pub const INSTALLATION_ALERT: &str = "krixis.audit.installation";
/// The alert of a comment of the App that no command of the factory wrote.
pub const COMMENT_ALERT: &str = "krixis.audit.comment";
/// The alert of an audit that could not run.
pub const UNREADABLE_ALERT: &str = "krixis.audit.unreadable";
/// The installations of one page: the largest page that the API serves.
const PER_PAGE: usize = 100;
/// The most pages of installations that one audit reads.
const MAX_PAGES: u32 = 10;

/// One installation of `GET /app/installations` (REST API of GitHub, version 2026-03-10).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Installation {
    /// The installation id.
    pub id: u64,
    /// The account that the App is installed on.
    #[serde(default)]
    pub account: Option<Account>,
    /// `all` or `selected`.
    pub repository_selection: String,
    /// When the installation was suspended, if it is.
    #[serde(default)]
    pub suspended_at: Option<String>,
}

/// The account of an installation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Account {
    /// Its login.
    pub login: String,
}

/// A comment of `GET /repos/{owner}/{repo}/issues/comments`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Comment {
    /// The comment id.
    pub id: u64,
    /// Its body.
    #[serde(default)]
    pub body: Option<String>,
    /// The App that wrote it, if an App did. GitHub sets it; a user cannot.
    #[serde(default)]
    pub performed_via_github_app: Option<CommentApp>,
}

/// The App of a comment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommentApp {
    /// The client ID of the App.
    #[serde(default)]
    pub client_id: Option<String>,
}

/// What the audit found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The App is installed on an account that owns no managed repository and is not the fork
    /// owner.
    UnknownAccount {
        /// The installation.
        installation: u64,
        /// Its account.
        account: String,
    },
    /// The App is installed on every repository of an account.
    AllRepositories {
        /// The installation.
        installation: u64,
        /// Its account.
        account: String,
    },
    /// A comment of the App holds no marker of a command.
    UnmarkedComment {
        /// The comment.
        comment: u64,
    },
    /// A comment of the App names a command that the ledger does not hold.
    UnledgeredComment {
        /// The comment.
        comment: u64,
        /// The key that its marker names.
        key: String,
    },
}

impl Finding {
    /// The alert of the finding.
    #[must_use]
    pub const fn alert(&self) -> &'static str {
        match self {
            Self::UnknownAccount { .. } | Self::AllRepositories { .. } => INSTALLATION_ALERT,
            Self::UnmarkedComment { .. } | Self::UnledgeredComment { .. } => COMMENT_ALERT,
        }
    }

    /// The log line of the finding: one JSON line with its alert.
    #[must_use]
    pub fn line(&self) -> serde_json::Value {
        match self {
            Self::UnknownAccount {
                installation,
                account,
            } => json!({
                "alert": self.alert(),
                "message": "the App is installed on an account that owns no managed repository",
                "installation": installation,
                "account": account,
            }),
            Self::AllRepositories {
                installation,
                account,
            } => json!({
                "alert": self.alert(),
                "message": "the App is installed on every repository of the account",
                "installation": installation,
                "account": account,
            }),
            Self::UnmarkedComment { comment } => json!({
                "alert": self.alert(),
                "message": "a comment of the App holds no marker of a command",
                "comment": comment,
            }),
            Self::UnledgeredComment { comment, key } => json!({
                "alert": self.alert(),
                "message": "a comment of the App names a command that the ledger does not hold",
                "comment": comment,
                "key": key,
            }),
        }
    }
}

/// What the check of the installations found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallationAudit {
    /// The installations that the factory does not expect.
    pub findings: Vec<Finding>,
    /// The suspended installations, which the check skips.
    pub suspended: Vec<u64>,
}

/// Checks `installations` against the owners of `managed` and `fork_owner`, ignoring case.
#[must_use]
pub fn check_installations(
    installations: &[Installation],
    managed: &[Repository],
    fork_owner: &str,
) -> InstallationAudit {
    let mut audit = InstallationAudit::default();
    for installation in installations {
        if installation.suspended_at.is_some() {
            audit.suspended.push(installation.id);
            continue;
        }
        let account = installation
            .account
            .as_ref()
            .map_or("", |account| account.login.as_str());
        let expected = account.eq_ignore_ascii_case(fork_owner)
            || managed
                .iter()
                .any(|repository| repository.owner().eq_ignore_ascii_case(account));
        if !expected {
            audit.findings.push(Finding::UnknownAccount {
                installation: installation.id,
                account: account.to_owned(),
            });
        }
        if installation.repository_selection != "selected" {
            audit.findings.push(Finding::AllRepositories {
                installation: installation.id,
                account: account.to_owned(),
            });
        }
    }
    audit
}

/// Checks the comments of the App whose client ID is `app_client_id` against `ledger`, the keys of
/// the ledger of their repository. The comments of anyone else are not the audit's business.
#[must_use]
pub fn check_comments(
    comments: &[Comment],
    app_client_id: &str,
    ledger: &BTreeSet<String>,
) -> Vec<Finding> {
    comments
        .iter()
        .filter(|comment| {
            comment
                .performed_via_github_app
                .as_ref()
                .and_then(|app| app.client_id.as_deref())
                == Some(app_client_id)
        })
        .filter_map(
            |comment| match comment.body.as_deref().and_then(marker_key) {
                None => Some(Finding::UnmarkedComment {
                    comment: comment.id,
                }),
                Some(key) if !ledger.contains(&key) => Some(Finding::UnledgeredComment {
                    comment: comment.id,
                    key,
                }),
                Some(_) => None,
            },
        )
        .collect()
}

/// The ledger key `<run_id>/<command id>` of the marker in `body`, as
/// [`marker`](krixis_orchestrator::github::marker) writes it.
#[must_use]
pub fn marker_key(body: &str) -> Option<String> {
    let rest = body.split("<!-- krixis-write run=").nth(1)?;
    let (run_id, rest) = rest.split_once(" command=")?;
    let (command, _) = rest.split_once(" -->")?;
    let valid = !run_id.is_empty()
        && !run_id.contains(char::is_whitespace)
        && !command.is_empty()
        && command.bytes().all(|byte| byte.is_ascii_digit());
    valid.then(|| format!("{run_id}/{command}"))
}

/// An audit that could not run.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuditError {
    /// A setting or a credential is missing.
    #[error("the audit is not configured: {0}")]
    NotConfigured(String),
    /// GitHub did not answer, or answered an error.
    #[error("the installations of the App cannot be read: {0}")]
    GitHub(String),
}

/// Lists every installation of the App, with its JWT, a page at a time.
///
/// # Errors
///
/// Returns an [`AuditError`] when the JWT cannot be signed, when a page fails, or when the App has
/// more installations than 10 pages of 100 hold.
pub async fn installations<H: GitHubHttp, K: Signer>(
    http: &H,
    signer: &K,
    client_id: &str,
    now: Timestamp,
) -> Result<Vec<Installation>, AuditError> {
    let jwt = app_jwt(signer, client_id, now)
        .await
        .map_err(|error| AuditError::NotConfigured(error.to_string()))?;
    let authorization = jwt.authorization();
    let headers = [
        ("Accept", MEDIA_TYPE),
        ("Authorization", authorization.as_str()),
        ("User-Agent", USER_AGENT),
        ("X-GitHub-Api-Version", API_VERSION),
    ];
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let url = format!("{API_URL}/app/installations?per_page={PER_PAGE}&page={page}");
        let reply = http
            .send(Method::Get, &url, &headers, None)
            .await
            .map_err(|error| AuditError::GitHub(error.to_string()))?;
        if reply.status != 200 {
            return Err(AuditError::GitHub(format!(
                "GET /app/installations answered {}",
                reply.status
            )));
        }
        let installations: Vec<Installation> = serde_json::from_slice(&reply.body)
            .map_err(|error| AuditError::GitHub(format!("not a list of installations: {error}")))?;
        let last = installations.len() < PER_PAGE;
        all.extend(installations);
        if last {
            return Ok(all);
        }
    }
    Err(AuditError::GitHub(format!(
        "the App has more installations than {MAX_PAGES} pages of {PER_PAGE}"
    )))
}

/// Runs the audit at `now`, and logs one line per finding, then one line for the job.
pub async fn run(now: Timestamp, env: &Env) {
    match audit(now, env).await {
        Ok(audit) => {
            for finding in &audit.findings {
                console_error!("{}", finding.line());
            }
            console_log!(
                "{}",
                json!({
                    "krixis": "cron",
                    "job": "audit",
                    "findings": audit.findings.len(),
                    "suspended": audit.suspended,
                    "comments": "the comment check is not wired yet (issue #16)",
                })
            );
        }
        Err(error) => console_error!(
            "{}",
            json!({"alert": UNREADABLE_ALERT, "message": error.to_string()})
        ),
    }
}

/// The check of the installations of the App that `env` configures.
async fn audit(now: Timestamp, env: &Env) -> Result<InstallationAudit, AuditError> {
    let text = env
        .var(SETTINGS_VAR)
        .map_err(|_| AuditError::NotConfigured(format!("the variable {SETTINGS_VAR} is not set")))?
        .to_string();
    let settings: Settings = serde_json::from_str(&text).map_err(|error| {
        AuditError::NotConfigured(format!("{SETTINGS_VAR} is invalid: {error}"))
    })?;
    let (github, signer) = app(env).map_err(AuditError::NotConfigured)?;
    let installations = installations(&FetchHttp, &signer, github.app_client_id(), now).await?;
    Ok(check_installations(
        &installations,
        &settings.github.managed_repositories,
        github.fork_owner(),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use krixis_core::id::{CommandId, RunId};
    use krixis_orchestrator::github::{Repository, marker};
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{Comment, Finding, Installation, check_comments, check_installations, marker_key};

    const APP: &str = "Iv23liFactory";

    fn installations(value: &serde_json::Value) -> Vec<Installation> {
        serde_json::from_value(value.clone()).expect("a list of installations")
    }

    fn comments(value: &serde_json::Value) -> Vec<Comment> {
        serde_json::from_value(value.clone()).expect("a list of comments")
    }

    #[test]
    fn an_installation_outside_the_managed_owners_or_on_every_repository_raises_an_alert() {
        let managed = [Repository::parse("Mechanema/krixis").expect("valid")];
        let listed = installations(&json!([
            {"id": 1, "account": {"login": "mechanema"}, "repository_selection": "selected"},
            {"id": 2, "account": {"login": "krixis-forks"}, "repository_selection": "selected"},
            {"id": 3, "account": {"login": "stranger"}, "repository_selection": "selected"},
            {"id": 4, "account": {"login": "mechanema"}, "repository_selection": "all"},
            {"id": 5, "account": {"login": "stranger"}, "repository_selection": "all",
             "suspended_at": "2026-12-08T10:00:00Z"},
        ]));

        let audit = check_installations(&listed, &managed, "Krixis-Forks");

        assert_eq!(
            audit.findings,
            Vec::from([
                Finding::UnknownAccount {
                    installation: 3,
                    account: "stranger".to_owned(),
                },
                Finding::AllRepositories {
                    installation: 4,
                    account: "mechanema".to_owned(),
                },
            ])
        );
        assert_eq!(audit.suspended, Vec::from([5]), "suspended: no alert");
        assert_eq!(audit.findings[0].alert(), "krixis.audit.installation");
    }

    #[test]
    fn the_marker_of_the_client_gives_back_the_key_of_the_ledger() {
        let run_id = RunId::new("krixis-0123abcd").expect("valid");

        let key = marker_key(&format!("A question.\n\n{}", marker(&run_id, CommandId(7))));

        assert_eq!(key.as_deref(), Some("krixis-0123abcd/7"));
        assert_eq!(marker_key("no marker here"), None);
        assert_eq!(marker_key("<!-- krixis-write run=a command=x -->"), None);
    }

    #[test]
    fn a_comment_of_the_app_needs_a_marker_whose_key_the_ledger_holds() {
        let run_id = RunId::new("krixis-0123abcd").expect("valid");
        let ledger = BTreeSet::from(["krixis-0123abcd/1".to_owned()]);
        let listed = comments(&json!([
            {"id": 10, "body": marker(&run_id, CommandId(1)),
             "performed_via_github_app": {"client_id": APP}},
            {"id": 11, "body": marker(&run_id, CommandId(2)),
             "performed_via_github_app": {"client_id": APP}},
            {"id": 12, "body": "no marker", "performed_via_github_app": {"client_id": APP}},
            {"id": 13, "body": "a human, with no marker", "performed_via_github_app": null},
            {"id": 14, "body": "another App", "performed_via_github_app": {"client_id": "Iv23other"}},
        ]));

        let findings = check_comments(&listed, APP, &ledger);

        assert_eq!(
            findings,
            Vec::from([
                Finding::UnledgeredComment {
                    comment: 11,
                    key: "krixis-0123abcd/2".to_owned(),
                },
                Finding::UnmarkedComment { comment: 12 },
            ])
        );
        assert!(
            findings
                .iter()
                .all(|finding| finding.alert() == "krixis.audit.comment")
        );
    }
}
