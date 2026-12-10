// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The gate file of the managed repository (issue #88): read once at the commit of the base, after
//! the seed; its commands, checked against the command allowlist, replace those of the settings; no
//! file leaves the settings; an invalid file fails the run; a patch never changes the gates of its
//! own run.

use krixis_agent::ReplayClient;
use krixis_core::id::Login;
use krixis_core::run::{EscalationReason, Limits, Phase};
use krixis_core::units::Timestamp;
use krixis_decider::MockDecider;
use serde_json::json;
use similar_asserts::assert_eq;

use super::harness::{BASE_COMMIT, Harness, confident_decider, config, happy_replies, intent};
use crate::hard_gates::{GateCommands, HARD_GATES_PATH};
use crate::intent::IntentOverride;
use crate::settings::HardGateCommands;
use crate::store::{Commit, RunStore as _};

/// The commands of the settings of the harness, as the sandbox records them.
const SETTINGS_COMMANDS: [&str; 3] = [
    "cargo fmt --all -- --check",
    "cargo clippy -- -D warnings",
    "cargo test",
];

/// The commands of [`gate_file`], as the sandbox records them.
const FILE_COMMANDS: [&str; 3] = [
    "cargo fmt --all -- --check",
    "cargo clippy --locked --all-targets",
    "cargo test --locked",
];

/// A gate file of version 1, with `lint` as the command of the lint gate.
fn gate_file(lint: &[&str]) -> Vec<u8> {
    json!({
        "version": 1,
        "format": ["cargo", "fmt", "--all", "--", "--check"],
        "lint": lint,
        "tests": ["cargo", "test", "--locked"],
    })
    .to_string()
    .into_bytes()
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// A run whose sandbox starts empty, as the Container of the run does, and whose repository holds
/// `file` as its gate file.
fn harness_with(file: Option<Vec<u8>>) -> Harness<ReplayClient, MockDecider> {
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.sandbox.empty.set(true);
    *harness.github.hard_gate_file.borrow_mut() = file;
    harness
}

/// The argv of each command that the sandbox ran, without its job id.
fn commands(harness: &Harness<ReplayClient, MockDecider>) -> Vec<String> {
    harness
        .sandbox
        .calls_of("exec ")
        .iter()
        .filter_map(|call| call.splitn(3, ' ').nth(2).map(str::to_owned))
        .collect()
}

/// The reads of the gate file.
fn gate_reads(harness: &Harness<ReplayClient, MockDecider>) -> Vec<String> {
    harness
        .github
        .reads
        .borrow()
        .iter()
        .filter(|read| read.starts_with("hard-gates"))
        .cloned()
        .collect()
}

#[test]
fn the_commands_of_a_valid_gate_file_replace_those_of_the_settings() {
    // Arrange
    let harness = harness_with(Some(gate_file(&[
        "cargo",
        "clippy",
        "--locked",
        "--all-targets",
    ])));
    harness.start(config());

    // Act
    let reports = harness.run_to_rest();

    // Assert
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "{reports:?}"
    );
    assert_eq!(commands(&harness), FILE_COMMANDS);
    assert_eq!(
        gate_reads(&harness),
        [format!("hard-gates {BASE_COMMIT}")],
        "the file is read once, at the commit of the base"
    );
    let context = harness.snapshot().context.expect("a context");
    assert_eq!(
        context.hard_gates,
        Some(GateCommands::Repository(HardGateCommands {
            format: Some(argv(&["cargo", "fmt", "--all", "--", "--check"])),
            lint: Some(argv(&["cargo", "clippy", "--locked", "--all-targets"])),
            tests: Some(argv(&["cargo", "test", "--locked"])),
        }))
    );
    assert_eq!(
        harness.snapshot().run.map(|run| run.phase()),
        Some(Phase::Delivered)
    );
}

#[test]
fn a_repository_without_a_gate_file_runs_the_commands_of_the_settings() {
    // Arrange
    let harness = harness_with(None);
    harness.start(config());

    // Act
    let reports = harness.run_to_rest();

    // Assert
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "{reports:?}"
    );
    assert_eq!(commands(&harness), SETTINGS_COMMANDS);
    assert_eq!(gate_reads(&harness).len(), 1);
    assert_eq!(
        harness
            .snapshot()
            .context
            .and_then(|context| context.hard_gates),
        Some(GateCommands::Settings)
    );
}

#[test]
fn a_host_that_seeds_its_workspace_reads_no_gate_file() {
    // Arrange: the workspace of the host is as the local runner leaves it.
    let harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    *harness.github.hard_gate_file.borrow_mut() = Some(gate_file(&["cargo", "clippy"]));
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert!(harness.github.reads.borrow().is_empty(), "no GitHub read");
    assert_eq!(commands(&harness), SETTINGS_COMMANDS);
    assert_eq!(
        harness
            .snapshot()
            .context
            .and_then(|context| context.hard_gates),
        None
    );
}

/// Runs `file` as the gate file, and returns the failures of the run, which must escalate before
/// any hard gate runs.
fn failures_of_an_invalid_file(file: Vec<u8>) -> Vec<String> {
    // Arrange
    let harness = harness_with(Some(file));
    harness.start(config());

    // Act
    let reports = harness.run_to_rest();

    // Assert: every attempt fails before the baseline, and no command of a gate ever runs.
    assert_eq!(
        harness.snapshot().run.map(|run| run.phase()),
        Some(Phase::Escalated(EscalationReason::CommandRetries))
    );
    assert!(commands(&harness).is_empty(), "{:?}", commands(&harness));
    assert!(harness.sandbox.calls_of("baseline").is_empty());
    let context = harness.snapshot().context.expect("a context");
    assert_eq!(context.hard_gates, None, "nothing is stored");
    assert_eq!(
        gate_reads(&harness).len(),
        3,
        "each retry reads the file again"
    );
    reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .map(|failure| failure.message.clone())
        .collect()
}

#[test]
fn an_invalid_gate_file_fails_the_run_with_its_reason() {
    let failures = failures_of_an_invalid_file(b"{\"version\": 1, \"format\": [".to_vec());

    assert_eq!(failures.len(), 3, "{failures:?}");
    for failure in &failures {
        assert!(
            failure.starts_with(&format!(
                "{HARD_GATES_PATH} of mechanema/krixis at commit {BASE_COMMIT} is invalid: \
                 truncated JSON"
            )),
            "{failure}"
        );
        assert!(failure.ends_with("(issue #88)"), "{failure}");
    }
}

#[test]
fn a_gate_file_that_names_the_secret_scan_fails_the_run() {
    let mut file: serde_json::Value =
        serde_json::from_slice(&gate_file(&["cargo", "clippy"])).expect("valid JSON");
    file["secret_scan"] = json!(["gitleaks", "detect", "--no-git"]);

    let failures = failures_of_an_invalid_file(file.to_string().into_bytes());

    assert!(
        failures.iter().all(
            |failure| failure.contains("is invalid: JSON of another shape")
                && !failure.contains("gitleaks")
        ),
        "{failures:?}"
    );
}

#[test]
fn a_gate_file_with_a_command_that_the_allowlist_denies_fails_the_run() {
    let failures =
        failures_of_an_invalid_file(gate_file(&["cargo", "clippy", "--", "-D", "warnings"]));

    assert!(
        failures.iter().all(|failure| failure.contains(
            "the command of the Lint hard gate is refused: `cargo clippy` denies argument \"--\""
        )),
        "{failures:?}"
    );
}

#[test]
fn a_command_of_the_stored_gate_file_is_checked_again_before_it_runs() {
    // Arrange: a stored context that holds a command the allowlist denies, as a stored row
    // changed outside the loop would.
    let harness = harness_with(None);
    harness.start(config());
    let mut snapshot = harness.snapshot();
    let mut context = snapshot.context.take().expect("a context");
    context.hard_gates = Some(GateCommands::Repository(HardGateCommands {
        format: Some(argv(&["sh", "-c", "cargo fmt --check"])),
        lint: Some(argv(&["cargo", "clippy"])),
        tests: Some(argv(&["cargo", "test"])),
    }));
    harness
        .store
        .commit(&Commit {
            context: Some(context),
            ..Commit::default()
        })
        .expect("the context should be stored");

    // Act
    let reports = harness.run_to_rest();

    // Assert
    let failures: Vec<String> = reports
        .iter()
        .flat_map(|report| report.failures.iter())
        .map(|failure| failure.message.clone())
        .collect();
    assert!(
        !failures.is_empty()
            && failures.iter().all(|failure| failure.starts_with(&format!(
                "{HARD_GATES_PATH}: the command of the Format hard gate is refused"
            ))),
        "{failures:?}"
    );
    assert!(
        commands(&harness)
            .iter()
            .all(|command| !command.starts_with("sh ")),
        "the denied command never runs: {:?}",
        commands(&harness)
    );
}

#[test]
fn a_patch_that_changes_the_gate_file_never_passes_the_final_diff_gate() {
    // Arrange: a command of the workspace rewrote the gate file, which no tool call check saw, and
    // the intent allows the path; no remediation round.
    let harness = harness_with(Some(gate_file(&["cargo", "clippy", "--locked"])));
    harness.sandbox.files.borrow_mut().insert(
        HARD_GATES_PATH.to_owned(),
        String::from_utf8(gate_file(&["cargo", "check"])).expect("UTF-8"),
    );
    let mut intent = intent();
    intent.allowed_paths.push(HARD_GATES_PATH.to_owned());
    let mut config = config();
    config.limits = Limits {
        remediation_rounds: 0,
        ..config.limits
    };

    // Act
    harness.start_with(intent, config);
    harness.run_to_rest();

    // Assert: the built-in forbidden path fails the patch, and the gates of the run ran the
    // commands of the base commit.
    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.run.map(|run| run.phase()),
        Some(Phase::Escalated(EscalationReason::RemediationRounds))
    );
    let context = snapshot.context.expect("a context");
    assert!(
        context
            .findings
            .iter()
            .any(|finding| finding.text.contains(HARD_GATES_PATH)),
        "{:?}",
        context.findings
    );
    assert_eq!(
        commands(&harness),
        [
            "cargo fmt --all -- --check",
            "cargo clippy --locked",
            "cargo test --locked"
        ]
    );
}

#[test]
fn a_run_that_changes_the_gate_file_still_runs_the_commands_of_the_base_commit() {
    // Arrange: a maintainer lifted the entry of the gate file for this run, so the patch that
    // rewrites it passes the final diff gate.
    let harness = harness_with(Some(gate_file(&[
        "cargo",
        "clippy",
        "--locked",
        "--all-targets",
    ])));
    harness.sandbox.files.borrow_mut().insert(
        HARD_GATES_PATH.to_owned(),
        String::from_utf8(gate_file(&["cargo", "check"])).expect("UTF-8"),
    );
    let mut intent = intent();
    intent.allowed_paths.push(HARD_GATES_PATH.to_owned());
    intent.overrides.push(IntentOverride {
        entry: HARD_GATES_PATH.to_owned(),
        path: HARD_GATES_PATH.to_owned(),
        maintainer: Login::new("maintainer"),
        at: Timestamp(1),
    });

    // Act
    harness.start_with(intent, config());
    let reports = harness.run_to_rest();

    // Assert: the patch rewrote the gate file, and the gates ran the commands of the base commit,
    // not those of the patch.
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "{reports:?}"
    );
    let patch = harness
        .artifacts
        .objects
        .borrow()
        .get("runs/krixis-loop-test/context/patch-1.patch")
        .cloned()
        .expect("the patch of the iteration should be stored");
    assert!(
        String::from_utf8_lossy(&patch).contains(HARD_GATES_PATH),
        "the patch should change the gate file"
    );
    assert_eq!(commands(&harness), FILE_COMMANDS);
    assert_eq!(
        harness.snapshot().run.map(|run| run.phase()),
        Some(Phase::Delivered)
    );
}
