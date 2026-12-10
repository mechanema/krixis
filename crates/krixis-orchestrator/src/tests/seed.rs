// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The seed of the workspace (issue #7): a sandbox whose workspace starts empty gets the tarball of
//! the target commit before the baseline; the base is resolved once and kept; the baseline must
//! come from the boot that seeded; and the loop caps the tarball it streams.

use krixis_agent::ReplayClient;
use krixis_core::run::{EscalationReason, Phase};
use krixis_decider::MockDecider;
use similar_asserts::assert_eq;

use super::harness::{BASE_COMMIT, Harness, confident_decider, config, happy_replies, intent};
use crate::github::RunBase;
use crate::intent::IntentBase;

/// A run whose sandbox starts empty, as the Container of the run does.
fn empty_harness() -> Harness<ReplayClient, MockDecider> {
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.sandbox.empty.set(true);
    harness
}

/// The position of the first call of the sandbox that starts with `prefix`.
fn position(harness: &Harness<ReplayClient, MockDecider>, prefix: &str) -> usize {
    harness
        .sandbox
        .calls
        .borrow()
        .iter()
        .position(|call| call.starts_with(prefix))
        .unwrap_or_else(|| panic!("no call starts with {prefix}"))
}

#[test]
fn the_workspace_is_seeded_from_the_target_commit_before_the_baseline() {
    // Arrange
    let harness = empty_harness();
    harness.start(config());

    // Act
    let reports = harness.run_to_rest();

    // Assert
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "{reports:?}"
    );
    assert_eq!(
        harness.github.reads.borrow().as_slice(),
        [
            "resolve - -".to_owned(),
            format!("archive {BASE_COMMIT}"),
            format!("hard-gates {BASE_COMMIT}")
        ],
        "the gate file is read at the base commit, once its archive is downloaded"
    );
    assert_eq!(
        harness.sandbox.seeded.borrow().as_slice(),
        [(BASE_COMMIT.to_owned(), b"gzip tarball".to_vec())]
    );
    assert!(position(&harness, "seed ") < position(&harness, "baseline"));
    assert_eq!(
        harness.sandbox.calls_of("baseline").len(),
        1,
        "one seed and one baseline per run"
    );
    let context = harness.snapshot().context.expect("a context");
    assert_eq!(
        context.base,
        Some(RunBase {
            branch: "main".to_owned(),
            commit: BASE_COMMIT.to_owned(),
        })
    );
    assert!(matches!(
        harness.snapshot().run.map(|run| run.phase()),
        Some(Phase::Delivered)
    ));
}

#[test]
fn the_base_of_the_intent_is_taken_as_it_is() {
    let harness = empty_harness();
    let commit = "89abcdef0123456789abcdef0123456789abcdef";
    let mut intent = intent();
    intent.base = Some(IntentBase {
        branch: Some("release-1".to_owned()),
        commit: Some(commit.to_owned()),
    });
    harness.start_with(intent, config());

    harness.run_to_rest();

    assert_eq!(
        harness.github.reads.borrow().as_slice(),
        [
            format!("resolve release-1 {commit}"),
            format!("archive {commit}"),
            format!("hard-gates {commit}")
        ]
    );
    assert_eq!(harness.sandbox.seeded.borrow()[0].0, commit);
}

#[test]
fn a_baseline_from_another_boot_fails_and_the_base_is_resolved_once_across_retries() {
    // Arrange: the agent that seeded is not the one that records the baseline.
    let harness = empty_harness();
    *harness.sandbox.seed_boot.borrow_mut() = Some("boot-0".to_owned());
    harness.start(config());

    // Act
    let reports = harness.run_to_rest();

    // Assert: every attempt fails, the run escalates, and the base was resolved once.
    let failures: Vec<_> = reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .collect();
    assert_eq!(failures.len(), 3, "{failures:?}");
    assert!(
        failures
            .iter()
            .all(|failure| failure.message.contains("restarted between the seed")),
        "{failures:?}"
    );
    let reads = harness.github.reads.borrow();
    assert_eq!(
        reads
            .iter()
            .filter(|read| read.starts_with("resolve"))
            .count(),
        1,
        "{reads:?}"
    );
    assert_eq!(
        reads
            .iter()
            .filter(|read| read.starts_with("archive"))
            .count(),
        3
    );
    assert_eq!(
        harness.snapshot().run.map(|run| run.phase()),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    assert!(
        harness
            .snapshot()
            .context
            .is_some_and(|context| context.baseline.is_none()),
        "no baseline from another boot"
    );
}

#[test]
fn a_tarball_above_the_cap_of_the_loop_fails_the_seed() {
    let mut harness = empty_harness();
    harness.settings.sandbox.archive_max_bytes = 5;
    harness.start(config());

    let report = harness.wake();
    let reports = harness.run_to_rest();

    let message = report
        .failures
        .iter()
        .chain(reports.iter().flat_map(|report| report.failures.iter()))
        .map(|failure| failure.message.clone())
        .next()
        .expect("a failure");
    assert!(
        message.starts_with("cannot seed the workspace") && message.contains("larger than 5 bytes"),
        "{message}"
    );
    assert!(harness.sandbox.calls_of("baseline").is_empty());
}

#[test]
fn a_host_that_seeded_its_workspace_reads_nothing_from_github() {
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.start(config());

    harness.run_to_rest();

    assert!(harness.github.reads.borrow().is_empty());
    assert!(harness.sandbox.calls_of("seed").is_empty());
    assert_eq!(harness.sandbox.calls_of("baseline").len(), 1);
}
