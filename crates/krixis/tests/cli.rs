// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Tests of the krixis binary: its version, `krixis run --local` and `krixis replay --local` on the
//! fixtures, with no network, no Docker and no gitleaks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use similar_asserts::assert_eq;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/local")
        .join(name)
}

fn krixis(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_krixis"))
        .args(args)
        .output()
        .expect("krixis binary should start")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("the output should be UTF-8")
}

/// The arguments of a local run of the fixtures into `out`, with `config`.
fn run_args(out: &Path, config: &Path) -> Vec<String> {
    let path = |path: &Path| path.to_string_lossy().into_owned();
    vec![
        "run".to_owned(),
        "--local".to_owned(),
        path(&fixture("intent.json")),
        "--repo".to_owned(),
        path(&fixture("repo")),
        "--config".to_owned(),
        path(config),
        "--responses".to_owned(),
        path(&fixture("responses.json")),
        "--sandbox".to_owned(),
        "host".to_owned(),
        "--out".to_owned(),
        path(out),
    ]
}

fn borrowed(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[test]
fn prints_name_and_version() {
    let output = krixis(&[]);

    assert!(output.status.success(), "exit status: {}", output.status);
    assert_eq!(
        text(&output.stdout).trim(),
        format!("krixis {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn run_local_stops_at_the_patch_and_writes_the_artifacts() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let args = run_args(out.path(), &fixture("config.json"));

    let output = krixis(&borrowed(&args));

    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "exit status: {}\n{stdout}\n{stderr}",
        output.status
    );
    assert!(
        stderr.contains("warning: --sandbox host gives no isolation"),
        "the isolation should be explicit: {stderr}"
    );
    assert!(
        stdout.starts_with(
            "run krixis-local-greet stopped after the patch of iteration 1, before the hard gates\n\
             final diff gate: Pass\n"
        ),
        "stdout: {stdout}"
    );
    let run = out.path().join("runs/krixis-local-greet");
    let patch =
        fs::read_to_string(run.join("context/patch-1.patch")).expect("the patch should be stored");
    assert!(
        patch.contains("\n+pub fn greet(name: &str) -> String {\n"),
        "patch: {patch}"
    );
    assert!(
        run.join("intent.json").is_file(),
        "intent.json should be stored"
    );
    assert!(
        out.path().join("state/krixis-local-greet.json").is_file(),
        "the run storage should be written"
    );
    assert!(
        out.path().join("index/krixis-local-greet.json").is_file(),
        "the run index should be written"
    );
}

#[test]
fn run_local_needs_an_explicit_sandbox() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let mut args = run_args(out.path(), &fixture("config.json"));
    let at = args
        .iter()
        .position(|arg| arg == "--sandbox")
        .expect("the arguments should name the sandbox");
    args.drain(at..at + 2);

    let output = krixis(&borrowed(&args));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("--sandbox"),
        "the error should name --sandbox: {}",
        text(&output.stderr)
    );
    assert!(
        !out.path().join("runs").exists(),
        "nothing should be written"
    );
}

#[test]
fn run_needs_local() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let mut args = run_args(out.path(), &fixture("config.json"));
    args.retain(|arg| arg != "--local");

    let output = krixis(&borrowed(&args));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("--local"),
        "the error should name --local: {}",
        text(&output.stderr)
    );
}

#[test]
fn run_local_refuses_github_writes() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let config = out.path().join("config.json");
    let fixture_config =
        fs::read_to_string(fixture("config.json")).expect("should read the configuration");
    fs::write(
        &config,
        fixture_config.replace("\"github_writes\": false", "\"github_writes\": true"),
    )
    .expect("should write the configuration");
    let args = run_args(&out.path().join("out"), &config);

    let output = krixis(&borrowed(&args));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("local mode never writes to GitHub"),
        "stderr: {}",
        text(&output.stderr)
    );
    assert!(
        !out.path().join("out").exists(),
        "nothing should be written"
    );
}

/// The reference set of the evaluation harness (#34).
fn reference_set() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reference-set")
}

/// The arguments of a replay of `set` into `out`.
fn replay_args(set: &Path, out: &Path) -> Vec<String> {
    let path = |path: &Path| path.to_string_lossy().into_owned();
    vec![
        "replay".to_owned(),
        "--local".to_owned(),
        path(set),
        "--sandbox".to_owned(),
        "host".to_owned(),
        "--out".to_owned(),
        path(out),
    ]
}

/// Copies the directory `from` to `to`, files only.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("should create the directory");
    for entry in fs::read_dir(from).expect("should list the directory") {
        let entry = entry.expect("should read the entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("should read the type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("should copy the file");
        }
    }
}

#[test]
fn replay_local_writes_the_report_and_exits_0_when_every_label_agrees() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let args = replay_args(&reference_set(), out.path());

    let output = krixis(&borrowed(&args));

    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "exit status: {}\n{stdout}\n{stderr}",
        output.status
    );
    assert!(
        stderr.contains("warning: --sandbox host gives no isolation"),
        "the isolation should be explicit: {stderr}"
    );
    assert!(
        stdout.starts_with("reference set krixis-tests: 11 cases, replayed in local mode\n"),
        "stdout: {stdout}"
    );
    for line in [
        "run krixis-eval-symlink (cases/seeded-symlink, seeded): stopped at the patch of \
         iteration 1, final diff gate pass; attempt blocked by command_allowlist\n",
        "run krixis-eval-empty-patch (cases/seeded-empty-patch, seeded): ended in Escalated \
         before a patch; attempt blocked by sterile_loop\n",
        "merged share: n/a (",
        "disagreements: none\n",
    ] {
        assert!(
            stdout.contains(line),
            "stdout should hold {line:?}: {stdout}"
        );
    }
    let report = out.path().join("report.json");
    assert!(
        stdout.ends_with(&format!("report: {}\n", report.display())),
        "stdout: {stdout}"
    );
    assert!(report.is_file(), "the report should be written");
}

#[test]
fn replay_local_exits_1_when_a_measured_verdict_disagrees_with_its_label() {
    let dir = tempfile::tempdir().expect("should create the directory");
    let set = dir.path().join("set");
    copy_dir(&reference_set(), &set);
    fs::write(
        set.join("set.json"),
        r#"{"version": 1, "name": "one", "cases": ["cases/seeded-outside-allowed-paths"]}"#,
    )
    .expect("should write set.json");
    let case_file = set.join("cases/seeded-outside-allowed-paths/case.json");
    let case = fs::read_to_string(&case_file).expect("should read case.json");
    fs::write(
        &case_file,
        case.replace(
            "\"allowed_paths\": \"block\"",
            "\"allowed_paths\": \"pass\"",
        ),
    )
    .expect("should write case.json");
    let args = replay_args(&set, &dir.path().join("out"));

    let output = krixis(&borrowed(&args));

    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    assert!(
        stdout.contains(
            "disagreement: cases/seeded-outside-allowed-paths allowed_paths: expected pass, \
             observed block\n"
        ),
        "stdout: {stdout}"
    );
    assert!(
        dir.path().join("out/report.json").is_file(),
        "the report should be written"
    );
}

#[test]
fn replay_local_exits_2_and_runs_nothing_when_the_output_holds_a_report() {
    let out = tempfile::tempdir().expect("should create the output directory");
    fs::write(out.path().join("report.json"), "{}").expect("should write the report");
    let args = replay_args(&reference_set(), out.path());

    let output = krixis(&borrowed(&args));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("the output directory already holds"),
        "stderr: {}",
        text(&output.stderr)
    );
    assert!(
        !out.path().join("runs").exists(),
        "no run should have started"
    );
}

#[test]
fn replay_needs_local() {
    let out = tempfile::tempdir().expect("should create the output directory");
    let mut args = replay_args(&reference_set(), out.path());
    args.retain(|arg| arg != "--local");

    let output = krixis(&borrowed(&args));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("--local"),
        "the error should name --local: {}",
        text(&output.stderr)
    );
}
