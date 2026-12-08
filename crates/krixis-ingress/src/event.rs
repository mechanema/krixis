// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The events that the ingress keeps: step 3 of "Triggers and Authorization".
//!
//! Only two events pass: `issues` with the `labeled` action and the label `krixis/run`, and
//! `issue_comment` with the `created` action. Every other event, action or label is dropped. This
//! module runs after the signature check, so it is the first code to parse the body.
//!
//! The fields come from the payload schemas of `octokit/webhooks` v7.6.1, checked on 2026-12-04:
//! `issues.labeled` requires `action`, `issue`, `repository` and `sender`, and makes `label`
//! optional; `issue_comment.created` requires `issue` (with its `labels`) and `comment` too; an
//! issue requires `number`, `title` and `body`, which may be `null`; a repository requires `name`,
//! `owner` and `default_branch`; an account requires `login` and `type`, one of `Bot`, `User` and
//! `Organization`.

use serde::Deserialize;
use thiserror::Error;

use crate::names::{NameError, Repository};

/// The label that starts a run. Every label of the factory follows `krixis/<name>`.
pub const TRIGGER_LABEL: &str = "krixis/run";

/// The event of an issue, and of its labels.
const ISSUES: &str = "issues";
/// The event of an issue comment.
const ISSUE_COMMENT: &str = "issue_comment";

/// The type of a GitHub account, from `type` in the payload. Any other value is [`Other`].
///
/// [`Other`]: AccountKind::Other
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum AccountKind {
    /// A person.
    User,
    /// The bot account of a GitHub App.
    Bot,
    /// An organization.
    Organization,
    /// A type that the schema does not list: treated as neither a person nor an organization.
    #[serde(other)]
    Other,
}

/// The account that sent an event, or that owns a repository.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Account {
    /// The login.
    pub login: String,
    /// The type of the account.
    #[serde(rename = "type")]
    pub kind: AccountKind,
}

/// What every kept event carries: its repository, the type of its owner, and its sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The repository, checked as GitHub names a repository.
    pub repository: Repository,
    /// The type of the owner of the repository: only an organization has repository roles that
    /// the ingress reads.
    pub owner_kind: AccountKind,
    /// The account that triggered the event.
    pub sender: Account,
}

/// The issue of a label event. Its title and body are untrusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The number of the issue in its repository.
    pub number: u64,
    /// The title.
    pub title: String,
    /// The body: empty when the payload holds `null`.
    pub body: String,
}

/// `issues` with `labeled` and the label `krixis/run`: a request to start a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelEvent {
    /// The repository and the sender.
    pub origin: Origin,
    /// The issue.
    pub issue: Issue,
    /// The default branch of the repository, the base of the run.
    pub default_branch: String,
}

/// `issue_comment` with `created`: a comment that could answer a run that waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentEvent {
    /// The repository and the sender, the author of the comment.
    pub origin: Origin,
    /// The number of the issue of the comment.
    pub issue: u64,
    /// Whether the issue carries the label `krixis/run`: a run waits only on such an issue.
    pub trigger_label: bool,
    /// The id of the comment.
    pub comment: u64,
}

/// An event that the ingress keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// A label event.
    Label(LabelEvent),
    /// A comment event.
    Comment(CommentEvent),
}

/// What a signed delivery is to the ingress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filtered {
    /// An event that the ingress keeps.
    Kept(Box<Trigger>),
    /// Another event, action or label: answered `2XX` and dropped.
    Ignored(Ignored),
}

/// Why an event is dropped at step 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ignored {
    /// Another event.
    Event(String),
    /// Another action of a kept event.
    Action {
        /// The event.
        event: &'static str,
        /// The action, if the payload names one.
        action: Option<String>,
    },
    /// A label event without a label, or with another label.
    Label(Option<String>),
}

impl core::fmt::Display for Ignored {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Event(event) => write!(formatter, "the {event:?} event is not used"),
            Self::Action { event, action } => {
                write!(formatter, "the {action:?} action of {event} is not used")
            }
            Self::Label(None) => formatter.write_str("the labeled event names no label"),
            Self::Label(Some(_)) => {
                write!(formatter, "the label is not {TRIGGER_LABEL}")
            }
        }
    }
}

/// A signed delivery that the ingress cannot read. Nothing is enqueued.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EventError {
    /// The delivery has no `X-GitHub-Event` header.
    #[error("the delivery has no X-GitHub-Event header")]
    NoEvent,
    /// The body of a kept event is not the payload that GitHub documents. The position, never the
    /// text: the payload holds untrusted text.
    #[error(
        "the payload of the {event} event is not the one GitHub documents (line {line}, column {column})"
    )]
    Payload {
        /// The event.
        event: &'static str,
        /// The line of the error.
        line: usize,
        /// The column of the error.
        column: usize,
    },
    /// The repository of the payload is not a GitHub repository name.
    #[error("the repository of the payload is invalid: {0}")]
    Repository(#[from] NameError),
}

/// The fields that decide whether an event is kept.
#[derive(Deserialize)]
struct Head {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    label: Option<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct RepositoryPayload {
    name: String,
    owner: Account,
    default_branch: String,
}

#[derive(Deserialize)]
struct IssuePayload {
    number: u64,
    title: String,
    body: Option<String>,
}

#[derive(Deserialize)]
struct LabeledPayload {
    issue: IssuePayload,
    repository: RepositoryPayload,
    sender: Account,
}

#[derive(Deserialize)]
struct CommentIssuePayload {
    number: u64,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct CommentPayload {
    id: u64,
}

#[derive(Deserialize)]
struct CreatedPayload {
    issue: CommentIssuePayload,
    comment: CommentPayload,
    repository: RepositoryPayload,
    sender: Account,
}

/// Keeps or drops a signed delivery, from its `X-GitHub-Event` header and its body.
///
/// # Errors
///
/// Returns an [`EventError`] when the delivery names no event, or when the payload of a kept
/// event is not the one GitHub documents.
pub fn classify(event: Option<&str>, body: &[u8]) -> Result<Filtered, EventError> {
    let event = event.ok_or(EventError::NoEvent)?;
    let event = match event {
        ISSUES => ISSUES,
        ISSUE_COMMENT => ISSUE_COMMENT,
        other => return Ok(Filtered::Ignored(Ignored::Event(other.to_owned()))),
    };
    let head: Head = parse(event, body)?;
    if event == ISSUES {
        if head.action.as_deref() != Some("labeled") {
            return Ok(Filtered::Ignored(Ignored::Action {
                event,
                action: head.action,
            }));
        }
        match head.label {
            Some(label) if label.name == TRIGGER_LABEL => {}
            other => return Ok(Filtered::Ignored(Ignored::Label(other.map(|l| l.name)))),
        }
        let payload: LabeledPayload = parse(event, body)?;
        let origin = origin(
            payload.repository.name,
            payload.repository.owner,
            payload.sender,
        )?;
        return Ok(Filtered::Kept(Box::new(Trigger::Label(LabelEvent {
            origin,
            issue: Issue {
                number: payload.issue.number,
                title: payload.issue.title,
                body: payload.issue.body.unwrap_or_default(),
            },
            default_branch: payload.repository.default_branch,
        }))));
    }
    if head.action.as_deref() != Some("created") {
        return Ok(Filtered::Ignored(Ignored::Action {
            event,
            action: head.action,
        }));
    }
    let payload: CreatedPayload = parse(event, body)?;
    let trigger_label = payload
        .issue
        .labels
        .iter()
        .any(|label| label.name == TRIGGER_LABEL);
    let origin = origin(
        payload.repository.name,
        payload.repository.owner,
        payload.sender,
    )?;
    Ok(Filtered::Kept(Box::new(Trigger::Comment(CommentEvent {
        origin,
        issue: payload.issue.number,
        trigger_label,
        comment: payload.comment.id,
    }))))
}

fn origin(name: String, owner: Account, sender: Account) -> Result<Origin, EventError> {
    Ok(Origin {
        repository: Repository::new(&owner.login, &name)?,
        owner_kind: owner.kind,
        sender,
    })
}

/// Parses `body` as `T`. The serde message is dropped: it can quote the untrusted text.
fn parse<'a, T: Deserialize<'a>>(event: &'static str, body: &'a [u8]) -> Result<T, EventError> {
    serde_json::from_slice(body).map_err(|error| EventError::Payload {
        event,
        line: error.line(),
        column: error.column(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;

    use super::{AccountKind, EventError, Filtered, Ignored, Issue, LabelEvent, Trigger, classify};

    /// An account of a payload.
    pub(crate) fn account(login: &str, kind: &str) -> Value {
        json!({"login": login, "id": 1, "type": kind, "site_admin": false})
    }

    /// The payload of `issues` `labeled` with `label`, sent by `sender` on `owner/name`.
    pub(crate) fn labeled(owner: &str, owner_kind: &str, sender: Value, label: &str) -> Value {
        json!({
            "action": "labeled",
            "label": {"id": 1, "name": label, "color": "ededed", "default": false},
            "issue": {"number": 42, "title": "Fix the parser", "body": "It fails on `\"`.",
                      "user": account("stranger", "User"), "labels": []},
            "repository": {"id": 7, "name": "krixis", "full_name": format!("{owner}/krixis"),
                           "owner": account(owner, owner_kind), "default_branch": "main"},
            "sender": sender,
        })
    }

    /// The payload of `issue_comment` `created` on an issue with `labels`.
    pub(crate) fn commented(sender: Value, labels: &[&str]) -> Value {
        let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
        json!({
            "action": "created",
            "issue": {"number": 42, "title": "Fix", "body": null, "labels": labels,
                      "state": "open", "locked": false, "assignee": null},
            "comment": {"id": 9, "body": "the answer", "user": sender.clone(),
                        "performed_via_github_app": null},
            "repository": {"id": 7, "name": "krixis", "full_name": "mechanema/krixis",
                           "owner": account("mechanema", "Organization"), "default_branch": "main"},
            "sender": sender,
        })
    }

    fn bytes(value: &Value) -> Vec<u8> {
        serde_json::to_vec(value).expect("should serialize")
    }

    #[test]
    fn the_trigger_label_is_kept_with_its_issue_and_base() {
        let body = bytes(&labeled(
            "mechanema",
            "Organization",
            account("octocat", "User"),
            "krixis/run",
        ));

        let Ok(Filtered::Kept(trigger)) = classify(Some("issues"), &body) else {
            panic!("the trigger label should be kept");
        };
        let Trigger::Label(LabelEvent {
            origin,
            issue,
            default_branch,
        }) = *trigger
        else {
            panic!("should be a label event");
        };
        assert_eq!(origin.repository.to_string(), "mechanema/krixis");
        assert_eq!(origin.owner_kind, AccountKind::Organization);
        assert_eq!(origin.sender.login, "octocat");
        assert_eq!(origin.sender.kind, AccountKind::User);
        assert_eq!(
            issue,
            Issue {
                number: 42,
                title: "Fix the parser".to_owned(),
                body: "It fails on `\"`.".to_owned(),
            }
        );
        assert_eq!(default_branch, "main");
    }

    #[test]
    fn a_null_body_is_an_empty_body() {
        let mut payload = labeled("me", "User", account("me", "User"), "krixis/run");
        payload["issue"]["body"] = Value::Null;

        let Ok(Filtered::Kept(trigger)) = classify(Some("issues"), &bytes(&payload)) else {
            panic!("should be kept");
        };
        let Trigger::Label(event) = *trigger else {
            panic!("should be a label event");
        };
        assert_eq!(event.issue.body, "");
    }

    #[test]
    fn other_events_actions_and_labels_are_ignored() {
        let sender = account("octocat", "User");
        let other_label = bytes(&labeled("mechanema", "Organization", sender.clone(), "bug"));
        let case = bytes(&labeled(
            "mechanema",
            "Organization",
            sender.clone(),
            "Krixis/Run",
        ));
        let mut unlabeled = labeled("mechanema", "Organization", sender.clone(), "krixis/run");
        unlabeled["action"] = json!("unlabeled");
        let mut no_label = labeled("mechanema", "Organization", sender.clone(), "krixis/run");
        no_label.as_object_mut().expect("an object").remove("label");
        let mut edited = commented(sender, &["krixis/run"]);
        edited["action"] = json!("edited");

        assert_eq!(
            classify(Some("push"), b"{not even json"),
            Ok(Filtered::Ignored(Ignored::Event("push".to_owned()))),
            "another event is dropped before any parse"
        );
        assert_eq!(
            classify(Some("issues"), &other_label),
            Ok(Filtered::Ignored(Ignored::Label(Some("bug".to_owned()))))
        );
        assert_eq!(
            classify(Some("issues"), &case),
            Ok(Filtered::Ignored(Ignored::Label(Some(
                "Krixis/Run".to_owned()
            ))))
        );
        assert_eq!(
            classify(Some("issues"), &bytes(&no_label)),
            Ok(Filtered::Ignored(Ignored::Label(None)))
        );
        assert_eq!(
            classify(Some("issues"), &bytes(&unlabeled)),
            Ok(Filtered::Ignored(Ignored::Action {
                event: "issues",
                action: Some("unlabeled".to_owned()),
            }))
        );
        assert_eq!(
            classify(Some("issue_comment"), &bytes(&edited)),
            Ok(Filtered::Ignored(Ignored::Action {
                event: "issue_comment",
                action: Some("edited".to_owned()),
            })),
            "an edited comment is ignored"
        );
    }

    #[test]
    fn a_created_comment_is_kept_with_the_label_of_its_issue() {
        let labeled = bytes(&commented(
            account("octocat", "User"),
            &["bug", "krixis/run"],
        ));
        let unlabeled = bytes(&commented(account("octocat", "User"), &["bug"]));

        let Ok(Filtered::Kept(trigger)) = classify(Some("issue_comment"), &labeled) else {
            panic!("should be kept");
        };
        let Trigger::Comment(comment) = *trigger else {
            panic!("should be a comment");
        };
        assert!(comment.trigger_label);
        assert_eq!(comment.issue, 42);
        assert_eq!(comment.comment, 9);
        let Ok(Filtered::Kept(trigger)) = classify(Some("issue_comment"), &unlabeled) else {
            panic!("should be kept");
        };
        assert!(matches!(*trigger, Trigger::Comment(comment) if !comment.trigger_label));
    }

    #[test]
    fn an_unknown_account_type_is_other() {
        let body = bytes(&labeled(
            "mechanema",
            "Enterprise",
            account("octocat", "Mannequin"),
            "krixis/run",
        ));

        let Ok(Filtered::Kept(trigger)) = classify(Some("issues"), &body) else {
            panic!("should be kept");
        };
        let Trigger::Label(event) = *trigger else {
            panic!("should be a label event");
        };
        assert_eq!(event.origin.owner_kind, AccountKind::Other);
        assert_eq!(event.origin.sender.kind, AccountKind::Other);
    }

    #[test]
    fn a_kept_event_with_a_broken_payload_is_an_error_that_quotes_nothing() {
        let mut payload = labeled(
            "mechanema",
            "Organization",
            account("o", "User"),
            "krixis/run",
        );
        payload["issue"]["number"] = json!("secret text of the issue");

        let error = classify(Some("issues"), &bytes(&payload)).expect_err("should fail");

        assert!(matches!(
            error,
            EventError::Payload {
                event: "issues",
                ..
            }
        ));
        assert!(!error.to_string().contains("secret text"));
        assert_eq!(classify(None, b"{}"), Err(EventError::NoEvent));
        assert!(matches!(
            classify(Some("issues"), b"not json"),
            Err(EventError::Payload { .. })
        ));
    }

    #[test]
    fn an_invalid_repository_is_an_error() {
        let mut payload = labeled(
            "mechanema",
            "Organization",
            account("o", "User"),
            "krixis/run",
        );
        payload["repository"]["name"] = json!("../escape");

        assert!(matches!(
            classify(Some("issues"), &bytes(&payload)),
            Err(EventError::Repository(_))
        ));
    }
}
