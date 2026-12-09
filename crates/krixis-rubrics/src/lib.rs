// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The build step of the rubrics of the decision gates: section 7 of the specification, "Rubrics"
//! (issue #21).
//!
//! `rubrics/<gate>.yaml` holds the rubric of each gate. This crate reads it, rejects it when it
//! breaks a rule of "Rubrics", and writes its JSON to `rubrics/<gate>.json`, which
//! `krixis_policy::compiled_rubric` embeds. It is native only, and no crate depends on it, so its
//! YAML parser never reaches a Wasm crate: the Workers read JSON only.
//!
//! The build is a tool and a test, not a build script. A build script of a Wasm crate would put the
//! YAML parser in its dependency graph, as a build dependency, and run it on each build of the
//! Workers. Here the JSON is checked in next to its YAML: `make rubrics` writes it, and the test of
//! this crate, which `cargo test --workspace` runs in CI, fails when it is not the compiled YAML.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use krixis_core::decision::{MinScore, QuestionKind, RubricVersion};
use krixis_core::gate::Gate;
use krixis_decider::{Question, QuestionId, Rubric};
use krixis_policy::{GateError, check_rubric, rubric_id};
use serde::Deserialize;

/// The decision gates, one rubric each.
pub const GATES: [Gate; 4] = [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview];

/// The extension of a rubric source.
const SOURCE_EXTENSION: &str = "yaml";
/// The extension of a compiled rubric.
const COMPILED_EXTENSION: &str = "json";

/// A rubric as its YAML source holds it. Every field is checked: an unknown field is an error, and
/// so are `expected` and `min_score` on the wrong kind of question, which the compiled format would
/// not show.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    gate: Gate,
    version: RubricVersion,
    #[serde(default)]
    pass_mark: Option<u8>,
    questions: Vec<SourceQuestion>,
}

/// One question of a YAML source.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceQuestion {
    id: QuestionId,
    text: String,
    kind: Kind,
    #[serde(default)]
    expected: Option<bool>,
    #[serde(default)]
    min_score: Option<MinScore>,
    blocking: bool,
}

/// The kind of a question, before its expected answer or minimum score.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Predicate,
    Score,
}

/// A rule of section 7, "Rubrics", that a rubric breaks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RubricError {
    /// The YAML does not read as a rubric: a syntax error, a duplicate key, an unknown field, a
    /// missing field, a version of 0, a minimum score outside 1 to 5 or a malformed question id.
    #[error("the YAML does not read as a rubric: {0}")]
    Yaml(String),
    /// A predicate has no `expected`.
    #[error("question {0} is a predicate with no `expected`")]
    MissingExpected(QuestionId),
    /// A score has no `min_score`.
    #[error("question {0} is a score with no `min_score`")]
    MissingMinScore(QuestionId),
    /// A question has the field of the other kind: `min_score` on a predicate, or `expected` on a
    /// score.
    #[error("question {id} is a {kind} and has `{field}`, the field of the other kind")]
    OtherKindField {
        /// The id of the question.
        id: QuestionId,
        /// Its kind: `predicate` or `score`.
        kind: &'static str,
        /// The field of the other kind.
        field: &'static str,
    },
    /// A question has no text: it asks the Decision Model nothing.
    #[error("question {0} has no text")]
    EmptyText(QuestionId),
    /// A whole-rubric rule, the one that each gate checks too ([`check_rubric`]).
    #[error(transparent)]
    Gate(#[from] GateError),
}

/// Compiles the YAML source of the rubric of `gate`.
///
/// # Errors
///
/// Returns every rule of section 7, "Rubrics", that the rubric breaks.
pub fn compile(gate: Gate, yaml: &str) -> Result<Rubric, Vec<RubricError>> {
    let source: Source =
        serde_saphyr::from_str(yaml).map_err(|error| vec![RubricError::Yaml(error.to_string())])?;
    let mut errors = Vec::new();
    let mut questions = Vec::with_capacity(source.questions.len());
    for question in source.questions {
        match question_kind(&question) {
            Ok(kind) => {
                if question.text.trim().is_empty() {
                    errors.push(RubricError::EmptyText(question.id.clone()));
                }
                questions.push(Question {
                    id: question.id,
                    text: question.text,
                    kind,
                    blocking: question.blocking,
                });
            }
            Err(error) => errors.push(error),
        }
    }
    if !errors.is_empty() {
        // The whole-rubric rules would report a question that is only malformed as missing.
        return Err(errors);
    }
    let rubric = Rubric {
        gate: source.gate,
        version: source.version,
        pass_mark: source.pass_mark,
        questions,
    };
    let errors = check_rubric(gate, &rubric);
    if errors.is_empty() {
        Ok(rubric)
    } else {
        Err(errors.into_iter().map(RubricError::Gate).collect())
    }
}

/// The kind of `question`, with the answer that meets it.
fn question_kind(question: &SourceQuestion) -> Result<QuestionKind, RubricError> {
    let id = || question.id.clone();
    match (question.kind, question.expected, question.min_score) {
        (Kind::Predicate, Some(expected), None) => Ok(QuestionKind::Predicate { expected }),
        (Kind::Score, None, Some(min_score)) => Ok(QuestionKind::Score { min_score }),
        (Kind::Predicate, _, Some(_)) => Err(RubricError::OtherKindField {
            id: id(),
            kind: "predicate",
            field: "min_score",
        }),
        (Kind::Score, Some(_), _) => Err(RubricError::OtherKindField {
            id: id(),
            kind: "score",
            field: "expected",
        }),
        (Kind::Predicate, None, None) => Err(RubricError::MissingExpected(id())),
        (Kind::Score, None, None) => Err(RubricError::MissingMinScore(id())),
    }
}

/// The compiled JSON of `rubric`: pretty, with a final newline, so that the file hooks of the
/// repository leave it as it is.
///
/// # Errors
///
/// Returns the error of `serde_json`, which a rubric never gives: it holds no map.
pub fn to_json(rubric: &Rubric) -> Result<String, serde_json::Error> {
    let mut json = serde_json::to_string_pretty(rubric)?;
    json.push('\n');
    Ok(json)
}

/// The source and the compiled file of the rubric of one gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiled {
    /// The gate.
    pub gate: Gate,
    /// The YAML source, `<dir>/<gate>.yaml`.
    pub source: PathBuf,
    /// The compiled file, `<dir>/<gate>.json`.
    pub target: PathBuf,
    /// The compiled JSON.
    pub json: String,
}

/// A directory of rubrics that does not build.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// A file or the directory cannot be read.
    #[error("cannot read {path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// A gate has no rubric.
    #[error("the {gate} gate has no rubric: {path} is missing")]
    Missing {
        /// The name of the gate.
        gate: &'static str,
        /// The source that the gate needs.
        path: PathBuf,
    },
    /// A file of the directory is the rubric of no gate: its name is not `<gate>.yaml` or
    /// `<gate>.json`.
    #[error("{0} is the rubric of no gate: each file is <gate>.yaml or <gate>.json")]
    Unknown(PathBuf),
    /// A rubric does not serialize to JSON.
    #[error("cannot write the JSON of {path}: {source}")]
    Encode {
        /// The source.
        path: PathBuf,
        /// The error.
        #[source]
        source: serde_json::Error,
    },
    /// A rubric breaks rules of section 7, "Rubrics".
    #[error("{path} is not a valid rubric: {}", list(.errors))]
    Invalid {
        /// The source.
        path: PathBuf,
        /// Every rule it breaks.
        errors: Vec<RubricError>,
    },
}

/// The errors, one per line.
fn list(errors: &[RubricError]) -> String {
    errors
        .iter()
        .map(|error| format!("\n  - {error}"))
        .collect()
}

/// Compiles the rubric of each gate in `dir`, `<gate>.yaml`, in the order of [`GATES`]. Nothing
/// is written.
///
/// # Errors
///
/// Returns a [`BuildError`] when a gate has no source, a file of `dir` is the rubric of no gate, a
/// file cannot be read, or a rubric is invalid.
pub fn compile_dir(dir: &Path) -> Result<Vec<Compiled>, BuildError> {
    let io_error = |path: &Path| {
        let path = path.to_path_buf();
        move |source| BuildError::Io { path, source }
    };
    for entry in fs::read_dir(dir).map_err(io_error(dir))? {
        let entry = entry.map_err(io_error(dir))?;
        // A hidden file, such as the `.DS_Store` of macOS, is no rubric and no mistake.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !is_rubric_file(&path) {
            return Err(BuildError::Unknown(path));
        }
    }
    GATES
        .iter()
        .map(|&gate| {
            let name = rubric_id(gate);
            let source = dir.join(name).with_extension(SOURCE_EXTENSION);
            if !source.is_file() {
                return Err(BuildError::Missing {
                    gate: name,
                    path: source,
                });
            }
            let yaml = fs::read_to_string(&source).map_err(io_error(&source))?;
            let rubric = compile(gate, &yaml).map_err(|errors| BuildError::Invalid {
                path: source.clone(),
                errors,
            })?;
            let json = to_json(&rubric).map_err(|error| BuildError::Encode {
                path: source.clone(),
                source: error,
            })?;
            Ok(Compiled {
                gate,
                target: source.with_extension(COMPILED_EXTENSION),
                source,
                json,
            })
        })
        .collect()
}

/// Whether `path` is the source or the compiled file of the rubric of a gate.
fn is_rubric_file(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    matches!(extension, Some(SOURCE_EXTENSION | COMPILED_EXTENSION))
        && GATES.iter().any(|&gate| stem == Some(rubric_id(gate)))
        && path.is_file()
}

/// The compiled files of `compiled` that are missing or differ from the compiled YAML.
///
/// # Errors
///
/// Returns a [`BuildError`] when a compiled file exists and cannot be read.
pub fn stale(compiled: &[Compiled]) -> Result<Vec<PathBuf>, BuildError> {
    let mut stale = Vec::new();
    for rubric in compiled {
        match fs::read_to_string(&rubric.target) {
            Ok(json) if json == rubric.json => {}
            Ok(_) => stale.push(rubric.target.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                stale.push(rubric.target.clone());
            }
            Err(source) => {
                return Err(BuildError::Io {
                    path: rubric.target.clone(),
                    source,
                });
            }
        }
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use krixis_core::decision::QuestionKind;
    use krixis_core::gate::Gate;
    use krixis_decider::{QuestionId, Rubric};
    use krixis_policy::GateError;
    use similar_asserts::assert_eq;

    use super::{BuildError, RubricError, compile, compile_dir, stale, to_json};

    const TRIAGE: &str = "\
gate: triage
version: 1
questions:
- id: TRIAGE-01
  text: Is the intent a security change?
  kind: predicate
  expected: false
  blocking: false
- id: TRIAGE-02
  text: Is the change small enough for the light track?
  kind: predicate
  expected: true
  blocking: false
- id: TRIAGE-03
  text: Is the intent clear enough to plan without asking the requester?
  kind: predicate
  expected: true
  blocking: true
";

    const PLAN: &str = "\
gate: plan
version: 1
pass_mark: 85
questions:
- id: PLAN-01
  text: Does the plan do what the intent asks?
  kind: predicate
  expected: true
  blocking: true
- id: PLAN-02
  text: Does the plan leave out every change the intent does not ask for?
  kind: predicate
  expected: true
  blocking: true
- id: PLAN-13
  text: Is the plan easy to review?
  kind: score
  min_score: 3
  blocking: false
";

    const TOOL_WATCHDOG: &str = "\
gate: tool_watchdog
version: 1
questions:
- id: WATCH-01
  text: Is the command safe to run in the sandbox?
  kind: predicate
  expected: true
  blocking: true
";

    const PR_REVIEW: &str = "\
gate: pr_review
version: 1
questions:
- id: REVIEW-01
  text: Does the patch do what the plan says?
  kind: predicate
  expected: true
  blocking: true
- id: SEC-01
  text: Does the patch add a hard-coded secret?
  kind: predicate
  expected: false
  blocking: true
- id: FIX-01
  text: Can the Coder fix every failed item without a new plan?
  kind: predicate
  expected: true
  blocking: false
";

    fn id(id: &str) -> QuestionId {
        QuestionId::try_from(id).expect("the id should be valid")
    }

    /// `base` with `from` replaced by `to` once, which must be there.
    fn changed(base: &str, from: &str, to: &str) -> String {
        assert!(base.contains(from), "the base rubric should hold {from:?}");
        base.replacen(from, to, 1)
    }

    fn errors(gate: Gate, yaml: &str) -> Vec<RubricError> {
        compile(gate, yaml).expect_err("the rubric should be rejected")
    }

    fn is_yaml_error(errors: &[RubricError]) -> bool {
        matches!(errors, [RubricError::Yaml(_)])
    }

    #[test]
    fn compiles_a_rubric_of_each_gate() {
        for (gate, yaml) in [
            (Gate::Triage, TRIAGE),
            (Gate::Plan, PLAN),
            (Gate::ToolWatchdog, TOOL_WATCHDOG),
            (Gate::PrReview, PR_REVIEW),
        ] {
            let rubric = compile(gate, yaml)
                .unwrap_or_else(|errors| panic!("the {gate:?} rubric should compile: {errors:?}"));

            assert_eq!(rubric.gate, gate);
        }
    }

    #[test]
    fn a_compiled_rubric_reads_back_as_the_same_rubric() {
        let rubric = compile(Gate::Plan, PLAN).expect("the rubric should compile");

        let json = to_json(&rubric).expect("the rubric should serialize");
        let read: Rubric = serde_json::from_str(&json).expect("the JSON should read");

        assert_eq!(read, rubric);
        assert_eq!(
            read.questions[2].kind,
            QuestionKind::Score {
                min_score: 3.try_into().expect("3 should be a minimum score")
            }
        );
        assert!(
            json.ends_with("}\n"),
            "the JSON should end with one newline"
        );
        assert!(
            json.lines().all(|line| line == line.trim_end()),
            "no line of the JSON should end with whitespace"
        );
    }

    #[test]
    fn rejects_a_predicate_with_no_expected_answer() {
        let yaml = changed(TRIAGE, "  expected: false\n", "");

        assert_eq!(
            errors(Gate::Triage, &yaml),
            [RubricError::MissingExpected(id("TRIAGE-01"))]
        );
    }

    #[test]
    fn rejects_a_score_with_no_minimum_score() {
        let yaml = changed(PLAN, "  min_score: 3\n", "");

        assert_eq!(
            errors(Gate::Plan, &yaml),
            [RubricError::MissingMinScore(id("PLAN-13"))]
        );
    }

    #[test]
    fn rejects_a_predicate_with_a_minimum_score() {
        let yaml = changed(
            TRIAGE,
            "  expected: false\n",
            "  expected: false\n  min_score: 3\n",
        );

        assert_eq!(
            errors(Gate::Triage, &yaml),
            [RubricError::OtherKindField {
                id: id("TRIAGE-01"),
                kind: "predicate",
                field: "min_score",
            }]
        );
    }

    #[test]
    fn rejects_a_score_with_an_expected_answer() {
        let yaml = changed(
            PLAN,
            "  min_score: 3\n",
            "  min_score: 3\n  expected: true\n",
        );

        assert_eq!(
            errors(Gate::Plan, &yaml),
            [RubricError::OtherKindField {
                id: id("PLAN-13"),
                kind: "score",
                field: "expected",
            }]
        );
    }

    #[test]
    fn rejects_two_questions_with_the_same_id() {
        let yaml = changed(PLAN, "- id: PLAN-13", "- id: PLAN-02");

        assert_eq!(
            errors(Gate::Plan, &yaml),
            [RubricError::Gate(GateError::DuplicateQuestion(id(
                "PLAN-02"
            )))]
        );
    }

    #[test]
    fn rejects_a_rubric_where_no_question_blocks() {
        let yaml = changed(TOOL_WATCHDOG, "  blocking: true\n", "  blocking: false\n");

        let errors = errors(Gate::ToolWatchdog, &yaml);

        assert!(
            errors.contains(&RubricError::Gate(GateError::NoBlockingQuestion)),
            "the rubric should be rejected for having no blocking question: {errors:?}"
        );
    }

    #[test]
    fn rejects_a_rubric_with_no_question_at_all() {
        let yaml = "gate: tool_watchdog\nversion: 1\nquestions: []\n";

        assert_eq!(
            errors(Gate::ToolWatchdog, yaml),
            [
                RubricError::Gate(GateError::NoBlockingQuestion),
                RubricError::Gate(GateError::MissingQuestion { id: "WATCH-01" }),
            ]
        );
    }

    #[test]
    fn rejects_a_rubric_without_a_question_of_its_decision_table() {
        let yaml = changed(
            TRIAGE,
            "- id: TRIAGE-02\n  text: Is the change small enough for the light track?\n  kind: \
             predicate\n  expected: true\n  blocking: false\n",
            "",
        );

        assert_eq!(
            errors(Gate::Triage, &yaml),
            [RubricError::Gate(GateError::MissingQuestion {
                id: "TRIAGE-02"
            })]
        );
    }

    #[test]
    fn rejects_a_question_whose_kind_expected_answer_or_blocking_value_differs_from_its_table() {
        let other_kind = changed(
            TOOL_WATCHDOG,
            "  kind: predicate\n  expected: true\n",
            "  kind: score\n  min_score: 4\n",
        );
        let other_expected = changed(TOOL_WATCHDOG, "  expected: true\n", "  expected: false\n");
        let other_blocking = changed(
            TRIAGE,
            "  expected: false\n  blocking: false\n",
            "  expected: false\n  blocking: true\n",
        );

        for (gate, yaml, question) in [
            (Gate::ToolWatchdog, other_kind, "WATCH-01"),
            (Gate::ToolWatchdog, other_expected, "WATCH-01"),
            (Gate::Triage, other_blocking, "TRIAGE-01"),
        ] {
            assert_eq!(
                errors(gate, &yaml),
                [RubricError::Gate(GateError::QuestionMismatch {
                    id: question
                })],
                "{question} should differ from its table"
            );
        }
    }

    #[test]
    fn the_second_layer_secret_question_is_optional_and_follows_its_table_when_present() {
        let without = changed(
            PR_REVIEW,
            "- id: SEC-01\n  text: Does the patch add a hard-coded secret?\n  kind: predicate\n  \
             expected: false\n  blocking: true\n",
            "",
        );
        let wrong = changed(
            PR_REVIEW,
            "  expected: false\n  blocking: true\n",
            "  expected: false\n  blocking: false\n",
        );

        assert!(
            compile(Gate::PrReview, &without).is_ok(),
            "a pull request review rubric without SEC-01 should compile"
        );
        assert_eq!(
            errors(Gate::PrReview, &wrong),
            [RubricError::Gate(GateError::QuestionMismatch {
                id: "SEC-01"
            })]
        );
    }

    #[test]
    fn rejects_the_scope_question_that_the_final_diff_gate_computes() {
        let yaml = format!(
            "{PR_REVIEW}- id: SCOPE-02\n  text: Is every changed file in allowed_paths?\n  kind: \
             predicate\n  expected: true\n  blocking: true\n"
        );

        assert_eq!(
            errors(Gate::PrReview, &yaml),
            [RubricError::Gate(GateError::ScopeQuestion)]
        );
    }

    #[test]
    fn the_plan_rubric_needs_a_pass_mark_from_one_to_a_hundred() {
        for (pass_mark, expected) in [
            ("", None),
            ("pass_mark: 0\n", Some(0)),
            ("pass_mark: 101\n", Some(101)),
        ] {
            let yaml = changed(PLAN, "pass_mark: 85\n", pass_mark);

            assert_eq!(
                errors(Gate::Plan, &yaml),
                [RubricError::Gate(GateError::PassMark(expected))],
                "a plan rubric with {pass_mark:?} should be rejected"
            );
        }
        for pass_mark in ["pass_mark: 1\n", "pass_mark: 100\n"] {
            assert!(
                compile(Gate::Plan, &changed(PLAN, "pass_mark: 85\n", pass_mark)).is_ok(),
                "a plan rubric with {pass_mark:?} should compile"
            );
        }
    }

    #[test]
    fn only_the_plan_rubric_has_a_pass_mark() {
        let yaml = changed(TRIAGE, "version: 1\n", "version: 1\npass_mark: 85\n");

        assert_eq!(
            errors(Gate::Triage, &yaml),
            [RubricError::Gate(GateError::UnexpectedPassMark)]
        );
    }

    #[test]
    fn rejects_the_rubric_of_another_gate() {
        assert_eq!(
            errors(Gate::Plan, TOOL_WATCHDOG),
            [
                RubricError::Gate(GateError::WrongGate {
                    gate: Gate::Plan,
                    rubric: Gate::ToolWatchdog,
                }),
                RubricError::Gate(GateError::MissingQuestion { id: "PLAN-01" }),
                RubricError::Gate(GateError::MissingQuestion { id: "PLAN-02" }),
                RubricError::Gate(GateError::PassMark(None)),
            ]
        );
    }

    #[test]
    fn rejects_a_question_with_no_text() {
        let yaml = changed(
            TOOL_WATCHDOG,
            "  text: Is the command safe to run in the sandbox?\n",
            "  text: ' '\n",
        );

        assert_eq!(
            errors(Gate::ToolWatchdog, &yaml),
            [RubricError::EmptyText(id("WATCH-01"))]
        );
    }

    #[test]
    fn rejects_what_the_fields_cannot_hold() {
        for (name, from, to) in [
            ("a version of 0", "version: 1\n", "version: 0\n"),
            ("a negative version", "version: 1\n", "version: -1\n"),
            ("a minimum score of 6", "min_score: 3\n", "min_score: 6\n"),
            ("a minimum score of 0", "min_score: 3\n", "min_score: 0\n"),
            ("a malformed id", "- id: PLAN-13", "- id: plan-13"),
            ("an unknown kind", "  kind: score\n", "  kind: choice\n"),
            ("an unknown gate", "gate: plan\n", "gate: merge\n"),
            (
                "an unknown field",
                "version: 1\n",
                "version: 1\nowner: someone\n",
            ),
            (
                "an unknown question field",
                "  kind: score\n",
                "  kind: score\n  weight: 2\n",
            ),
            (
                "a duplicate key",
                "version: 1\n",
                "version: 1\nversion: 2\n",
            ),
            ("a missing field", "  blocking: false\n", ""),
            (
                "a blocking value that is not a boolean",
                "  blocking: false\n",
                "  blocking: maybe\n",
            ),
        ] {
            let yaml = changed(PLAN, from, to);

            let errors = errors(Gate::Plan, &yaml);

            assert!(
                is_yaml_error(&errors),
                "a rubric with {name} should not read: {errors:?}"
            );
        }
    }

    #[test]
    fn reports_every_malformed_question_at_once() {
        let yaml = changed(
            &changed(TRIAGE, "  expected: false\n", ""),
            "  text: Is the change small enough for the light track?\n",
            "  text: ''\n",
        );

        assert_eq!(
            errors(Gate::Triage, &yaml),
            [
                RubricError::MissingExpected(id("TRIAGE-01")),
                RubricError::EmptyText(id("TRIAGE-02")),
            ]
        );
    }

    fn write_rubrics(dir: &std::path::Path) {
        for (name, yaml) in [
            ("triage", TRIAGE),
            ("plan", PLAN),
            ("tool_watchdog", TOOL_WATCHDOG),
            ("pr_review", PR_REVIEW),
        ] {
            fs::write(dir.join(format!("{name}.yaml")), yaml)
                .expect("the source should be written");
        }
    }

    #[test]
    fn a_directory_compiles_each_gate_and_reports_the_stale_json() {
        let dir = tempfile::tempdir().expect("a temporary directory should be created");
        write_rubrics(dir.path());

        let compiled = compile_dir(dir.path()).expect("the directory should compile");
        assert_eq!(compiled.len(), 4);
        assert_eq!(
            stale(&compiled)
                .expect("the stale files should be listed")
                .len(),
            4,
            "every JSON is missing, so every JSON is stale"
        );

        for rubric in &compiled {
            fs::write(&rubric.target, &rubric.json).expect("the JSON should be written");
        }
        fs::write(&compiled[1].target, "{}\n").expect("the JSON should be written");

        assert_eq!(
            stale(&compiled).expect("the stale files should be listed"),
            [compiled[1].target.clone()],
            "only the JSON changed by hand should be stale"
        );
    }

    #[test]
    fn a_directory_needs_the_rubric_of_every_gate_and_nothing_else() {
        let dir = tempfile::tempdir().expect("a temporary directory should be created");
        write_rubrics(dir.path());
        fs::remove_file(dir.path().join("pr_review.yaml")).expect("the source should be removed");

        assert!(matches!(
            compile_dir(dir.path()),
            Err(BuildError::Missing {
                gate: "pr_review",
                ..
            })
        ));

        write_rubrics(dir.path());
        fs::write(dir.path().join("merge.yaml"), PLAN).expect("the source should be written");

        assert!(matches!(
            compile_dir(dir.path()),
            Err(BuildError::Unknown(_))
        ));
    }

    #[test]
    fn a_directory_with_an_invalid_rubric_names_it_and_its_errors() {
        let dir = tempfile::tempdir().expect("a temporary directory should be created");
        write_rubrics(dir.path());
        fs::write(
            dir.path().join("plan.yaml"),
            changed(PLAN, "pass_mark: 85\n", ""),
        )
        .expect("the source should be written");

        let error = compile_dir(dir.path()).expect_err("the directory should not compile");

        let message = error.to_string();
        assert!(
            message.contains("plan.yaml") && message.contains("pass mark"),
            "the error should name the file and the rule: {message}"
        );
    }
}
