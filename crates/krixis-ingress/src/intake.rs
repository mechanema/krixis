// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The normalized intent of a label trigger, and the text of its queue message (step 7).
//!
//! The intent holds the fields of `intent.json` that the ingress knows: the run id, the source,
//! the delivery id, the repository, the issue, the requester, the rule that allowed the requester,
//! the default branch and the time of the trigger ([`krixis_core::intake`]). The queue consumer
//! adds the scope and the limits of the run from its own settings.
//!
//! The message is JSON text, sent with the `text` content type, so that its size is known here and
//! the consumer reads it with the same JSON code as the tests. A Cloudflare Queues message holds
//! 128 KB at most, where 1 KB is 1,000 bytes, and about 100 bytes of metadata count toward it
//! ("Queues limits", checked on 2026-12-04). The ingress refuses a message above half of that,
//! [`MAX_MESSAGE_BYTES`]: the documentation does not say how the runtime counts a string, which a
//! JavaScript engine may hold as UTF-16, two bytes for each ASCII character.

use krixis_core::id::{IdError, Login};
use krixis_core::intake::{
    AuthorizedBy, Intake, IntakeBase, IntakeIssue, IntakeMessage, IntakeRepository, Source,
};
use krixis_core::units::Timestamp;
use thiserror::Error;

use crate::event::LabelEvent;
use crate::run_id::{DeliveryId, label_run_id};

/// The largest queue message that the ingress sends, in bytes of UTF-8 JSON.
pub const MAX_MESSAGE_BYTES: usize = 63_000;

/// A message that the ingress does not send.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EncodeError {
    /// The message is larger than a queue message may be, mostly from the body of the issue.
    #[error("the queue message takes {bytes} bytes, more than {MAX_MESSAGE_BYTES}")]
    TooLarge {
        /// The size of the message.
        bytes: usize,
    },
    /// The message cannot be encoded.
    #[error("cannot encode the queue message: {0}")]
    Json(String),
}

/// The intent of `event`, delivered as `delivery`, allowed by `authorized_by` and accepted at
/// `received_at`.
///
/// # Errors
///
/// Returns an [`IdError`] when the run id is invalid, which a digest never is.
pub fn normalize(
    event: &LabelEvent,
    delivery: &DeliveryId,
    authorized_by: AuthorizedBy,
    received_at: Timestamp,
) -> Result<IntakeMessage, IdError> {
    let repository = &event.origin.repository;
    Ok(IntakeMessage::Start(Intake {
        run_id: label_run_id(repository, event.issue.number, delivery)?,
        source: Source::Label,
        delivery_id: delivery.event_id(),
        repository: IntakeRepository {
            owner: repository.owner().to_owned(),
            name: repository.name().to_owned(),
        },
        issue: IntakeIssue {
            number: event.issue.number,
            title: event.issue.title.clone(),
            body: event.issue.body.clone(),
        },
        requester: Login::new(event.origin.sender.login.clone()),
        authorized_by,
        base: IntakeBase {
            default_branch: event.default_branch.clone(),
        },
        received_at,
    }))
}

/// The text of the queue message of `message`.
///
/// # Errors
///
/// Returns [`EncodeError::TooLarge`] when the text passes [`MAX_MESSAGE_BYTES`].
pub fn encode(message: &IntakeMessage) -> Result<String, EncodeError> {
    let text =
        serde_json::to_string(message).map_err(|error| EncodeError::Json(error.to_string()))?;
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(EncodeError::TooLarge { bytes: text.len() });
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use krixis_core::intake::{AuthorizedBy, IntakeMessage, Role};
    use krixis_core::units::Timestamp;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{EncodeError, MAX_MESSAGE_BYTES, encode, normalize};
    use crate::event::{Account, AccountKind, Issue, LabelEvent, Origin};
    use crate::names::Repository;
    use crate::run_id::DeliveryId;

    const DELIVERY: &str = "72D3162E-CC78-11E3-81AB-4C9367DC0958";

    fn event(body: &str) -> LabelEvent {
        LabelEvent {
            origin: Origin {
                repository: Repository::parse("Mechanema/krixis").expect("valid"),
                owner_kind: AccountKind::Organization,
                sender: Account {
                    login: "OctoCat".to_owned(),
                    kind: AccountKind::User,
                },
            },
            issue: Issue {
                number: 42,
                title: "Fix the parser".to_owned(),
                body: body.to_owned(),
            },
            default_branch: "main".to_owned(),
        }
    }

    fn message(body: &str) -> IntakeMessage {
        normalize(
            &event(body),
            &DeliveryId::new(Some(DELIVERY)).expect("valid"),
            AuthorizedBy::RepositoryRole { role: Role::Triage },
            Timestamp(1_796_342_400_000),
        )
        .expect("should normalize")
    }

    #[test]
    fn the_intent_holds_what_the_ingress_knows() {
        let text = encode(&message("It fails.")).expect("should encode");

        let value: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(
            value,
            json!({
                "kind": "start",
                "run_id": "krixis-9081e9644185d1153ebede846efaad8f",
                "source": "label",
                "delivery_id": "72d3162e-cc78-11e3-81ab-4c9367dc0958",
                "repository": {"owner": "Mechanema", "name": "krixis"},
                "issue": {"number": 42, "title": "Fix the parser", "body": "It fails."},
                "requester": "OctoCat",
                "authorized_by": {"rule": "repository_role", "role": "triage"},
                "base": {"default_branch": "main"},
                "received_at": 1_796_342_400_000_u64,
            })
        );
    }

    #[test]
    fn the_same_delivery_gives_the_same_message() {
        assert_eq!(message("It fails."), message("It fails."));
    }

    #[test]
    fn a_message_too_large_for_the_queue_is_refused() {
        let body = "x".repeat(MAX_MESSAGE_BYTES);

        let error = encode(&message(&body)).expect_err("should refuse");

        assert!(matches!(error, EncodeError::TooLarge { bytes } if bytes > MAX_MESSAGE_BYTES));
    }
}
