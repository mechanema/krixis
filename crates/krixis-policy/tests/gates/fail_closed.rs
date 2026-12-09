// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The fail-closed rules: an error gives `escalate`, or `deny` at the tool watchdog, whatever the
//! answers say. Each case answers every question confidently and as expected, so that the error
//! alone decides.

use krixis_core::decision::{
    Answer, Band, MinScore, QuestionKind, RubricVersion, TriageVerdict, Verdict,
};
use krixis_core::gate::{Gate, PlanOutcome, PrReviewOutcome, TriageOutcome, WatchdogOutcome};
use krixis_decider::{Confidence, ModelAnswers, Question, QuestionRecord, Response, Rubric};
use krixis_policy::{
    Decision, GateError, Thresholds, VoteSource, plan, pr_review, tool_watchdog, triage,
};
use similar_asserts::assert_eq;

use super::harness::{
    answers_or, id, plan_rubric, pr_review_rubric, predicate, score_question, triage_rubric,
    watchdog_rubric,
};

/// The answer that meets `question`, at confidence 0.99.
fn meeting(question: &Question) -> Response {
    Response::Answered {
        answer: Answer::meeting(question.kind),
        confidence: Confidence::try_from(0.99).expect("0.99 should be a confidence"),
    }
}

/// Every question of `rubric` answered confidently and as expected.
fn all_met(rubric: &Rubric) -> ModelAnswers {
    answers_or(rubric, &[], meeting)
}

/// The errors that the gate failed closed on.
fn errors<O>(decision: &Decision<O>) -> Vec<GateError> {
    decision
        .votes()
        .iter()
        .filter_map(|vote| match &vote.source {
            VoteSource::FailClosed(error) => Some(error.clone()),
            VoteSource::Question(_) | VoteSource::PassMark { .. } | VoteSource::SecurityMark => {
                None
            }
        })
        .collect()
}

fn without(mut rubric: Rubric, question: &str) -> Rubric {
    rubric
        .questions
        .retain(|other| other.id.as_str() != question);
    rubric
}

fn replace(mut rubric: Rubric, question: Question) -> Rubric {
    for other in &mut rubric.questions {
        if other.id == question.id {
            *other = question.clone();
        }
    }
    rubric
}

fn with(mut rubric: Rubric, question: Question) -> Rubric {
    rubric.questions.push(question);
    rubric
}

#[test]
fn every_gate_passes_its_rubric_answered_as_expected() {
    let triage_rubric = triage_rubric();
    let plan_rubric = plan_rubric();
    let watchdog_rubric = watchdog_rubric();
    let pr_review_rubric = pr_review_rubric();

    let triage = triage(
        &triage_rubric,
        Thresholds::default(),
        &all_met(&triage_rubric),
    );
    let plan = plan(&plan_rubric, Thresholds::default(), &all_met(&plan_rubric));
    let watchdog = tool_watchdog(
        &watchdog_rubric,
        Thresholds::default(),
        &all_met(&watchdog_rubric),
    );
    let pr_review = pr_review(
        &pr_review_rubric,
        Thresholds::default(),
        &all_met(&pr_review_rubric),
        false,
    );

    assert_eq!(triage.outcome(), TriageOutcome::Light);
    assert_eq!(plan.outcome(), PlanOutcome::Pass);
    assert_eq!(watchdog.outcome(), WatchdogOutcome::Allow);
    assert_eq!(pr_review.outcome(), PrReviewOutcome::Ready);
    assert!(errors(&triage).is_empty(), "triage should not fail closed");
    assert!(
        errors(&plan).is_empty(),
        "the plan gate should not fail closed"
    );
    assert!(
        errors(&watchdog).is_empty(),
        "the tool watchdog should not fail closed"
    );
    assert!(
        errors(&pr_review).is_empty(),
        "the pull request review gate should not fail closed"
    );
}

#[test]
fn the_rubric_of_another_gate_escalates_and_sets_the_security_mark() {
    let rubric = plan_rubric();

    let decision = triage(&rubric, Thresholds::default(), &all_met(&rubric));

    assert_eq!(
        decision.verdict(),
        &Verdict::Triage(TriageVerdict {
            outcome: TriageOutcome::Escalate,
            security_mark: true,
        })
    );
    assert!(
        errors(&decision).contains(&GateError::WrongGate {
            gate: Gate::Triage,
            rubric: Gate::Plan,
        }),
        "the errors should name the wrong gate: {:?}",
        errors(&decision)
    );
}

#[test]
fn answers_to_another_rubric_version_deny_the_command() {
    let rubric = watchdog_rubric();
    let mut answers = all_met(&rubric);
    let version = RubricVersion::try_from(2).expect("2 should be a rubric version");
    answers.rubric_version = version;

    let decision = tool_watchdog(&rubric, Thresholds::default(), &answers);

    assert_eq!(decision.outcome(), WatchdogOutcome::Deny);
    assert_eq!(
        errors(&decision),
        vec![GateError::OtherRubric {
            gate: Gate::ToolWatchdog,
            rubric_version: version,
        }]
    );
}

#[test]
fn an_answer_to_a_question_that_the_rubric_does_not_have_escalates() {
    let rubric = pr_review_rubric();
    let mut answers = all_met(&rubric);
    let extra = predicate("XTRA-01", true, false);
    answers.answers.push(QuestionRecord {
        question: extra.id.clone(),
        blocking: extra.blocking,
        kind: extra.kind,
        response: meeting(&extra),
    });

    let decision = pr_review(&rubric, Thresholds::default(), &answers, false);

    assert_eq!(decision.outcome(), PrReviewOutcome::Escalate);
    assert_eq!(
        errors(&decision),
        vec![GateError::UnknownQuestion(id("XTRA-01"))]
    );
}

#[test]
fn an_answer_to_a_question_of_another_blocking_value_escalates() {
    let rubric = plan_rubric();
    let mut answers = all_met(&rubric);
    for record in &mut answers.answers {
        if record.question.as_str() == "PLAN-05" {
            record.blocking = true;
        }
    }

    let decision = plan(&rubric, Thresholds::default(), &answers);

    assert_eq!(decision.outcome(), PlanOutcome::Escalate);
    assert_eq!(
        errors(&decision),
        vec![GateError::OtherQuestion(id("PLAN-05"))]
    );
}

#[test]
fn an_answer_of_another_kind_than_the_rubric_is_unreadable_and_escalates() {
    let rubric = pr_review_rubric();
    let mut answers = all_met(&rubric);
    let score = score_question("REVIEW-01", 3, true);
    for record in &mut answers.answers {
        if record.question == score.id {
            record.kind = score.kind;
            record.response = meeting(&score);
        }
    }

    let decision = pr_review(&rubric, Thresholds::default(), &answers, false);

    assert_eq!(decision.outcome(), PrReviewOutcome::Escalate);
    assert_eq!(
        decision.answers().first().map(|record| record.band),
        Some(Band::Low),
        "a score to a predicate should be unreadable"
    );
    assert_eq!(
        errors(&decision),
        vec![GateError::OtherQuestion(id("REVIEW-01"))]
    );
}

#[test]
fn a_rubric_without_a_question_of_the_table_fails_closed() {
    let triage_rubric = without(triage_rubric(), "TRIAGE-01");
    let watchdog_rubric = without(watchdog_rubric(), "WATCH-01");

    let triage = triage(
        &triage_rubric,
        Thresholds::default(),
        &all_met(&triage_rubric),
    );
    let watchdog = tool_watchdog(
        &watchdog_rubric,
        Thresholds::default(),
        &all_met(&watchdog_rubric),
    );

    assert_eq!(
        triage.verdict(),
        &Verdict::Triage(TriageVerdict {
            outcome: TriageOutcome::Escalate,
            security_mark: true,
        }),
        "a triage rubric without TRIAGE-01 should escalate with the security mark"
    );
    assert_eq!(
        errors(&triage),
        vec![GateError::MissingQuestion { id: "TRIAGE-01" }]
    );
    assert_eq!(watchdog.outcome(), WatchdogOutcome::Deny);
    assert_eq!(
        errors(&watchdog),
        vec![
            GateError::NoBlockingQuestion,
            GateError::MissingQuestion { id: "WATCH-01" },
        ],
        "WATCH-01 is the only blocking question of the tool watchdog"
    );
}

#[test]
fn a_question_that_differs_from_its_table_fails_closed() {
    let cases = [
        (
            Gate::Triage,
            replace(triage_rubric(), score_question("TRIAGE-01", 3, false)),
            "TRIAGE-01",
        ),
        (
            Gate::Triage,
            replace(triage_rubric(), predicate("TRIAGE-02", false, false)),
            "TRIAGE-02",
        ),
        (
            Gate::Triage,
            replace(triage_rubric(), predicate("TRIAGE-03", true, false)),
            "TRIAGE-03",
        ),
        (
            Gate::Plan,
            replace(plan_rubric(), predicate("PLAN-02", false, true)),
            "PLAN-02",
        ),
        (
            Gate::ToolWatchdog,
            replace(watchdog_rubric(), predicate("WATCH-01", false, true)),
            "WATCH-01",
        ),
        (
            Gate::PrReview,
            replace(pr_review_rubric(), predicate("SEC-01", false, false)),
            "SEC-01",
        ),
        (
            Gate::PrReview,
            replace(pr_review_rubric(), predicate("FIX-01", true, true)),
            "FIX-01",
        ),
        (
            Gate::PrReview,
            replace(pr_review_rubric(), score_question("FIX-01", 3, false)),
            "FIX-01",
        ),
    ];

    for (gate, rubric, question) in cases {
        let answers = all_met(&rubric);
        let (escalates, found) = match gate {
            Gate::Triage => {
                let decision = triage(&rubric, Thresholds::default(), &answers);
                (
                    decision.outcome() == TriageOutcome::Escalate,
                    errors(&decision),
                )
            }
            Gate::Plan => {
                let decision = plan(&rubric, Thresholds::default(), &answers);
                (
                    decision.outcome() == PlanOutcome::Escalate,
                    errors(&decision),
                )
            }
            Gate::ToolWatchdog => {
                let decision = tool_watchdog(&rubric, Thresholds::default(), &answers);
                (
                    decision.outcome() == WatchdogOutcome::Deny,
                    errors(&decision),
                )
            }
            Gate::PrReview => {
                let decision = pr_review(&rubric, Thresholds::default(), &answers, false);
                (
                    decision.outcome() == PrReviewOutcome::Escalate,
                    errors(&decision),
                )
            }
        };

        assert!(escalates, "{question} of another kind should fail closed");
        let mut expected = vec![GateError::QuestionMismatch { id: question }];
        if !rubric.questions.iter().any(|question| question.blocking) {
            // TRIAGE-03 is the only blocking question of the triage rubric.
            expected.insert(0, GateError::NoBlockingQuestion);
        }
        assert_eq!(found, expected, "{question} should be named in the error");
    }
}

#[test]
fn a_rubric_that_breaks_a_rule_of_section_7_fails_closed() {
    let duplicate = with(plan_rubric(), predicate("PLAN-03", true, false));
    let scope = with(pr_review_rubric(), predicate("SCOPE-02", true, true));
    let mut no_pass_mark = plan_rubric();
    no_pass_mark.pass_mark = None;
    let mut pass_mark_of_0 = plan_rubric();
    pass_mark_of_0.pass_mark = Some(0);
    let mut pass_mark_of_101 = plan_rubric();
    pass_mark_of_101.pass_mark = Some(101);
    let mut triage_with_pass_mark = triage_rubric();
    triage_with_pass_mark.pass_mark = Some(85);

    for (name, rubric, expected) in [
        (
            "a duplicate question",
            &duplicate,
            GateError::DuplicateQuestion(id("PLAN-03")),
        ),
        ("no pass mark", &no_pass_mark, GateError::PassMark(None)),
        (
            "a pass mark of 0",
            &pass_mark_of_0,
            GateError::PassMark(Some(0)),
        ),
        (
            "a pass mark of 101",
            &pass_mark_of_101,
            GateError::PassMark(Some(101)),
        ),
    ] {
        let decision = plan(rubric, Thresholds::default(), &all_met(rubric));

        assert_eq!(
            decision.outcome(),
            PlanOutcome::Escalate,
            "a plan rubric with {name} should escalate"
        );
        assert_eq!(errors(&decision), vec![expected], "{name}");
    }

    let decision = pr_review(&scope, Thresholds::default(), &all_met(&scope), false);
    assert_eq!(decision.outcome(), PrReviewOutcome::Escalate);
    assert_eq!(errors(&decision), vec![GateError::ScopeQuestion]);

    let decision = triage(
        &triage_with_pass_mark,
        Thresholds::default(),
        &all_met(&triage_with_pass_mark),
    );
    assert_eq!(decision.outcome(), TriageOutcome::Escalate);
    assert_eq!(errors(&decision), vec![GateError::UnexpectedPassMark]);
}

#[test]
fn a_question_with_no_record_is_in_the_low_band_and_not_an_error() {
    let rubric = plan_rubric();
    let mut answers = all_met(&rubric);
    answers
        .answers
        .retain(|record| record.question.as_str() != "PLAN-03");

    let decision = plan(&rubric, Thresholds::default(), &answers);

    assert_eq!(
        decision.outcome(),
        PlanOutcome::Pass,
        "19 out of 20 met should pass"
    );
    assert!(errors(&decision).is_empty(), "no record is not an error");
    assert_eq!(
        decision
            .answers()
            .get(2)
            .map(|record| (record.id.as_str(), record.band)),
        Some(("PLAN-03", Band::Low))
    );
}

#[test]
fn scope_02_fails_closed_in_every_rubric() {
    // Arrange: whether every changed file is in `allowed_paths` is the final diff gate's to
    // compute (issue #9), so no rubric may ask a Decision Model.
    let scope = || predicate("SCOPE-02", true, true);
    let triage_rubric = with(triage_rubric(), scope());
    let plan_rubric = with(plan_rubric(), scope());
    let watchdog_rubric = with(watchdog_rubric(), scope());
    let pr_review_rubric = with(pr_review_rubric(), scope());

    // Act
    let triaged = triage(
        &triage_rubric,
        Thresholds::default(),
        &all_met(&triage_rubric),
    );
    let planned = plan(&plan_rubric, Thresholds::default(), &all_met(&plan_rubric));
    let watched = tool_watchdog(
        &watchdog_rubric,
        Thresholds::default(),
        &all_met(&watchdog_rubric),
    );
    let reviewed = pr_review(
        &pr_review_rubric,
        Thresholds::default(),
        &all_met(&pr_review_rubric),
        false,
    );

    // Assert
    assert_eq!(triaged.outcome(), TriageOutcome::Escalate);
    assert_eq!(planned.outcome(), PlanOutcome::Escalate);
    assert_eq!(watched.outcome(), WatchdogOutcome::Deny);
    assert_eq!(reviewed.outcome(), PrReviewOutcome::Escalate);
    for (gate, found) in [
        (Gate::Triage, errors(&triaged)),
        (Gate::Plan, errors(&planned)),
        (Gate::ToolWatchdog, errors(&watched)),
        (Gate::PrReview, errors(&reviewed)),
    ] {
        assert_eq!(
            found,
            vec![GateError::ScopeQuestion],
            "the {gate:?} rubric should refuse SCOPE-02"
        );
    }
}

#[test]
fn sec_01_is_optional() {
    let rubric = without(pr_review_rubric(), "SEC-01");

    let decision = pr_review(&rubric, Thresholds::default(), &all_met(&rubric), false);

    assert_eq!(decision.outcome(), PrReviewOutcome::Ready);
    assert!(errors(&decision).is_empty(), "SEC-01 should be optional");
}

#[test]
fn other_questions_follow_the_blocking_and_non_blocking_rows() {
    let rubric = with(
        with(triage_rubric(), predicate("XTRA-01", true, true)),
        score_question("XTRA-02", 3, false),
    );
    let low = |kind| Response::Answered {
        answer: Answer::meeting(kind),
        confidence: Confidence::try_from(0.10).expect("0.10 should be a confidence"),
    };
    let blocking = low(QuestionKind::Predicate { expected: true });
    let other = low(QuestionKind::Score {
        min_score: MinScore::try_from(3).expect("3 should be a minimum score"),
    });

    let blocking_low = triage(
        &rubric,
        Thresholds::default(),
        &answers_or(&rubric, &[("XTRA-01", blocking)], meeting),
    );
    let other_low = triage(
        &rubric,
        Thresholds::default(),
        &answers_or(&rubric, &[("XTRA-02", other)], meeting),
    );

    assert_eq!(
        blocking_low.outcome(),
        TriageOutcome::Escalate,
        "another blocking question in the low band should escalate"
    );
    assert_eq!(
        other_low.outcome(),
        TriageOutcome::Light,
        "another non-blocking question is recorded only"
    );
    assert!(
        errors(&blocking_low).is_empty() && errors(&other_low).is_empty(),
        "other questions are not errors"
    );
}
