// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! One delivery, in the order of "Triggers and Authorization" (ADR-0003). An error at any step
//! denies, and nothing is enqueued.
//!
//! 1. The signature of the raw body: `401` when it is missing or wrong, before any parse.
//! 2. The kill switch, read from its KV namespace only once the signature holds: every delivery is
//!    dropped while it is on, and fails with `503` while it cannot be read (issue #16).
//! 3. The event: only `issues` `labeled` with `krixis/run`, and `issue_comment` `created`.
//! 4. The repository: in `managed_repositories`, ignoring case.
//! 5. The factory's own App and bot account: denied.
//! 6. The sender: the start rules for a label, the resume rules for a comment.
//! 7. The normalized intent, enqueued: `202`.
//!
//! A dropped event and a denied sender get `200`: GitHub expects a `2XX`, and a denial posts
//! nothing on the issue. The statuses of the errors show in the delivery log of the webhook, where
//! an operator can redeliver once the cause is fixed: a redelivery names the same run.
//!
//! | Outcome                                        | Status |
//! | ---------------------------------------------- | ------ |
//! | Enqueued                                       | 202    |
//! | Dropped, denied, comment not delivered         | 200    |
//! | Signed body that is not a payload, no delivery | 400    |
//! | Missing or wrong signature                     | 401    |
//! | Queue message too large                        | 413    |
//! | Configuration missing or invalid               | 500    |
//! | Role lookup failed                             | 502    |
//! | Kill switch unreadable, queue unavailable      | 503    |
//!
//! **Comments.** A comment is checked up to step 6, then logged, and never enqueued: how a
//! comment finds its run is open (docs/specification.md, "Waiting for a Human"). A comment on an
//! issue without the label `krixis/run` is dropped before any GitHub call, since no run waits
//! there: a stranger's comments then cost no role lookup.

use core::fmt;

use krixis_core::id::{IdError, RunId};
use krixis_core::intake::IntakeMessage;
use krixis_core::run::KillSwitch;
use krixis_core::units::Timestamp;
use thiserror::Error;

use crate::authorize::{
    Denial, LookupError, ResumeDecision, RoleLookup, StartDecision, authorize_resume,
    authorize_start,
};
use crate::event::{self, CommentEvent, EventError, Filtered, Ignored, LabelEvent, Trigger};
use crate::intake::{self, EncodeError};
use crate::names::Repository;
use crate::run_id::{DeliveryId, DeliveryIdError};
use crate::settings::{IngressSettings, SettingsError};
use crate::signature::{self, SignatureError, WebhookSecret};

/// The producer side of the intake queue.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the queue binding are not Send"
)]
pub trait IntakeQueue {
    /// Sends one message, as JSON text.
    ///
    /// # Errors
    ///
    /// Returns a [`QueueError`] when the message is not sent.
    async fn send(&self, text: String) -> Result<(), QueueError>;
}

/// The global kill switch (issue #16): the key `state` of the Workers KV namespace that
/// `krixis-worker` binds too, one source of truth for the ingress and every run.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of the KV binding are not Send"
)]
pub trait KillSwitchSource {
    /// The switch, now.
    ///
    /// # Errors
    ///
    /// Returns a [`SwitchError`] when the switch cannot be read: the delivery fails closed.
    async fn read(&self) -> Result<KillSwitch, SwitchError>;
}

/// A kill switch that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("the kill switch cannot be read: {0}")]
pub struct SwitchError(pub String);

/// A message that was not sent.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QueueError {
    /// The producer binding is missing.
    #[error("the intake queue is not bound: {0}")]
    NotConfigured(String),
    /// The queue refused the message.
    #[error("the intake queue refused the message: {0}")]
    Failed(String),
}

/// One delivery, as the Worker received it. The headers are not signed.
#[derive(Debug, Clone, Copy)]
pub struct Delivery<'a> {
    /// `X-Hub-Signature-256`.
    pub signature: Option<&'a str>,
    /// `X-GitHub-Event`.
    pub event: Option<&'a str>,
    /// `X-GitHub-Delivery`.
    pub delivery_id: Option<&'a str>,
    /// The raw body.
    pub body: &'a [u8],
}

/// The configuration of the Worker, read for each delivery. Each part is checked at the step that
/// needs it, so that an unsigned request learns nothing about it.
#[derive(Debug)]
pub struct Config {
    /// The webhook secret.
    pub secret: Result<WebhookSecret, String>,
    /// The settings.
    pub settings: Result<IngressSettings, SettingsError>,
    /// When the delivery arrived.
    pub now: Timestamp,
}

/// What the ingress did with a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The signature is missing or wrong.
    Unsigned(SignatureError),
    /// The delivery was dropped before the sender was checked.
    Dropped(Dropped),
    /// The sender may not start a run, or is the factory.
    Denied(Denial),
    /// A comment, checked and not delivered.
    Comment(ResumeDecision),
    /// The intent was enqueued.
    Enqueued(RunId),
    /// An error denied the delivery.
    Failed(Failure),
}

/// Why a delivery was dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dropped {
    /// The kill switch is on.
    KillSwitch,
    /// Another event, action or label.
    Ignored(Ignored),
    /// The repository is not managed.
    Unmanaged(Repository),
    /// A comment on an issue without the label `krixis/run`: no run waits there.
    NoRunWaits,
}

/// An error that denied a delivery.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Failure {
    /// The secret, the settings, the role lookup App or the queue binding is missing or invalid.
    #[error("the ingress is not configured: {0}")]
    Config(String),
    /// The signed body is not the payload of its event.
    #[error(transparent)]
    Payload(#[from] EventError),
    /// The delivery id cannot name a run.
    #[error(transparent)]
    DeliveryId(#[from] DeliveryIdError),
    /// The role lookup failed.
    #[error("the role lookup failed: {0}")]
    Lookup(String),
    /// The run id is invalid, which a digest never is.
    #[error(transparent)]
    RunId(#[from] IdError),
    /// The message cannot be sent.
    #[error(transparent)]
    Encode(#[from] EncodeError),
    /// The queue refused the message.
    #[error("{0}")]
    Queue(String),
    /// The kill switch cannot be read: it counts as on, and the answer says so, so that an
    /// operator can redeliver once it is readable.
    #[error(transparent)]
    KillSwitch(#[from] SwitchError),
}

impl Outcome {
    /// The HTTP status of the answer to GitHub.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Unsigned(_) => 401,
            Self::Dropped(_) | Self::Denied(_) | Self::Comment(_) => 200,
            Self::Enqueued(_) => 202,
            Self::Failed(failure) => match failure {
                Failure::Payload(_) | Failure::DeliveryId(_) => 400,
                Failure::Encode(EncodeError::TooLarge { .. }) => 413,
                Failure::Config(_) | Failure::RunId(_) | Failure::Encode(EncodeError::Json(_)) => {
                    500
                }
                Failure::Lookup(_) => 502,
                Failure::Queue(_) | Failure::KillSwitch(_) => 503,
            },
        }
    }

    /// The alert that the log line of the outcome carries, if any: an alert of the factory is a
    /// JSON log line with an `alert` field (docs/specification.md, "Operations").
    #[must_use]
    pub const fn alert(&self) -> Option<&'static str> {
        match self {
            Self::Failed(Failure::KillSwitch(_)) => Some(KillSwitch::UNREADABLE_ALERT),
            _ => None,
        }
    }

    /// One word for the logs and the body of the answer.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Unsigned(_) => "unsigned",
            Self::Dropped(_) => "dropped",
            Self::Denied(_) => "denied",
            Self::Comment(_) => "not_delivered",
            Self::Enqueued(_) => "enqueued",
            Self::Failed(_) => "failed",
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsigned(error) => write!(formatter, "{error}"),
            Self::Dropped(Dropped::KillSwitch) => formatter.write_str("the kill switch is on"),
            Self::Dropped(Dropped::Ignored(ignored)) => write!(formatter, "{ignored}"),
            Self::Dropped(Dropped::Unmanaged(repository)) => {
                write!(formatter, "{repository} is not in managed_repositories")
            }
            Self::Dropped(Dropped::NoRunWaits) => formatter.write_str(
                "the comment is on an issue without the label krixis/run: no run waits there",
            ),
            Self::Denied(denial) => write!(formatter, "the sender is denied: {denial}"),
            Self::Comment(ResumeDecision::Maintainer(_)) => formatter.write_str(
                "the author is a maintainer; the comment is not delivered: how a comment finds \
                 its run is open (issue #20)",
            ),
            Self::Comment(ResumeDecision::NotMaintainer(denial)) => write!(
                formatter,
                "the author is not a maintainer ({denial}); only the requester could resume, \
                 and finding the run of a comment is open (issue #20)"
            ),
            Self::Enqueued(run_id) => write!(formatter, "the intent of {run_id} is enqueued"),
            Self::Failed(failure) => write!(formatter, "{failure}"),
        }
    }
}

/// Handles one delivery.
pub async fn handle<K: KillSwitchSource, R: RoleLookup, Q: IntakeQueue>(
    delivery: &Delivery<'_>,
    config: &Config,
    switch: &K,
    roles: &R,
    queue: &Q,
) -> Outcome {
    // Step 1, before anything reads the body.
    let secret = match &config.secret {
        Ok(secret) => secret,
        Err(error) => return Outcome::Failed(Failure::Config(error.clone())),
    };
    if let Err(error) = signature::verify(secret, delivery.signature, delivery.body) {
        return Outcome::Unsigned(error);
    }
    // Step 2, after the signature: an unsigned request costs no read of the switch.
    match switch.read().await {
        Ok(KillSwitch::Off) => {}
        Ok(KillSwitch::On) => return Outcome::Dropped(Dropped::KillSwitch),
        Err(error) => return Outcome::Failed(Failure::KillSwitch(error)),
    }
    // Step 3.
    let trigger = match event::classify(delivery.event, delivery.body) {
        Ok(Filtered::Kept(trigger)) => *trigger,
        Ok(Filtered::Ignored(ignored)) => return Outcome::Dropped(Dropped::Ignored(ignored)),
        Err(error) => return Outcome::Failed(Failure::Payload(error)),
    };
    let settings = match &config.settings {
        Ok(settings) => settings,
        Err(error) => return Outcome::Failed(Failure::Config(error.to_string())),
    };
    let origin = match &trigger {
        Trigger::Label(label) => &label.origin,
        Trigger::Comment(comment) => &comment.origin,
    };
    // Step 4.
    if !settings.manages(&origin.repository) {
        return Outcome::Dropped(Dropped::Unmanaged(origin.repository.clone()));
    }
    // Step 5.
    if settings.is_factory(&origin.sender.login) {
        return Outcome::Denied(Denial::Factory);
    }
    // Steps 6 and 7.
    match trigger {
        Trigger::Label(label) => start(delivery, config, settings, &label, roles, queue).await,
        Trigger::Comment(comment) => resume(settings, &comment, roles).await,
    }
}

async fn start<R: RoleLookup, Q: IntakeQueue>(
    delivery: &Delivery<'_>,
    config: &Config,
    settings: &IngressSettings,
    label: &LabelEvent,
    roles: &R,
    queue: &Q,
) -> Outcome {
    // Checked before the role lookup: a delivery that cannot name a run costs no GitHub call.
    let delivery_id = match DeliveryId::new(delivery.delivery_id) {
        Ok(delivery_id) => delivery_id,
        Err(error) => return Outcome::Failed(Failure::DeliveryId(error)),
    };
    let authorized_by = match authorize_start(settings, &label.origin, roles).await {
        Ok(StartDecision::Allowed(authorized_by)) => authorized_by,
        Ok(StartDecision::Denied(denial)) => return Outcome::Denied(denial),
        Err(error) => return Outcome::Failed(lookup_failure(error)),
    };
    let message = match intake::normalize(label, &delivery_id, authorized_by, config.now) {
        Ok(message) => message,
        Err(error) => return Outcome::Failed(Failure::RunId(error)),
    };
    let text = match intake::encode(&message) {
        Ok(text) => text,
        Err(error) => return Outcome::Failed(Failure::Encode(error)),
    };
    match queue.send(text).await {
        Ok(()) => {
            let IntakeMessage::Start(intake) = message;
            Outcome::Enqueued(intake.run_id)
        }
        Err(error @ QueueError::NotConfigured(_)) => {
            Outcome::Failed(Failure::Config(error.to_string()))
        }
        Err(error @ QueueError::Failed(_)) => Outcome::Failed(Failure::Queue(error.to_string())),
    }
}

async fn resume<R: RoleLookup>(
    settings: &IngressSettings,
    comment: &CommentEvent,
    roles: &R,
) -> Outcome {
    if !comment.trigger_label {
        return Outcome::Dropped(Dropped::NoRunWaits);
    }
    match authorize_resume(settings, &comment.origin, roles).await {
        Ok(decision) => Outcome::Comment(decision),
        Err(error) => Outcome::Failed(lookup_failure(error)),
    }
}

fn lookup_failure(error: LookupError) -> Failure {
    match error {
        LookupError::NotConfigured(_) => Failure::Config(error.to_string()),
        LookupError::Failed(_) => Failure::Lookup(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};

    use krixis_core::intake::{AuthorizedBy, IntakeMessage, Role};
    use krixis_core::run::KillSwitch;
    use krixis_core::units::Timestamp;
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;

    use super::{
        Config, Delivery, Dropped, Failure, IntakeQueue, KillSwitchSource, Outcome, QueueError,
        SwitchError, handle,
    };
    use crate::authorize::tests::FakeRoles;
    use crate::authorize::{Denial, LookupError, ResumeDecision, RoleReply};
    use crate::event::tests::{account, commented, labeled};
    use crate::event::{AccountKind, Ignored};
    use crate::intake::MAX_MESSAGE_BYTES;
    use crate::run_id::DeliveryIdError;
    use crate::settings::SettingsError;
    use crate::settings::tests::settings;
    use crate::signature::tests::sign;
    use crate::signature::{SignatureError, WebhookSecret};

    const SECRET: &str = "a webhook secret";
    const DELIVERY: &str = "72d3162e-cc78-11e3-81ab-4c9367dc0958";
    const NOW: Timestamp = Timestamp(1_796_342_400_000);

    /// Keeps every message, or refuses them.
    #[derive(Default)]
    struct FakeQueue {
        refuse: Option<QueueError>,
        sent: RefCell<Vec<String>>,
    }

    impl IntakeQueue for FakeQueue {
        async fn send(&self, text: String) -> Result<(), QueueError> {
            if let Some(error) = &self.refuse {
                return Err(error.clone());
            }
            self.sent.borrow_mut().push(text);
            Ok(())
        }
    }

    /// A kill switch that answers `state`, and counts its reads.
    struct FakeSwitch {
        state: Result<KillSwitch, SwitchError>,
        reads: Cell<u32>,
    }

    impl FakeSwitch {
        fn new(state: Result<KillSwitch, SwitchError>) -> Self {
            Self {
                state,
                reads: Cell::new(0),
            }
        }

        fn off() -> Self {
            Self::new(Ok(KillSwitch::Off))
        }
    }

    impl KillSwitchSource for FakeSwitch {
        async fn read(&self) -> Result<KillSwitch, SwitchError> {
            self.reads.set(self.reads.get() + 1);
            self.state.clone()
        }
    }

    fn config() -> Config {
        Config {
            secret: Ok(WebhookSecret::new(SECRET).expect("valid")),
            settings: Ok(settings()),
            now: NOW,
        }
    }

    /// Runs one delivery of `payload` as `event`, signed with the secret, with the switch off.
    fn deliver(
        event: &str,
        payload: &Value,
        config: &Config,
        roles: &FakeRoles,
        queue: &FakeQueue,
    ) -> Outcome {
        deliver_with(event, payload, config, &FakeSwitch::off(), roles, queue)
    }

    /// Runs one delivery of `payload` as `event`, signed with the secret, with `switch`.
    fn deliver_with(
        event: &str,
        payload: &Value,
        config: &Config,
        switch: &FakeSwitch,
        roles: &FakeRoles,
        queue: &FakeQueue,
    ) -> Outcome {
        let body = serde_json::to_vec(payload).expect("should serialize");
        let signature = sign(SECRET, &body);
        let delivery = Delivery {
            signature: Some(&signature),
            event: Some(event),
            delivery_id: Some(DELIVERY),
            body: &body,
        };
        pollster::block_on(handle(&delivery, config, switch, roles, queue))
    }

    fn label_by(login: &str) -> Value {
        labeled(
            "mechanema",
            "Organization",
            account(login, "User"),
            "krixis/run",
        )
    }

    #[test]
    fn an_authorized_label_is_enqueued_at_once() {
        let roles = FakeRoles::role("write");
        let queue = FakeQueue::default();

        let outcome = deliver("issues", &label_by("bob"), &config(), &roles, &queue);

        assert_eq!(outcome.status(), 202);
        let Outcome::Enqueued(run_id) = &outcome else {
            panic!("should be enqueued: {outcome:?}");
        };
        let sent = queue.sent.borrow();
        assert_eq!(sent.len(), 1);
        let IntakeMessage::Start(intake) =
            serde_json::from_str(&sent[0]).expect("should be a message");
        assert_eq!(&intake.run_id, run_id);
        assert_eq!(intake.requester.as_str(), "bob");
        assert_eq!(
            intake.authorized_by,
            AuthorizedBy::RepositoryRole { role: Role::Write }
        );
        assert_eq!(intake.delivery_id.as_str(), DELIVERY);
        assert_eq!(intake.received_at, NOW);
    }

    #[test]
    fn the_same_delivery_enqueues_the_same_run() {
        let queue = FakeQueue::default();

        let first = deliver(
            "issues",
            &label_by("alice"),
            &config(),
            &FakeRoles::role("read"),
            &queue,
        );
        let again = deliver(
            "issues",
            &label_by("alice"),
            &config(),
            &FakeRoles::role("read"),
            &queue,
        );

        assert_eq!(first, again);
        let sent = queue.sent.borrow();
        assert_eq!(sent[0], sent[1], "a redelivery sends the same message");
    }

    #[test]
    fn a_missing_wrong_or_tampered_signature_gets_401_before_any_parse() {
        let queue = FakeQueue::default();
        let roles = FakeRoles::role("admin");
        let body = b"{not json at all";
        let good = sign(SECRET, br#"{"action":"labeled"}"#);
        let switch = FakeSwitch::off();
        for (signature, error) in [
            (None, SignatureError::Missing),
            (Some(sign("another secret", body)), SignatureError::Mismatch),
            (Some(good), SignatureError::Mismatch),
            (Some("sha256=zz".to_owned()), SignatureError::Malformed),
        ] {
            let delivery = Delivery {
                signature: signature.as_deref(),
                event: Some("issues"),
                delivery_id: Some(DELIVERY),
                body,
            };

            let outcome = pollster::block_on(handle(&delivery, &config(), &switch, &roles, &queue));

            assert_eq!(outcome, Outcome::Unsigned(error));
            assert_eq!(outcome.status(), 401);
        }
        assert!(queue.sent.borrow().is_empty());
        assert!(roles.asked.borrow().is_empty());
        assert_eq!(switch.reads.get(), 0, "an unsigned request reads no switch");
    }

    #[test]
    fn the_kill_switch_drops_every_delivery() {
        let switch = FakeSwitch::new(Ok(KillSwitch::On));
        let roles = FakeRoles::role("admin");
        let queue = FakeQueue::default();

        let outcome = deliver_with(
            "issues",
            &label_by("alice"),
            &config(),
            &switch,
            &roles,
            &queue,
        );

        assert_eq!(outcome, Outcome::Dropped(Dropped::KillSwitch));
        assert_eq!(outcome.status(), 200);
        assert_eq!(outcome.alert(), None);
        assert!(queue.sent.borrow().is_empty());
        assert!(roles.asked.borrow().is_empty(), "no role lookup");
        assert_eq!(switch.reads.get(), 1);
    }

    #[test]
    fn an_unreadable_kill_switch_fails_closed_with_503_and_an_alert() {
        let switch = FakeSwitch::new(Err(SwitchError("the namespace is unreachable".into())));
        let roles = FakeRoles::role("admin");
        let queue = FakeQueue::default();

        let outcome = deliver_with(
            "issues",
            &label_by("alice"),
            &config(),
            &switch,
            &roles,
            &queue,
        );

        assert_eq!(
            outcome,
            Outcome::Failed(Failure::KillSwitch(SwitchError(
                "the namespace is unreachable".into()
            )))
        );
        assert_eq!(outcome.status(), 503);
        assert_eq!(outcome.alert(), Some("krixis.kill_switch.unreadable"));
        assert!(queue.sent.borrow().is_empty());
        assert!(roles.asked.borrow().is_empty(), "no role lookup");
    }

    #[test]
    fn an_ignored_event_or_label_gets_200() {
        let queue = FakeQueue::default();
        let other = labeled("mechanema", "Organization", account("alice", "User"), "bug");

        let push = deliver(
            "push",
            &json!({"ref": "main"}),
            &config(),
            &FakeRoles::role("admin"),
            &queue,
        );
        let label = deliver(
            "issues",
            &other,
            &config(),
            &FakeRoles::role("admin"),
            &queue,
        );

        assert_eq!(
            push,
            Outcome::Dropped(Dropped::Ignored(Ignored::Event("push".to_owned())))
        );
        assert_eq!(
            label,
            Outcome::Dropped(Dropped::Ignored(Ignored::Label(Some("bug".to_owned()))))
        );
        assert_eq!(push.status(), 200);
        assert!(queue.sent.borrow().is_empty());
    }

    #[test]
    fn an_unmanaged_repository_is_dropped_and_another_case_is_managed() {
        let queue = FakeQueue::default();
        let unmanaged = labeled(
            "someone",
            "Organization",
            account("alice", "User"),
            "krixis/run",
        );
        let other_case = labeled(
            "MECHANEMA",
            "Organization",
            account("alice", "User"),
            "krixis/run",
        );

        let dropped = deliver(
            "issues",
            &unmanaged,
            &config(),
            &FakeRoles::role("admin"),
            &queue,
        );
        let kept = deliver(
            "issues",
            &other_case,
            &config(),
            &FakeRoles::role("admin"),
            &queue,
        );

        assert!(
            matches!(dropped, Outcome::Dropped(Dropped::Unmanaged(_))),
            "{dropped:?}"
        );
        assert_eq!(dropped.status(), 200);
        assert!(matches!(kept, Outcome::Enqueued(_)), "{kept:?}");
        assert_eq!(queue.sent.borrow().len(), 1);
    }

    #[test]
    fn the_factory_is_denied_even_on_the_allow_list() {
        let mut config = config();
        if let Ok(settings) = &mut config.settings {
            settings.allow_list = settings.factory_logins.clone();
        }
        let roles = FakeRoles::role("admin");
        let queue = FakeQueue::default();
        let payload = labeled(
            "mechanema",
            "Organization",
            account("Krixis-Factory[bot]", "Bot"),
            "krixis/run",
        );

        let outcome = deliver("issues", &payload, &config, &roles, &queue);
        let comment = deliver(
            "issue_comment",
            &commented(account("krixis-factory[bot]", "Bot"), &["krixis/run"]),
            &config,
            &roles,
            &queue,
        );

        assert_eq!(outcome, Outcome::Denied(Denial::Factory));
        assert_eq!(comment, Outcome::Denied(Denial::Factory));
        assert!(roles.asked.borrow().is_empty());
        assert!(queue.sent.borrow().is_empty());
    }

    #[test]
    fn a_denied_sender_gets_200_and_nothing_is_enqueued() {
        let queue = FakeQueue::default();
        let bot = labeled(
            "mechanema",
            "Organization",
            account("other[bot]", "Bot"),
            "krixis/run",
        );

        let read = deliver(
            "issues",
            &label_by("bob"),
            &config(),
            &FakeRoles::role("read"),
            &queue,
        );
        let not_bot = deliver("issues", &bot, &config(), &FakeRoles::role("admin"), &queue);
        let listed_bot = deliver(
            "issues",
            &labeled(
                "mechanema",
                "Organization",
                account("helper[bot]", "Bot"),
                "krixis/run",
            ),
            &config(),
            &FakeRoles::role("read"),
            &queue,
        );

        assert_eq!(read, Outcome::Denied(Denial::Role("read".to_owned())));
        assert_eq!(read.status(), 200);
        assert_eq!(
            not_bot,
            Outcome::Denied(Denial::NotAPerson(AccountKind::Bot))
        );
        assert!(
            matches!(listed_bot, Outcome::Enqueued(_)),
            "a bot on the allow-list passes"
        );
        assert_eq!(queue.sent.borrow().len(), 1);
    }

    #[test]
    fn errors_deny_with_their_status() {
        let queue = FakeQueue::default();
        let failing = FakeRoles::answering(Err(LookupError::Failed("HTTP 502".into())));
        let missing = FakeRoles::answering(Err(LookupError::NotConfigured("no key".into())));

        let lookup = deliver("issues", &label_by("bob"), &config(), &failing, &queue);
        let unconfigured = deliver("issues", &label_by("bob"), &config(), &missing, &queue);
        let mut no_settings = config();
        no_settings.settings = Err(SettingsError::Missing);
        let settings = deliver("issues", &label_by("bob"), &no_settings, &failing, &queue);
        let mut no_secret = config();
        no_secret.secret = Err("the secret is not set".into());
        let secret = deliver("issues", &label_by("bob"), &no_secret, &failing, &queue);
        let mut huge = label_by("alice");
        huge["issue"]["body"] = json!("x".repeat(MAX_MESSAGE_BYTES));
        let too_large = deliver("issues", &huge, &config(), &failing, &queue);
        let refused = deliver(
            "issues",
            &label_by("alice"),
            &config(),
            &failing,
            &FakeQueue {
                refuse: Some(QueueError::Failed("Too Many Requests".into())),
                ..FakeQueue::default()
            },
        );

        assert_eq!(lookup.status(), 502);
        assert_eq!(unconfigured.status(), 500);
        assert_eq!(settings.status(), 500);
        assert_eq!(secret.status(), 500);
        assert_eq!(too_large.status(), 413);
        assert_eq!(
            refused,
            Outcome::Failed(Failure::Queue(
                "the intake queue refused the message: Too Many Requests".into()
            ))
        );
        assert_eq!(refused.status(), 503);
        assert!(queue.sent.borrow().is_empty());
    }

    #[test]
    fn a_signed_delivery_without_a_delivery_id_or_payload_gets_400() {
        let queue = FakeQueue::default();
        let roles = FakeRoles::role("admin");
        let body = serde_json::to_vec(&label_by("alice")).expect("serializes");
        let signature = sign(SECRET, &body);
        let no_delivery = Delivery {
            signature: Some(&signature),
            event: Some("issues"),
            delivery_id: None,
            body: &body,
        };
        let broken = br#"{"action":"labeled","label":{"name":"krixis/run"}}"#;
        let broken_signature = sign(SECRET, broken);
        let broken_payload = Delivery {
            signature: Some(&broken_signature),
            event: Some("issues"),
            delivery_id: Some(DELIVERY),
            body: broken,
        };

        let switch = FakeSwitch::off();
        let missing = pollster::block_on(handle(&no_delivery, &config(), &switch, &roles, &queue));
        let payload =
            pollster::block_on(handle(&broken_payload, &config(), &switch, &roles, &queue));

        assert_eq!(
            missing,
            Outcome::Failed(Failure::DeliveryId(DeliveryIdError::Missing))
        );
        assert_eq!(missing.status(), 400);
        assert!(
            matches!(payload, Outcome::Failed(Failure::Payload(_))),
            "{payload:?}"
        );
        assert_eq!(payload.status(), 400);
        assert!(
            roles.asked.borrow().is_empty(),
            "no lookup for a broken delivery"
        );
    }

    #[test]
    fn a_comment_is_checked_and_never_enqueued() {
        let queue = FakeQueue::default();
        let unlabeled_roles = FakeRoles::role("admin");

        let unlabeled = deliver(
            "issue_comment",
            &commented(account("bob", "User"), &["bug"]),
            &config(),
            &unlabeled_roles,
            &queue,
        );
        let maintainer = deliver(
            "issue_comment",
            &commented(account("bob", "User"), &["krixis/run"]),
            &config(),
            &FakeRoles::role("maintain"),
            &queue,
        );
        let writer = deliver(
            "issue_comment",
            &commented(account("bob", "User"), &["krixis/run"]),
            &config(),
            &FakeRoles::role("write"),
            &queue,
        );
        let stranger = deliver(
            "issue_comment",
            &commented(account("bob", "User"), &["krixis/run"]),
            &config(),
            &FakeRoles::answering(Ok(RoleReply::NotCollaborator)),
            &queue,
        );

        assert_eq!(unlabeled, Outcome::Dropped(Dropped::NoRunWaits));
        assert!(
            unlabeled_roles.asked.borrow().is_empty(),
            "no lookup without the label"
        );
        assert_eq!(
            maintainer,
            Outcome::Comment(ResumeDecision::Maintainer(Some(Role::Maintain)))
        );
        assert_eq!(
            writer,
            Outcome::Comment(ResumeDecision::NotMaintainer(Denial::Role(
                "write".to_owned()
            )))
        );
        assert_eq!(
            stranger,
            Outcome::Comment(ResumeDecision::NotMaintainer(Denial::NotCollaborator))
        );
        assert_eq!(maintainer.status(), 200);
        assert!(queue.sent.borrow().is_empty(), "no comment is enqueued");
    }
}
