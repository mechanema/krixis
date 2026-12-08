// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The GitHub writes of the loop (issue #14): the question and the notice go through the GitHub
//! port, once per command across its retries; `Publishing` pushes the stored final patch on the
//! base of the run, then opens the pull request on its branch (issue #7); a run without a
//! repository, an issue or a base fails its writes clearly; and a `clarify` outcome while GitHub
//! writes are off stores the question.

use krixis_agent::{ModelClient, ReplayClient};
use krixis_core::run::{CloseReason, Command, EscalationReason, GitHubWrite, Phase, RunConfig};
use krixis_decider::Decider;
use similar_asserts::assert_eq;

use super::harness::{
    BASE_COMMIT, Harness, confident_decider, config, decider_with, happy_replies, intent,
};
use crate::github::{RunBase, WriteKind};

/// A triage that asks the requester a question: `TRIAGE-03 = false @ 0.92`, example T-7.
fn clarifying_harness() -> Harness<ReplayClient, krixis_decider::MockDecider> {
    Harness::new(
        ReplayClient::new(Vec::new()),
        decider_with("TRIAGE-03", false, 0.92),
    )
}

/// The limits of the tests, with GitHub writes on.
fn writing() -> RunConfig {
    RunConfig {
        github_writes: true,
        ..config()
    }
}

fn phase<M: ModelClient, D: Decider>(harness: &Harness<M, D>) -> Option<Phase> {
    harness
        .snapshot()
        .run
        .as_ref()
        .map(krixis_core::run::Run::phase)
}

#[test]
fn a_clarify_outcome_posts_the_question_then_the_notice_of_its_deadline() {
    // Arrange
    let harness = clarifying_harness();
    harness.start(writing());

    // Act: one wake runs the triage and posts the question.
    let asked = harness.wake();

    // Assert
    assert_eq!(asked.phase, Some(Phase::AwaitingHuman));
    assert!(asked.failures.is_empty(), "{:?}", asked.failures);
    let calls = harness.github.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let question = &calls[0];
    assert_eq!(question.kind, WriteKind::Question);
    assert_eq!(question.managed, "mechanema/krixis");
    assert_eq!(question.issue, Some(14));
    let body = question.body.as_deref().unwrap_or_default();
    assert!(
        body.contains("Reply with a comment on this issue") && body.contains("krixis-loop-test"),
        "{body}"
    );
    assert!(
        harness
            .artifacts
            .keys()
            .iter()
            .all(|key| !key.contains("/questions/")),
        "the question is a comment, not an artifact"
    );

    // Act: nobody answers before the deadline.
    let reports = harness.run_to_rest();

    // Assert: the run closes, and says so on the issue.
    assert!(reports.iter().all(|report| report.failures.is_empty()));
    assert_eq!(
        phase(&harness),
        Some(Phase::Closed(CloseReason::Unanswered))
    );
    let calls = harness.github.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[1].kind, WriteKind::Notice);
    assert_ne!(
        calls[0].key, calls[1].key,
        "each comment has its own command"
    );
    assert!(
        calls[1]
            .body
            .as_deref()
            .is_some_and(|body| body.contains("nobody answered its question")),
        "{calls:?}"
    );
    assert_eq!(harness.github.posted(), 2);
}

#[test]
fn a_question_cut_by_a_crash_is_retried_with_its_key_and_posted_once() {
    // Arrange: the comment is posted, and the object is evicted before its result is stored.
    let harness = clarifying_harness();
    harness.start(writing());
    harness.store.fail_once(|commit, snapshot| {
        commit.finished.is_some_and(|attempt| {
            snapshot.dispatches.iter().any(|dispatch| {
                dispatch.attempt == attempt
                    && matches!(
                        dispatch.command,
                        Command::WriteGitHub {
                            write: GitHubWrite::Question,
                            ..
                        }
                    )
            })
        })
    });

    // Act
    let cut = pollster::block_on(
        harness
            .orchestrator()
            .wake(krixis_core::run::KillSwitch::Off),
    );
    harness.run_to_rest();

    // Assert: the retry keeps the key of the command and finds the comment; then the deadline
    // closes the run with its notice.
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    let calls = harness.github.calls();
    let kinds: Vec<WriteKind> = calls.iter().map(|call| call.kind).collect();
    assert_eq!(
        kinds,
        [WriteKind::Question, WriteKind::Question, WriteKind::Notice],
        "the attempt, its retry, then the notice"
    );
    assert_eq!(
        calls[0].key, calls[1].key,
        "a retry keeps the idempotency key"
    );
    assert_eq!(
        harness.github.posted(),
        2,
        "the question once, and the notice"
    );
    assert_eq!(
        phase(&harness),
        Some(Phase::Closed(CloseReason::Unanswered))
    );
}

#[test]
fn a_denied_write_fails_its_command_with_the_reason_of_the_check_point() {
    // Arrange: the cap denies the question and its retries.
    let harness = clarifying_harness();
    let reason = "the daily write cap of mechanema/krixis is reached";
    for _ in 0..3 {
        harness.github.deny_next(reason);
    }
    harness.start(writing());

    // Act
    let reports = harness.run_to_rest();

    // Assert: the retries run out, and the notice of the escalation is posted.
    let failures: Vec<_> = reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .collect();
    assert_eq!(failures.len(), 3, "three attempts of the question");
    assert!(
        failures
            .iter()
            .all(|failure| failure.message.contains(reason)),
        "{failures:?}"
    );
    assert_eq!(
        phase(&harness),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    let kinds: Vec<WriteKind> = harness
        .github
        .calls()
        .iter()
        .map(|call| call.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            WriteKind::Question,
            WriteKind::Question,
            WriteKind::Question,
            WriteKind::Notice
        ]
    );
    assert_eq!(harness.github.posted(), 1, "the notice only");
}

#[test]
fn a_run_without_a_repository_or_an_issue_fails_its_writes_clearly() {
    for (missing, expected) in [
        ("repository", "names no repository"),
        ("issue", "names no issue"),
    ] {
        // Arrange
        let harness = clarifying_harness();
        let mut intent = intent();
        if missing == "repository" {
            intent.repository = None;
        } else {
            intent.issue = None;
        }
        harness.start_with(intent, writing());

        // Act
        let reports = harness.run_to_rest();

        // Assert: the question and the notice fail before the GitHub port, and the run stops.
        let failures: Vec<_> = reports
            .iter()
            .flat_map(|report| report.failures.iter())
            .collect();
        assert_eq!(failures.len(), 6, "{missing}: three attempts of each write");
        assert!(
            failures.iter().all(
                |failure| failure.message.contains(expected) && failure.message.contains("#20")
            ),
            "{failures:?}"
        );
        assert!(harness.github.calls().is_empty(), "{missing}");
        assert_eq!(
            phase(&harness),
            Some(Phase::Escalated(EscalationReason::CommandRetries))
        );
        let snapshot = harness.snapshot();
        assert!(snapshot.dispatches.is_empty(), "nothing should wait");
        assert!(snapshot.schedule.is_empty(), "no row should be left");
    }
}

#[test]
fn publishing_pushes_the_final_patch_then_opens_the_pull_request_on_the_base() {
    // Arrange: the workspace starts empty, as in the Container, so the run resolves its base.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.sandbox.empty.set(true);
    harness.start(writing());

    // Act
    let reports = harness.run_to_rest();

    // Assert
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "{reports:?}"
    );
    assert_eq!(phase(&harness), Some(Phase::Delivered));
    let kinds: Vec<WriteKind> = harness
        .github
        .calls()
        .iter()
        .map(|call| call.kind)
        .collect();
    assert_eq!(kinds, [WriteKind::PushToFork, WriteKind::OpenPullRequest]);
    let pushes = harness.github.pushes.borrow();
    let (_, patch, base, _) = &pushes[0];
    let stored = harness
        .artifacts
        .get_bytes("runs/krixis-loop-test/patches/1.patch");
    assert_eq!(patch, &stored, "the push carries the stored final patch");
    assert_eq!(
        base,
        &RunBase {
            branch: "main".to_owned(),
            commit: BASE_COMMIT.to_owned(),
        }
    );
    let pulls = harness.github.pull_requests.borrow();
    let (_, branch, draft, title, body) = &pulls[0];
    assert_eq!((branch.as_str(), *draft), ("main", false));
    assert!(
        title.contains("krixis-loop-test") && title.contains("#14"),
        "{title}"
    );
    assert!(body.contains(BASE_COMMIT), "{body}");
}

#[test]
fn a_push_that_fails_is_retried_with_its_key_and_the_date_it_stored() {
    // Arrange: the first push fails at the check point.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.sandbox.empty.set(true);
    harness
        .github
        .deny_next("the daily write cap of mechanema/krixis is reached");
    harness.start(writing());

    // Act
    let reports = harness.run_to_rest();

    // Assert: the retry keeps the key and the date of the commit, although the clock moved on.
    let failures: Vec<_> = reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .collect();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(phase(&harness), Some(Phase::Delivered));
    let pushes = harness.github.pushes.borrow();
    assert_eq!(pushes.len(), 2, "two attempts");
    assert_eq!(pushes[0].0, pushes[1].0, "one idempotency key");
    let committed_at = harness
        .snapshot()
        .context
        .and_then(|context| context.committed_at)
        .expect("a stored date");
    assert!(committed_at < harness.clock_now(), "the clock moved on");
    assert_eq!(
        harness.github.calls().len(),
        3,
        "two pushes and one pull request"
    );
}

#[test]
fn a_run_whose_workspace_was_never_seeded_fails_its_push_clearly() {
    // Arrange: a host that seeded its workspace, with GitHub writes on: no base is resolved.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(writing());

    // Act
    let reports = harness.run_to_rest();

    // Assert: the push fails before any GitHub call, until its retries run out, and the notice
    // of the escalation is posted.
    let failures: Vec<_> = reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .collect();
    assert_eq!(
        failures.len(),
        3,
        "three attempts of the push: {failures:?}"
    );
    assert!(
        failures
            .iter()
            .all(|failure| failure.message.contains("the run has no base")),
        "{failures:?}"
    );
    assert_eq!(
        phase(&harness),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    let calls = harness.github.calls();
    assert_eq!(calls.len(), 1, "the notice only: {calls:?}");
    assert_eq!(calls[0].kind, WriteKind::Notice);
}

#[test]
fn with_github_writes_off_the_question_is_stored_and_the_run_closes() {
    // Arrange
    let harness = clarifying_harness();
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert_eq!(
        phase(&harness),
        Some(Phase::Closed(CloseReason::QuestionStored))
    );
    let question = harness
        .artifacts
        .json("runs/krixis-loop-test/questions/1.json");
    assert_eq!(question["decision"], 1);
    assert!(harness.github.calls().is_empty(), "no GitHub write");
}
