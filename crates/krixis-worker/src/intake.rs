// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The consumer of the intake queue (issue #20): each message of `krixis-ingress` becomes the
//! start of a run, delivered to the run's Durable Object.
//!
//! For each message of a batch, one by one:
//!
//! 1. Decode the text of the message: a [`krixis_core::intake::IntakeMessage`].
//! 2. Add the scope and the limits of the run from the settings of the consumer
//!    (`KRIXIS_INTAKE_SETTINGS`, [`IntakeSettings`]): the `allowed_paths` and `forbidden_paths` of
//!    the repository, and the `RunConfig` of the run.
//! 3. Post a `start` delivery, the JSON body that the development route of `src/lib.rs` posts too,
//!    to `POST /events` of the Durable Object named by the run id (`id_from_name`). The event id is
//!    the delivery id, so a redelivery is dropped there (ADR-0001).
//! 4. Acknowledge the message, or retry it alone ([`decide`]).
//!
//! Each message is acknowledged or retried on its own, so a failure never retries the rest of the
//! batch, and the handler never fails: a batch whose handler throws is retried whole.
//!
//! | Outcome                                               | Decision                        |
//! | ----------------------------------------------------- | ------------------------------- |
//! | The run answered `2XX`, a duplicate included          | Acknowledge                     |
//! | No answer, `429` or `5XX`, settings missing           | Retry after [`retry_delay`]     |
//! | Not a message, or a `4XX` that a retry cannot change  | Retry at once, to the dead letters |
//!
//! After [`MAX_RETRIES`] retries, Cloudflare Queues moves a message to the dead-letter queue of
//! the consumer ("Dead Letter Queues", checked on 2026-12-04): `wrangler.jsonc` sets both, and a
//! test checks that they agree. A malformed message cannot loop: it is retried with no delay, so it
//! reaches the dead-letter queue after [`MAX_RETRIES`] quick attempts and stays there for an
//! operator, four days without a consumer.

use core::fmt;

use krixis_core::id::{EventId, RunId};
use krixis_core::intake::{Intake, IntakeMessage};
use krixis_core::run::{RunConfig, Start};
use krixis_orchestrator::github::Repository;
use krixis_orchestrator::{Intent, IntentBase, IntentIssue, IntentRepository};
use serde::{Deserialize, Serialize};
use serde_json::json;
use worker::js_sys::Uint8Array;
use worker::{
    Env, MessageBatch, MessageExt as _, Method, ObjectNamespace, QueueRetryOptionsBuilder, Request,
    RequestInit, console_error, console_log, console_warn,
};

use crate::{RUN_BINDING, run};

/// The variable that holds the settings of the consumer, as JSON text.
pub const SETTINGS_VAR: &str = "KRIXIS_INTAKE_SETTINGS";
/// The retries of a message before the dead-letter queue: `max_retries` in `wrangler.jsonc`.
pub const MAX_RETRIES: u32 = 8;
/// The delay before the first retry of a message, in seconds: `retry_delay` in `wrangler.jsonc`,
/// which also delays the messages of a batch whose handler failed.
pub const BASE_DELAY_S: u32 = 15;
/// The longest delay before a retry, in seconds. With [`MAX_RETRIES`], a message is retried for
/// 15 + 30 + 60 + 120 + 240 + 480 + 900 + 900 seconds, about 46 minutes, before the dead letters.
pub const MAX_DELAY_S: u32 = 900;

/// The settings of the consumer: where an issue-triggered run gets its scope and its limits.
///
/// The ingress knows the trigger, not the policy: the scope and the limits bound what a run may
/// change and spend, so they come from the operator's configuration, never from the issue, which
/// anyone may write. One entry per managed repository; a repository without an entry starts no
/// run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeSettings {
    /// The limits and the settings of a run: the `RunConfig` of `krixis-core`.
    pub run: RunConfig,
    /// The scope of the runs of each managed repository.
    #[serde(default)]
    pub repositories: Vec<RepositoryScope>,
}

/// The scope of the runs of one managed repository.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryScope {
    /// The repository, as `owner/name`, compared without case.
    pub repository: Repository,
    /// The paths that a change may touch: `allowed_paths` of `intent.json`. Never empty.
    pub allowed_paths: Vec<String>,
    /// The paths that a change must not touch, on top of the built-in list.
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    /// The limits and the settings of the runs of this repository, instead of `run`.
    #[serde(default)]
    pub run: Option<RunConfig>,
}

impl IntakeSettings {
    /// Reads the settings from their JSON text.
    ///
    /// # Errors
    ///
    /// Returns why the text is not the settings, or why an entry would start useless runs.
    pub fn parse(text: &str) -> Result<Self, String> {
        let settings: Self = serde_json::from_str(text)
            .map_err(|error| format!("{SETTINGS_VAR} is invalid: {error}"))?;
        if let Some(scope) = settings
            .repositories
            .iter()
            .find(|scope| scope.allowed_paths.is_empty())
        {
            return Err(format!(
                "{SETTINGS_VAR}: allowed_paths of {} is empty, so every change would be denied",
                scope.repository
            ));
        }
        Ok(settings)
    }

    /// The scope of `repository`, ignoring case.
    #[must_use]
    pub fn scope(&self, repository: &Repository) -> Option<&RepositoryScope> {
        self.repositories
            .iter()
            .find(|scope| scope.repository.same_as(repository))
    }
}

/// What became of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The run's Durable Object applied the start, or had already.
    Delivered,
    /// A failure that a later attempt may not meet: no answer, the run busy or failing, the
    /// settings missing.
    Transient(String),
    /// A message that no attempt can deliver: not a message, or refused by the run.
    Malformed(String),
}

/// What the consumer does with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Acknowledge it: it is never delivered again.
    Ack,
    /// Retry it alone, after `delay_seconds`.
    Retry {
        /// The delay before the next delivery.
        delay_seconds: u32,
        /// Whether this was its last delivery: Cloudflare Queues then moves it to the dead-letter
        /// queue instead.
        dead_letter: bool,
    },
}

/// The delay before the retry that follows delivery number `attempts`, counted from 1: twice as
/// long each time, from [`BASE_DELAY_S`] up to [`MAX_DELAY_S`].
#[must_use]
pub const fn retry_delay(attempts: u32) -> u32 {
    let doublings = attempts.saturating_sub(1);
    let factor = match 1_u32.checked_shl(doublings) {
        Some(factor) => factor,
        None => u32::MAX,
    };
    let delay = BASE_DELAY_S.saturating_mul(factor);
    if delay > MAX_DELAY_S {
        MAX_DELAY_S
    } else {
        delay
    }
}

/// What to do with a message whose delivery number `attempts` had `outcome`.
#[must_use]
pub const fn decide(outcome: &Outcome, attempts: u32) -> Decision {
    // Cloudflare Queues counts the deliveries from 1: after `MAX_RETRIES` retries, the delivery
    // that fails is the last one.
    let dead_letter = attempts > MAX_RETRIES;
    match outcome {
        Outcome::Delivered => Decision::Ack,
        Outcome::Transient(_) => Decision::Retry {
            delay_seconds: retry_delay(attempts),
            dead_letter,
        },
        Outcome::Malformed(_) => Decision::Retry {
            delay_seconds: 0,
            dead_letter,
        },
    }
}

/// The outcome of the answer of the run's Durable Object to a delivery: its status, or why there
/// is none.
#[must_use]
pub fn classify(reply: Result<u16, String>) -> Outcome {
    match reply {
        Ok(200..=299) => Outcome::Delivered,
        Ok(status @ 429) => Outcome::Transient(format!("the run answered HTTP {status}")),
        Ok(status @ 400..=499) => {
            Outcome::Malformed(format!("the run refused the delivery with HTTP {status}"))
        }
        Ok(status) => Outcome::Transient(format!("the run answered HTTP {status}")),
        Err(error) => Outcome::Transient(format!("the run did not answer: {error}")),
    }
}

/// The message in `text`, the body of a queue message.
///
/// # Errors
///
/// Returns why the body is not a message: not text, not JSON, or not a message of the ingress.
pub fn decode(text: Option<&str>) -> Result<Intake, String> {
    let text = text.ok_or("the body of the message is not text")?;
    // The serde message can quote the issue, which is untrusted: keep its position only.
    let message: IntakeMessage = serde_json::from_str(text).map_err(|error| {
        format!(
            "the message is not an intake message (line {}, column {})",
            error.line(),
            error.column()
        )
    })?;
    let IntakeMessage::Start(intake) = message;
    Ok(intake)
}

/// The body that starts a run: a `start` delivery of `src/run.rs`, as the development route posts
/// it. `run::Delivery` only deserializes, so this is its serializing twin, and a test parses one
/// with the other.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Outgoing<'a> {
    Start {
        id: &'a EventId,
        intent: &'a Intent,
        start: &'a Start,
    },
}

/// A start, ready for the run's Durable Object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The run id: the name of the Durable Object.
    pub run_id: RunId,
    /// The JSON body of `POST /events`.
    pub body: Vec<u8>,
}

/// The start of the run of `intake`, with the scope and the limits of its repository.
///
/// # Errors
///
/// Returns [`Outcome::Malformed`] when the repository of the message is not a repository, and
/// [`Outcome::Transient`] when the settings give it no scope, which the operator can fix.
pub fn prepare(intake: &Intake, settings: &IntakeSettings) -> Result<Prepared, Outcome> {
    let repository = Repository::new(&intake.repository.owner, &intake.repository.name)
        .map_err(|error| Outcome::Malformed(format!("the repository is invalid: {error}")))?;
    let scope = settings.scope(&repository).ok_or_else(|| {
        Outcome::Transient(format!(
            "{SETTINGS_VAR} gives {repository} no scope: add it to `repositories`"
        ))
    })?;
    // The message carries the default branch only: the loop resolves the target commit once,
    // before the first sandbox call (issue #7). The requester, the rule that allowed it, the
    // source and the time of the trigger are logged, not stored.
    let intent = Intent {
        run_id: intake.run_id.clone(),
        title: intake.issue.title.clone(),
        body: intake.issue.body.clone(),
        allowed_paths: scope.allowed_paths.clone(),
        forbidden_paths: scope.forbidden_paths.clone(),
        overrides: Vec::new(),
        repository: Some(IntentRepository {
            owner: intake.repository.owner.clone(),
            name: intake.repository.name.clone(),
        }),
        issue: Some(IntentIssue {
            number: intake.issue.number,
        }),
        base: Some(IntentBase {
            branch: Some(intake.base.default_branch.clone()),
            commit: None,
        }),
    };
    let start = Start {
        run_id: intake.run_id.clone(),
        requester: intake.requester.clone(),
        config: scope.run.unwrap_or(settings.run),
    };
    let body = serde_json::to_vec(&Outgoing::Start {
        id: &intake.delivery_id,
        intent: &intent,
        start: &start,
    })
    .map_err(|error| Outcome::Malformed(format!("cannot encode the start: {error}")))?;
    Ok(Prepared {
        run_id: intake.run_id.clone(),
        body,
    })
}

/// Delivers a start to the run's Durable Object.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of a Durable Object stub are not Send"
)]
pub trait RunDelivery {
    /// Posts `body` to `POST /events` of the Durable Object named `run_id`.
    ///
    /// # Errors
    ///
    /// Returns why no answer came. An HTTP error status is an answer.
    async fn deliver(&self, run_id: &RunId, body: Vec<u8>) -> Result<u16, String>;
}

/// The outcome of one message, with the run it names when it could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Processed {
    /// The run of the message.
    pub run_id: Option<RunId>,
    /// What became of it.
    pub outcome: Outcome,
}

/// Processes the message whose body is `text`.
pub async fn process<R: RunDelivery>(
    text: Option<&str>,
    settings: &Result<IntakeSettings, String>,
    runs: &R,
) -> Processed {
    let intake = match decode(text) {
        Ok(intake) => intake,
        Err(error) => {
            return Processed {
                run_id: None,
                outcome: Outcome::Malformed(error),
            };
        }
    };
    let run_id = Some(intake.run_id.clone());
    let settings = match settings {
        Ok(settings) => settings,
        Err(error) => {
            return Processed {
                run_id,
                outcome: Outcome::Transient(error.clone()),
            };
        }
    };
    let outcome = match prepare(&intake, settings) {
        Ok(prepared) => classify(runs.deliver(&prepared.run_id, prepared.body).await),
        Err(outcome) => outcome,
    };
    Processed { run_id, outcome }
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delivered => formatter.write_str("delivered"),
            Self::Transient(reason) | Self::Malformed(reason) => formatter.write_str(reason),
        }
    }
}

impl Outcome {
    /// One word for the logs.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Transient(_) => "transient",
            Self::Malformed(_) => "malformed",
        }
    }
}

/// The run Durable Objects of the `RUN` binding, or why the binding is missing.
pub(crate) struct DurableRuns(Result<ObjectNamespace, String>);

impl DurableRuns {
    /// The run Durable Objects of `env`.
    pub(crate) fn from_env(env: &Env) -> Self {
        Self(
            env.durable_object(RUN_BINDING)
                .map_err(|error| format!("the binding {RUN_BINDING} is missing: {error}")),
        )
    }
}

impl RunDelivery for DurableRuns {
    async fn deliver(&self, run_id: &RunId, body: Vec<u8>) -> Result<u16, String> {
        let namespace = self.0.as_ref().map_err(Clone::clone)?;
        let stub = namespace
            .id_from_name(run_id.as_str())
            .and_then(|id| id.get_stub())
            .map_err(|error| error.to_string())?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post);
        init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
        let url = format!("https://run{}", run::EVENTS_PATH);
        let request = Request::new_with_init(&url, &init).map_err(|error| error.to_string())?;
        let response = stub
            .fetch_with_request(request)
            .await
            .map_err(|error| error.to_string())?;
        Ok(response.status_code())
    }
}

/// Consumes one batch of the intake queue: each message is acknowledged or retried on its own.
pub async fn consume(batch: &MessageBatch<String>, env: &Env) {
    let settings = env
        .var(SETTINGS_VAR)
        .map_err(|_| format!("the variable {SETTINGS_VAR} is not set"))
        .and_then(|text| IntakeSettings::parse(&text.to_string()));
    let runs = DurableRuns::from_env(env);
    for message in batch.raw_iter() {
        let attempts = message.attempts();
        let processed = process(message.body().as_string().as_deref(), &settings, &runs).await;
        let decision = decide(&processed.outcome, attempts);
        log(&message.id(), attempts, &processed, decision);
        match decision {
            Decision::Ack => message.ack(),
            Decision::Retry { delay_seconds, .. } => message.retry_with_options(
                &QueueRetryOptionsBuilder::new()
                    .with_delay_seconds(delay_seconds)
                    .build(),
            ),
        }
    }
}

/// Logs one JSON line for a message. The body of the message is never logged: it holds the issue.
fn log(message: &str, attempts: u32, processed: &Processed, decision: Decision) {
    let (retry, delay_seconds, dead_letter) = match decision {
        Decision::Ack => (false, None, false),
        Decision::Retry {
            delay_seconds,
            dead_letter,
        } => (true, Some(delay_seconds), dead_letter),
    };
    let line = json!({
        "krixis": "intake",
        "message": message,
        "attempts": attempts,
        "run_id": processed.run_id.as_ref().map(RunId::as_str),
        "outcome": processed.outcome.kind(),
        "reason": processed.outcome.to_string(),
        "retry": retry,
        "delay_seconds": delay_seconds,
        "dead_letter": dead_letter,
    });
    match &processed.outcome {
        Outcome::Delivered => console_log!("{line}"),
        Outcome::Transient(_) if !dead_letter => console_warn!("{line}"),
        Outcome::Transient(_) | Outcome::Malformed(_) => console_error!("{line}"),
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use krixis_core::id::{EventId, Login, RunId};
    use krixis_core::intake::{
        AuthorizedBy, Intake, IntakeBase, IntakeIssue, IntakeMessage, IntakeRepository, Source,
    };
    use krixis_core::units::Timestamp;
    use serde_json::{Value, json};
    use similar_asserts::assert_eq;

    use super::{
        BASE_DELAY_S, Decision, IntakeSettings, IntentBase, MAX_DELAY_S, MAX_RETRIES, Outcome,
        Prepared, RunDelivery, classify, decide, decode, prepare, process, retry_delay,
    };
    use crate::run::Delivery;

    const DELIVERY: &str = "72d3162e-cc78-11e3-81ab-4c9367dc0958";
    const RUN_ID: &str = "krixis-9081e9644185d1153ebede846efaad8f";

    fn run_config(budget: u64) -> Value {
        json!({
            "limits": {"budget": budget, "max_duration": 3_600_000, "plan_attempts": 2,
                       "remediation_rounds": 3},
            "retries": {"max": 2, "delay": 1000},
            "kill_switch_interval": 60_000,
            "clarification_deadline": 604_800_000,
            "github_writes": true,
        })
    }

    fn settings() -> IntakeSettings {
        IntakeSettings::parse(
            &json!({
                "run": run_config(1_000),
                "repositories": [
                    {"repository": "mechanema/krixis", "allowed_paths": ["crates/**", "docs/**"],
                     "forbidden_paths": ["crates/krixis-ingress/**"]},
                    {"repository": "mechanema/other", "allowed_paths": ["src/**"],
                     "run": run_config(5)},
                ],
            })
            .to_string(),
        )
        .expect("should be valid settings")
    }

    fn intake(owner: &str) -> Intake {
        Intake {
            run_id: RunId::new(RUN_ID).expect("valid"),
            source: Source::Label,
            delivery_id: EventId::new(DELIVERY),
            repository: IntakeRepository {
                owner: owner.to_owned(),
                name: "krixis".to_owned(),
            },
            issue: IntakeIssue {
                number: 42,
                title: "Fix the parser".to_owned(),
                body: "It fails.".to_owned(),
            },
            requester: Login::new("octocat"),
            authorized_by: AuthorizedBy::AllowList,
            base: IntakeBase {
                default_branch: "main".to_owned(),
            },
            received_at: Timestamp(1_796_342_400_000),
        }
    }

    fn text(intake: Intake) -> String {
        serde_json::to_string(&IntakeMessage::Start(intake)).expect("should serialize")
    }

    /// Answers each delivery with one status, and keeps them.
    struct FakeRuns {
        reply: Result<u16, String>,
        delivered: RefCell<Vec<(String, Vec<u8>)>>,
    }

    impl FakeRuns {
        fn answering(reply: Result<u16, String>) -> Self {
            Self {
                reply,
                delivered: RefCell::new(Vec::new()),
            }
        }
    }

    impl RunDelivery for FakeRuns {
        async fn deliver(&self, run_id: &RunId, body: Vec<u8>) -> Result<u16, String> {
            self.delivered
                .borrow_mut()
                .push((run_id.as_str().to_owned(), body));
            self.reply.clone()
        }
    }

    #[test]
    fn the_start_is_the_delivery_that_the_run_reads() {
        let Prepared { run_id, body } =
            prepare(&intake("Mechanema"), &settings()).expect("should prepare");

        let delivery: Delivery =
            serde_json::from_slice(&body).expect("the run should read the delivery");
        let Delivery::Start { id, intent, start } = delivery else {
            panic!("should be a start");
        };
        assert_eq!(run_id.as_str(), RUN_ID);
        assert_eq!(id.as_str(), DELIVERY, "the event id is the delivery id");
        assert_eq!(intent.run_id, start.run_id, "the loop refuses a mismatch");
        assert_eq!(intent.run_id, run_id);
        assert_eq!(intent.title, "Fix the parser");
        assert_eq!(intent.body, "It fails.");
        assert_eq!(intent.allowed_paths, ["crates/**", "docs/**"]);
        assert_eq!(intent.forbidden_paths, ["crates/krixis-ingress/**"]);
        assert!(intent.overrides.is_empty());
        let repository = intent.repository.as_ref().expect("a repository");
        assert_eq!(
            (repository.owner.as_str(), repository.name.as_str()),
            ("Mechanema", "krixis")
        );
        assert_eq!(intent.issue.map(|issue| issue.number), Some(42));
        assert_eq!(
            intent.base,
            Some(IntentBase {
                branch: Some("main".to_owned()),
                commit: None,
            }),
            "the loop resolves the target commit"
        );
        assert_eq!(start.requester.as_str(), "octocat");
        assert_eq!(start.config, settings().run);
    }

    #[test]
    fn a_repository_can_have_its_own_limits() {
        let mut other = intake("mechanema");
        other.repository.name = "other".to_owned();

        let Prepared { body, .. } = prepare(&other, &settings()).expect("should prepare");

        let Delivery::Start { start, intent, .. } =
            serde_json::from_slice(&body).expect("a delivery")
        else {
            panic!("should be a start");
        };
        assert_eq!(start.config.limits.budget.0, 5);
        assert!(intent.forbidden_paths.is_empty());
    }

    #[test]
    fn a_repository_without_a_scope_waits_for_the_operator() {
        let mut unknown = intake("someone");
        unknown.repository.name = "else".to_owned();

        assert!(matches!(
            prepare(&unknown, &settings()),
            Err(Outcome::Transient(_))
        ));
        let mut invalid = intake("mechanema");
        invalid.repository.name = "../escape".to_owned();
        assert!(matches!(
            prepare(&invalid, &settings()),
            Err(Outcome::Malformed(_))
        ));
    }

    #[test]
    fn a_malformed_message_is_never_delivered() {
        let runs = FakeRuns::answering(Ok(200));
        let mut invalid_run_id =
            serde_json::to_value(IntakeMessage::Start(intake("mechanema"))).expect("serializes");
        invalid_run_id["run_id"] = json!("krixis-../escape");
        let mut other_kind = invalid_run_id.clone();
        other_kind["run_id"] = json!(RUN_ID);
        other_kind["kind"] = json!("resume");

        for body in [
            None,
            Some("not json".to_owned()),
            Some("{}".to_owned()),
            Some(invalid_run_id.to_string()),
            Some(other_kind.to_string()),
        ] {
            let processed = pollster::block_on(process(body.as_deref(), &Ok(settings()), &runs));

            assert!(
                matches!(processed.outcome, Outcome::Malformed(_)),
                "{body:?}: {processed:?}"
            );
            assert_eq!(
                decide(&processed.outcome, 1),
                Decision::Retry {
                    delay_seconds: 0,
                    dead_letter: false
                }
            );
        }
        assert!(runs.delivered.borrow().is_empty());
        let error = decode(Some(r#"{"kind":"start","issue":{"title":"secret text"}}"#))
            .expect_err("should fail");
        assert!(!error.contains("secret text"), "{error}");
    }

    #[test]
    fn a_message_is_delivered_to_its_run() {
        let runs = FakeRuns::answering(Ok(200));

        let processed = pollster::block_on(process(
            Some(&text(intake("mechanema"))),
            &Ok(settings()),
            &runs,
        ));

        assert_eq!(processed.outcome, Outcome::Delivered);
        assert_eq!(processed.run_id.map(String::from).as_deref(), Some(RUN_ID));
        assert_eq!(decide(&processed.outcome, 1), Decision::Ack);
        let delivered = runs.delivered.borrow();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, RUN_ID);
    }

    #[test]
    fn missing_settings_retry_without_a_delivery() {
        let runs = FakeRuns::answering(Ok(200));

        let processed = pollster::block_on(process(
            Some(&text(intake("mechanema"))),
            &Err("the variable KRIXIS_INTAKE_SETTINGS is not set".to_owned()),
            &runs,
        ));

        assert!(matches!(processed.outcome, Outcome::Transient(_)));
        assert!(runs.delivered.borrow().is_empty());
    }

    #[test]
    fn the_answer_of_the_run_decides() {
        assert_eq!(classify(Ok(200)), Outcome::Delivered);
        assert_eq!(classify(Ok(204)), Outcome::Delivered);
        for status in [400, 404, 405] {
            assert!(
                matches!(classify(Ok(status)), Outcome::Malformed(_)),
                "{status}"
            );
        }
        for status in [429, 500, 502, 503] {
            assert!(
                matches!(classify(Ok(status)), Outcome::Transient(_)),
                "{status}"
            );
        }
        assert!(matches!(
            classify(Err("Durable Object overloaded".into())),
            Outcome::Transient(_)
        ));
    }

    #[test]
    fn each_retry_waits_twice_as_long_up_to_a_cap() {
        assert_eq!(retry_delay(1), BASE_DELAY_S);
        assert_eq!(retry_delay(2), 30);
        assert_eq!(retry_delay(3), 60);
        assert_eq!(retry_delay(7), MAX_DELAY_S, "15 * 64 = 960 is capped");
        assert_eq!(retry_delay(0), BASE_DELAY_S);
        assert_eq!(retry_delay(u32::MAX), MAX_DELAY_S);
        let total: u32 = (1..=MAX_RETRIES).map(retry_delay).sum();
        assert_eq!(total, 2_745, "about 46 minutes before the dead letters");
    }

    #[test]
    fn a_message_that_keeps_failing_goes_to_the_dead_letters() {
        let failing = Outcome::Transient("the run answered HTTP 500".into());

        assert_eq!(
            decide(&failing, 1),
            Decision::Retry {
                delay_seconds: 15,
                dead_letter: false
            }
        );
        assert_eq!(
            decide(&failing, MAX_RETRIES),
            Decision::Retry {
                delay_seconds: MAX_DELAY_S,
                dead_letter: false
            }
        );
        assert_eq!(
            decide(&failing, MAX_RETRIES + 1),
            Decision::Retry {
                delay_seconds: MAX_DELAY_S,
                dead_letter: true
            }
        );
        assert_eq!(
            decide(&Outcome::Malformed("x".into()), MAX_RETRIES + 1),
            Decision::Retry {
                delay_seconds: 0,
                dead_letter: true
            }
        );
    }

    #[test]
    fn the_consumer_settings_of_wrangler_match_the_code() {
        let wrangler = include_str!("../wrangler.jsonc");

        assert!(
            wrangler.contains(&format!("\"max_retries\": {MAX_RETRIES},")),
            "max_retries of wrangler.jsonc should be {MAX_RETRIES}"
        );
        assert!(
            wrangler.contains(&format!("\"retry_delay\": {BASE_DELAY_S},")),
            "retry_delay of wrangler.jsonc should be {BASE_DELAY_S}"
        );
        assert!(wrangler.contains("\"dead_letter_queue\": \"krixis-intake-dlq\""));
    }

    #[test]
    fn settings_that_would_start_useless_runs_are_refused() {
        let empty = json!({"run": run_config(1),
                           "repositories": [{"repository": "a/b", "allowed_paths": []}]});
        let typo = json!({"run": run_config(1),
                          "repositories": [{"repository": "a/b", "allowed_path": ["x"]}]});
        let invalid = json!({"run": run_config(1),
                             "repositories": [{"repository": "a", "allowed_paths": ["x"]}]});

        for value in [empty, typo, invalid, json!({"repositories": []})] {
            assert!(
                IntakeSettings::parse(&value.to_string()).is_err(),
                "{value} should be refused"
            );
        }
    }
}
