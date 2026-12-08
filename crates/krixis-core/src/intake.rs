// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The message of the intake queue: what `krixis-ingress` enqueues and the queue consumer of
//! `krixis-worker` reads (issue #20).
//!
//! It holds the fields of `intent.json` that the ingress knows when it accepts a trigger (section 8
//! of the specification, "`intent.json`"): the run id, the source, the delivery id, the repository,
//! the issue, the requester, the rule that allowed the requester, the default branch and the time
//! of the trigger. The scope of the change and the limits of the run are not here: the consumer
//! adds them from its own settings.
//!
//! Both Workers read and write it, so it lives here, with the other contracts. It is JSON: the
//! ingress sends it as the text of one queue message.

use serde::{Deserialize, Serialize};

use crate::id::{EventId, Login, RunId};
use crate::units::Timestamp;

/// One message of the intake queue. The `kind` field names the variant, so that a new kind of
/// message, such as the answer to a run that waits, adds a variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntakeMessage {
    /// A trigger that the ingress accepted: it starts a run.
    Start(Intake),
}

/// A trigger that the ingress accepted, normalized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intake {
    /// The run identifier, derived from the trigger: it names the run's Durable Object.
    pub run_id: RunId,
    /// What started the run.
    pub source: Source,
    /// The `X-GitHub-Delivery` header of the triggering delivery, in lowercase: the event id of the
    /// start of the run, so that a redelivery is dropped.
    pub delivery_id: EventId,
    /// The repository of the issue: a managed repository.
    pub repository: IntakeRepository,
    /// The issue. Its title and body are untrusted.
    pub issue: IntakeIssue,
    /// The login of the sender of the label event. It is not the issue author.
    pub requester: Login,
    /// The rule that allowed the requester.
    pub authorized_by: AuthorizedBy,
    /// The base of the change, as the payload names it.
    pub base: IntakeBase,
    /// When the ingress accepted the trigger.
    pub received_at: Timestamp,
}

/// What started a run: `source` in `intent.json`. Schedules and commands are not built yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The label `krixis/run`, applied to an issue.
    Label,
}

/// The repository of a trigger, as the payload names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRepository {
    /// The owner: a user or an organization.
    pub owner: String,
    /// The name of the repository, without its owner.
    pub name: String,
}

/// The issue of a trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeIssue {
    /// The number of the issue in its repository.
    pub number: u64,
    /// The title. Untrusted.
    pub title: String,
    /// The body, empty when the issue has none. Untrusted.
    pub body: String,
}

/// The base of a change, as far as the ingress knows it: the target commit is resolved later
/// (issue #7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeBase {
    /// The default branch of the repository, from the payload.
    pub default_branch: String,
}

/// The rule that allowed the requester: `authorized_by` in `intent.json` (ADR-0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum AuthorizedBy {
    /// The static allow-list of the ingress.
    AllowList,
    /// The role of the requester on the repository.
    RepositoryRole {
        /// The role, read from `role_name`.
        role: Role,
    },
}

/// A base role on a repository that may start a run (ADR-0003). The Read role, the Moderate role
/// and custom roles may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Triage.
    Triage,
    /// Write.
    Write,
    /// Maintain.
    Maintain,
    /// Admin.
    Admin,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{
        AuthorizedBy, Intake, IntakeBase, IntakeIssue, IntakeMessage, IntakeRepository, Role,
        Source,
    };
    use crate::id::{EventId, Login, RunId};
    use crate::units::Timestamp;

    fn intake() -> Intake {
        Intake {
            run_id: RunId::new("krixis-0123").expect("should be a valid run id"),
            source: Source::Label,
            delivery_id: EventId::new("72d3162e-cc78-11e3-81ab-4c9367dc0958"),
            repository: IntakeRepository {
                owner: "mechanema".to_owned(),
                name: "krixis".to_owned(),
            },
            issue: IntakeIssue {
                number: 42,
                title: "Fix".to_owned(),
                body: "the parser".to_owned(),
            },
            requester: Login::new("octocat"),
            authorized_by: AuthorizedBy::RepositoryRole { role: Role::Write },
            base: IntakeBase {
                default_branch: "main".to_owned(),
            },
            received_at: Timestamp(1_796_342_400_000),
        }
    }

    #[test]
    fn the_message_is_tagged_json() {
        let message = IntakeMessage::Start(intake());

        let value = serde_json::to_value(&message).expect("should serialize");

        assert_eq!(
            value,
            json!({
                "kind": "start",
                "run_id": "krixis-0123",
                "source": "label",
                "delivery_id": "72d3162e-cc78-11e3-81ab-4c9367dc0958",
                "repository": {"owner": "mechanema", "name": "krixis"},
                "issue": {"number": 42, "title": "Fix", "body": "the parser"},
                "requester": "octocat",
                "authorized_by": {"rule": "repository_role", "role": "write"},
                "base": {"default_branch": "main"},
                "received_at": 1_796_342_400_000_u64,
            })
        );
        let back: IntakeMessage = serde_json::from_value(value).expect("should deserialize");
        assert_eq!(back, message);
        assert_eq!(
            serde_json::to_value(AuthorizedBy::AllowList).expect("should serialize"),
            json!({"rule": "allow_list"})
        );
    }

    #[test]
    fn an_invalid_run_id_or_kind_does_not_deserialize() {
        let mut value = serde_json::to_value(IntakeMessage::Start(intake())).expect("serializes");
        value["run_id"] = json!("krixis-../escape");
        assert!(serde_json::from_value::<IntakeMessage>(value.clone()).is_err());
        value["run_id"] = json!("krixis-0123");
        value["kind"] = json!("resume");
        assert!(serde_json::from_value::<IntakeMessage>(value).is_err());
    }
}
