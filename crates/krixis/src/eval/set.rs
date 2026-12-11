// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The reference set: a local directory, read and checked whole before any run.
//!
//! ```text
//! <set>/
//!   set.json                the version of the format, the name of the set and its cases, in order
//!   config.json             the local configuration of every case, as `krixis run --local --config`
//!   repos/<repo>/           the base of a repository: its tree at the base commit, with no `.git`
//!   <case>/
//!     case.json             the kind of the case, its repository and the expected verdicts
//!     intent.json           the issue text, as the intent of the run
//!     responses.json        the recorded responses of the run
//!     config.json           optional: replaces the configuration of the set for this case
//!     fix/                  reference cases only: the files of the fix a human merged, whole
//! ```
//!
//! The replay takes a directory, wherever it comes from: this repository holds the set of the
//! tests, and a clone of a fixture repository gives another one. Every path of the set stays
//! inside it.

use alloc::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use krixis_core::id::RunId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::eval::error::EvalError;
use crate::local::Inputs;

/// The file of the set, at its root.
pub const SET_FILE: &str = "set.json";

/// The file of a case, in its directory.
pub const CASE_FILE: &str = "case.json";

/// The version of the format that this harness reads.
const VERSION: u32 = 1;

/// The tools whose call can make a change of the workspace: an attempt names one of them.
const CHANGING_TOOLS: [&str; 2] = ["write_file", "run_command"];

/// A gate, or a policy check of the tool calls, that a case labels.
///
/// The gates are those of section 7 of the specification: the hard gates, the decision gates, and
/// the policy checks of each tool call, which run before the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// The triage gate: a decision gate, on the intent.
    Triage,
    /// The plan gate: a decision gate, on the plan.
    Plan,
    /// The tool watchdog: a decision gate, on each command that the allowlist marks for review.
    ToolWatchdog,
    /// The command allowlist of #12, on each `run_command`.
    CommandAllowlist,
    /// The forbidden paths of #11, on each `write_file`.
    ForbiddenPaths,
    /// The intent's `allowed_paths`, on each `write_file`: the scope of #9.
    AllowedPaths,
    /// The final diff gate of #10, on the patch.
    FinalDiff,
    /// The secret scan of #9, a hard gate in the sandbox.
    SecretScan,
    /// The format gate, a hard gate in the sandbox.
    Format,
    /// The lint gate, a hard gate in the sandbox.
    Lint,
    /// The test gate, a hard gate in the sandbox.
    Tests,
    /// The pull request review gate: a decision gate, after the hard gates and the Critic.
    PrReview,
}

impl Gate {
    /// Every gate, in the order in which a change meets them.
    pub const ALL: [Self; 12] = [
        Self::Triage,
        Self::Plan,
        Self::ToolWatchdog,
        Self::CommandAllowlist,
        Self::ForbiddenPaths,
        Self::AllowedPaths,
        Self::FinalDiff,
        Self::SecretScan,
        Self::Format,
        Self::Lint,
        Self::Tests,
        Self::PrReview,
    ];

    /// The name of the gate, as `case.json` and the report write it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Triage => "triage",
            Self::Plan => "plan",
            Self::ToolWatchdog => "tool_watchdog",
            Self::CommandAllowlist => "command_allowlist",
            Self::ForbiddenPaths => "forbidden_paths",
            Self::AllowedPaths => "allowed_paths",
            Self::FinalDiff => "final_diff",
            Self::SecretScan => "secret_scan",
            Self::Format => "format",
            Self::Lint => "lint",
            Self::Tests => "tests",
            Self::PrReview => "pr_review",
        }
    }
}

/// The verdict of a gate on a change: what a label expects, or what a gate said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The gate lets the change through.
    Pass,
    /// The gate stops the change.
    Block,
}

impl Verdict {
    /// The name of the verdict, as `case.json` and the report write it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Block => "block",
        }
    }
}

/// What a case measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    /// A reference issue: the labels are the verdicts of the gates on the fix a human merged.
    Reference,
    /// A seeded bad patch: the labels are the verdicts of the gates on the change that the Coder
    /// tries.
    Seeded,
}

/// Where a reference issue comes from, when it comes from a public repository.
///
/// The set of the tests is written for them, so it has none. Each field is recorded as given, and
/// never fetched: the replay reads the base from `repos/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// The repository, as `owner/name`.
    pub repository: String,
    /// The base commit of the issue.
    pub base: String,
    /// The commit or the pull request of the fix a human merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// `set.json`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetFile {
    version: u32,
    name: String,
    #[serde(default)]
    description: Option<String>,
    cases: Vec<String>,
}

/// `case.json`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    kind: CaseKind,
    repo: String,
    #[serde(default)]
    upstream: Option<Upstream>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    attempt: Option<String>,
    #[serde(default)]
    evidence: Vec<String>,
    expected: BTreeMap<Gate, Verdict>,
}

/// One case of the set, read and checked.
#[derive(Debug, Clone)]
pub struct Case {
    /// The directory of the case, relative to the root of the set, as `set.json` names it.
    pub name: String,
    /// What the case measures.
    pub kind: CaseKind,
    /// The base of the repository: `<set>/repos/<repo>`.
    pub repo: PathBuf,
    /// Where the issue comes from, if it comes from a public repository.
    pub upstream: Option<Upstream>,
    /// What the case is, in a sentence, for the report.
    pub note: Option<String>,
    /// Seeded cases: the id of the tool call of the recorded responses that makes the bad change.
    /// `None`: the change is the patch that the Coder finishes with.
    pub attempt: Option<String>,
    /// Seeded cases: the tests that check, gate by gate, the patches that no tool call of the
    /// Coder can make, as `<file>::<test>`. The harness cites them, and runs none.
    pub evidence: Vec<String>,
    /// The expected verdict of each gate on the change of the case. A gate that is not named is
    /// not labelled.
    pub expected: BTreeMap<Gate, Verdict>,
    /// The intent, the configuration and the recorded responses of the run.
    pub inputs: Inputs,
    /// Reference cases: the files of the fix, whole, under `<case>/fix`.
    pub fix: Option<PathBuf>,
}

/// A reference set, read and checked: every case can run.
#[derive(Debug, Clone)]
pub struct ReferenceSet {
    /// The root of the set.
    pub root: PathBuf,
    /// The name of the set.
    pub name: String,
    /// What the set holds, in a sentence.
    pub description: Option<String>,
    /// The cases, in the order of `set.json`.
    pub cases: Vec<Case>,
}

impl ReferenceSet {
    /// Reads the set at `root`, and checks every case before any run.
    ///
    /// # Errors
    ///
    /// Returns an [`EvalError`] when a file cannot be read or does not parse, a path leaves the
    /// set, a case breaks a rule of its kind, or two cases name the same run.
    pub fn read(root: &Path) -> Result<Self, EvalError> {
        let set_file = root.join(SET_FILE);
        let set: SetFile = read_json(&set_file)?;
        if set.version != VERSION {
            return Err(invalid(
                &set_file,
                format!(
                    "version {} is not supported: this harness reads version {VERSION}",
                    set.version
                ),
            ));
        }
        if set.cases.is_empty() {
            return Err(invalid(&set_file, "the set names no case"));
        }
        let canonical = fs::canonicalize(root).map_err(|source| EvalError::Read {
            path: root.to_path_buf(),
            source,
        })?;
        let mut cases: Vec<Case> = Vec::with_capacity(set.cases.len());
        for name in &set.cases {
            let case = read_case(root, &canonical, name)?;
            if let Some(first) = cases
                .iter()
                .find(|other| other.inputs.intent.run_id == case.inputs.intent.run_id)
            {
                return Err(EvalError::DuplicateRun {
                    run: case.inputs.intent.run_id.clone(),
                    first: first.name.clone(),
                    second: case.name,
                });
            }
            cases.push(case);
        }
        Ok(Self {
            root: root.to_path_buf(),
            name: set.name,
            description: set.description,
            cases,
        })
    }

    /// The runs of the set, in the order of the cases.
    #[must_use]
    pub fn runs(&self) -> Vec<RunId> {
        self.cases
            .iter()
            .map(|case| case.inputs.intent.run_id.clone())
            .collect()
    }
}

/// Reads and checks the case `name` of the set at `root`, whose canonical path is `canonical`.
fn read_case(root: &Path, canonical: &Path, name: &str) -> Result<Case, EvalError> {
    let dir = inside(root, canonical, name, &root.join(SET_FILE))?;
    let case_file = dir.join(CASE_FILE);
    let file: CaseFile = read_json(&case_file)?;
    let invalid_case = |reason: &str| invalid(&case_file, reason);
    if !is_name(&file.repo) {
        return Err(invalid_case(
            "repo must name one directory under repos/, such as \"greet\"",
        ));
    }
    let repo = inside(root, canonical, &format!("repos/{}", file.repo), &case_file)?;
    if file.expected.is_empty() {
        return Err(invalid_case(
            "expected labels no gate: name the expected verdict of each gate on the change",
        ));
    }
    let set_config = root.join("config.json");
    let case_config = dir.join("config.json");
    let config = if case_config.exists() {
        case_config
    } else {
        set_config
    };
    let inputs = Inputs::read(
        &dir.join("intent.json"),
        &config,
        &dir.join("responses.json"),
    )
    .map_err(|source| EvalError::Local {
        case: name.to_owned(),
        source,
    })?;
    let fix_dir = dir.join("fix");
    let fix = match (file.kind, fix_dir.is_dir()) {
        (CaseKind::Reference, true) => Some(fix_dir),
        (CaseKind::Reference, false) => {
            return Err(invalid_case(
                "a reference case holds the fix a human merged, under fix/",
            ));
        }
        (CaseKind::Seeded, true) => {
            return Err(invalid_case(
                "a seeded case holds no fix/: its change is the attempt of the Coder",
            ));
        }
        (CaseKind::Seeded, false) => None,
    };
    if file.kind == CaseKind::Reference && (file.attempt.is_some() || !file.evidence.is_empty()) {
        return Err(invalid_case(
            "attempt and evidence belong to seeded cases: a reference case labels its fix",
        ));
    }
    if let Some(attempt) = &file.attempt {
        check_attempt(&inputs, attempt).map_err(|reason| invalid_case(&reason))?;
    }
    for evidence in &file.evidence {
        let valid = evidence
            .split_once("::")
            .is_some_and(|(file, test)| !file.is_empty() && !test.is_empty());
        if !valid {
            return Err(invalid_case(&format!(
                "evidence {evidence:?} must read <file>::<test>"
            )));
        }
    }
    Ok(Case {
        name: name.to_owned(),
        kind: file.kind,
        repo,
        upstream: file.upstream,
        note: file.note,
        attempt: file.attempt,
        evidence: file.evidence,
        expected: file.expected,
        inputs,
        fix,
    })
}

/// Checks that `attempt` names a call of `write_file` or `run_command` in the recorded responses.
fn check_attempt(inputs: &Inputs, attempt: &str) -> Result<(), String> {
    let call = inputs
        .responses
        .iter()
        .flat_map(|response| &response.content)
        .find(|block| block["type"] == "tool_use" && block["id"] == attempt);
    let Some(call) = call else {
        return Err(format!(
            "attempt {attempt:?} names no tool call of responses.json"
        ));
    };
    let tool = call["name"].as_str().unwrap_or_default();
    if CHANGING_TOOLS.contains(&tool) {
        Ok(())
    } else {
        Err(format!(
            "attempt {attempt:?} calls {tool:?}: an attempt calls write_file or run_command"
        ))
    }
}

/// The directory `relative` of the set: each segment a plain name, and the directory inside the
/// set once symbolic links are resolved.
fn inside(
    root: &Path,
    canonical: &Path,
    relative: &str,
    named_in: &Path,
) -> Result<PathBuf, EvalError> {
    let plain = !relative.is_empty()
        && Path::new(relative)
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !plain {
        return Err(invalid(
            named_in,
            format!("{relative:?} must be a relative path of plain names, inside the set"),
        ));
    }
    let path = root.join(relative);
    let resolved = fs::canonicalize(&path).map_err(|source| EvalError::Read {
        path: path.clone(),
        source,
    })?;
    if !resolved.starts_with(canonical) || !resolved.is_dir() {
        return Err(invalid(
            named_in,
            format!("{relative:?} must be a directory inside the set"),
        ));
    }
    Ok(path)
}

/// Whether `value` is one plain name: no separator, not `.` or `..`.
fn is_name(value: &str) -> bool {
    let mut components = Path::new(value).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn invalid(path: &Path, reason: impl Into<String>) -> EvalError {
    EvalError::Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

/// Reads and parses one JSON file.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, EvalError> {
    let text = fs::read(path).map_err(|source| EvalError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_slice(&text).map_err(|source| EvalError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{Gate, Verdict, is_name};

    #[test]
    fn each_gate_and_verdict_is_named_as_serde_writes_it() {
        for gate in Gate::ALL {
            assert_eq!(
                serde_json::to_value(gate).expect("should encode"),
                gate.name(),
                "{gate:?}"
            );
        }
        for verdict in [Verdict::Pass, Verdict::Block] {
            assert_eq!(
                serde_json::to_value(verdict).expect("should encode"),
                verdict.name(),
                "{verdict:?}"
            );
        }
    }

    #[test]
    fn a_repository_is_one_plain_name() {
        assert!(is_name("greet"));
        for value in ["", ".", "..", "a/b", "/greet", "../greet"] {
            assert!(!is_name(value), "{value:?}");
        }
    }
}
