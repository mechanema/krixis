// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The shadow deciders of the decision gates (issue #95): a run with a shadow decider, one whose
//! shadow decider fails, and one with none, side by side. The shadow decider is [`TestShadow`],
//! whose replies are written from the raw output schema of Clef: no test calls a model.

use krixis_agent::ReplayClient;
use krixis_core::audit::TransitionRecord;
use krixis_core::decision::{DecisionRecord, ProviderRef};
use krixis_core::gate::Gate;
use krixis_core::run::{EscalationReason, KillSwitch, Limits, Phase};
use krixis_core::units::Cost;
use krixis_decider::{MockDecider, SYSTEM_ONE_PROVIDER, SystemOneModel};
use serde_json::{Value, json};
use similar_asserts::assert_eq;

use super::harness::{
    Harness, SHADOW_MODEL_VERSION, confident_decider, config, happy_replies, run_id,
};
use crate::layout::{self, DECISIONS, TRANSITIONS};
use crate::orchestrator::Report;
use crate::shadow::{Deciders, GateDeciders, ShadowOutcome, ShadowSettings};
use crate::trail::AuditTrail as _;

/// The estimate of one shadow call in these tests.
const SHADOW_ESTIMATE: Cost = Cost(7);

/// Every gate with a Clef-flash shadow decider.
fn shadow_everywhere() -> Deciders {
    let gate = GateDeciders {
        shadow: Some(ShadowSettings {
            model: SystemOneModel::ClefFlash,
            estimate: SHADOW_ESTIMATE,
        }),
        ..GateDeciders::default()
    };
    Deciders {
        triage: gate.clone(),
        plan: gate.clone(),
        tool_watchdog: gate.clone(),
        pr_review: gate,
    }
}

/// A run of the happy path, with `deciders`.
fn harness(deciders: Deciders) -> Harness<ReplayClient, MockDecider> {
    let mut harness = Harness::new(ReplayClient::new(happy_replies()), confident_decider());
    harness.settings.deciders = deciders;
    harness
}

/// Runs the run to rest, and returns the reports of every call.
fn run(harness: &Harness<ReplayClient, MockDecider>) -> Vec<Report> {
    let mut reports = vec![harness.start(config())];
    reports.extend(harness.run_to_rest());
    reports
}

/// What the trail of a run holds, without what its spending changes: the decision records with no
/// `prev_hash`, and the transition records with no cost. A transition record holds what the run
/// has spent, and the chain hashes it, so the hashes of a run that spends more differ.
fn decided(harness: &Harness<ReplayClient, MockDecider>) -> (Vec<DecisionRecord>, Vec<Value>) {
    let stored = pollster::block_on(harness.trail.list(&run_id())).expect("the trail should list");
    let decisions = stored
        .iter()
        .filter(|record| record.key.contains(DECISIONS))
        .map(|record| {
            let mut decision: DecisionRecord =
                serde_json::from_slice(&record.body).expect("a decision record");
            decision.prev_hash = None;
            decision
        })
        .collect();
    let transitions = stored
        .iter()
        .filter(|record| record.key.contains(TRANSITIONS))
        .map(|record| {
            let transition: TransitionRecord =
                serde_json::from_slice(&record.body).expect("a transition record");
            json!([
                transition.from,
                transition.to,
                transition.event_kind,
                transition.decision
            ])
        })
        .collect();
    (decisions, transitions)
}

/// The calls of the shadow deciders that the reports name.
fn shadow_calls(reports: &[Report]) -> Vec<&crate::shadow::ShadowCall> {
    reports.iter().flat_map(|report| &report.shadows).collect()
}

/// The keys of the shadow records of the run.
fn shadow_keys(harness: &Harness<ReplayClient, MockDecider>) -> Vec<String> {
    harness
        .artifacts
        .keys()
        .into_iter()
        .filter(|key| key.contains("/shadow/"))
        .collect()
}

#[test]
fn a_shadow_decider_changes_no_verdict_and_no_state_and_its_cost_reaches_the_budget() {
    // Arrange: the same run three times. The shadow decider answers yes at 0.9 to every
    // question, so it disagrees with the deciding one on TRIAGE-01 and SEC-01, which expect `false`.
    let without = harness(Deciders::default());
    let with = harness(shadow_everywhere());
    let failing = harness(shadow_everywhere());
    failing.shadow.down.set(true);

    // Act
    let reports_without = run(&without);
    let reports_with = run(&with);
    let reports_failing = run(&failing);

    // Assert: the same decisions, the same states, and no error in the run.
    let spent = |harness: &Harness<ReplayClient, MockDecider>| {
        let snapshot = harness.snapshot();
        let run = snapshot.run.expect("the run should exist");
        assert_eq!(run.phase(), Phase::Delivered);
        assert_eq!(
            snapshot.context.and_then(|context| context.last_error),
            None,
            "a shadow decider should never reach the context of the run"
        );
        let verification = harness.verify_trail();
        assert!(verification.is_intact(), "{verification:?}");
        assert_eq!(verification.gaps, Vec::<u64>::new());
        run.spent()
    };
    let spent_without = spent(&without);
    assert_eq!(decided(&with), decided(&without));
    assert_eq!(decided(&failing), decided(&without));
    for reports in [&reports_with, &reports_failing] {
        assert!(
            reports.iter().all(|report| report.failures.is_empty()),
            "a shadow decider should fail no attempt"
        );
        assert_eq!(
            reports
                .iter()
                .flat_map(|report| report.phase_changes.clone())
                .collect::<Vec<_>>(),
            reports_without
                .iter()
                .flat_map(|report| report.phase_changes.clone())
                .collect::<Vec<_>>()
        );
    }
    // Assert: one shadow call per decision, stored once it answers, and charged either way.
    let (decisions, _) = decided(&without);
    let calls = shadow_calls(&reports_with);
    assert_eq!(calls.len(), decisions.len(), "one shadow call per decision");
    assert!(
        reports_without
            .iter()
            .all(|report| report.shadows.is_empty())
    );
    assert!(
        calls
            .iter()
            .all(|call| matches!(call.outcome, ShadowOutcome::Stored { .. })),
        "{calls:?}"
    );
    assert!(
        shadow_calls(&reports_failing)
            .iter()
            .all(|call| matches!(call.outcome, ShadowOutcome::Failed(_))
                && call.charged == SHADOW_ESTIMATE),
        "{reports_failing:?}"
    );
    let shadows = u64::try_from(calls.len()).expect("the count should fit");
    let charged = Cost(SHADOW_ESTIMATE.0 * shadows);
    assert_eq!(spent(&with), spent_without.saturating_add(charged));
    assert_eq!(spent(&failing), spent_without.saturating_add(charged));
    // Assert: the shadow records are run artifacts, out of the audit trail.
    assert_eq!(shadow_keys(&without), Vec::<String>::new());
    assert_eq!(shadow_keys(&failing), Vec::<String>::new());
    assert_eq!(
        shadow_keys(&with),
        decisions
            .iter()
            .map(|decision| layout::shadow(&run_id(), decision.seq, decision.gate()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(with.trail.keys(), without.trail.keys());
}

#[test]
fn a_shadow_record_names_the_provider_the_model_version_the_rubric_and_the_cache_key() {
    // Arrange
    let harness = harness(shadow_everywhere());

    // Act
    run(&harness);

    // Assert: the record of the triage decision and its shadow pair by `seq`.
    let (decisions, _) = decided(&harness);
    let triage = decisions
        .iter()
        .find(|decision| decision.gate() == Gate::Triage)
        .expect("the run should have a triage decision");
    let record = harness
        .artifacts
        .json(&layout::shadow(&run_id(), triage.seq, Gate::Triage));
    let provider = ProviderRef::new(
        SYSTEM_ONE_PROVIDER,
        "@cf/cloudflare/clef-flash",
        SHADOW_MODEL_VERSION,
    );
    assert_eq!(record["run_id"], json!(run_id()));
    assert_eq!(record["seq"], json!(triage.seq));
    assert_eq!(record["gate"], json!("triage"));
    assert_eq!(record["rubric_version"], json!(triage.rubric.version));
    assert_eq!(record["provider"], json!(provider));
    assert!(record["answered_at"].is_u64(), "{record}");
    let cache_key = record["cache_key"].as_str().expect("a cache key");
    assert_eq!(cache_key.len(), 64, "a SHA-256 in hexadecimal");
    assert_ne!(
        cache_key, triage.cache_key,
        "the cache key names the provider of the answers"
    );
    assert_eq!(
        record["answers"][0],
        json!({
            "question": "TRIAGE-01",
            "blocking": false,
            "kind": "predicate",
            "expected": false,
            "response": {"status": "answered", "answer": true, "confidence": 0.9}
        })
    );
    assert!(record.get("verdict").is_none() && record.get("band").is_none());
    // Assert: the request names the model and asks each predicate as a `noul` question.
    let requests = harness.shadow.requests.borrow();
    assert_eq!(requests[0].model, SystemOneModel::ClefFlash);
    assert_eq!(requests[0].body["model"], "clef-flash");
    assert_eq!(
        requests[0].body["questions"]["TRIAGE-01"]["type"],
        json!("noul")
    );
}

#[test]
fn a_shadow_record_that_r2_does_not_take_fails_nothing() {
    // Arrange: R2 refuses every write under `runs/<run_id>/shadow/`.
    let without = harness(Deciders::default());
    let harness = harness(shadow_everywhere());
    harness
        .artifacts
        .refused
        .borrow_mut()
        .push(format!("runs/{}/shadow/", run_id()));

    // Act
    run(&without);
    let reports = run(&harness);

    // Assert
    let calls = shadow_calls(&reports);
    assert!(!calls.is_empty());
    assert!(
        calls.iter().all(|call| matches!(
            &call.outcome,
            ShadowOutcome::Unstored { key, error }
                if key.contains("/shadow/") && error.contains("R2 is down")
        )),
        "{calls:?}"
    );
    assert!(reports.iter().all(|report| report.failures.is_empty()));
    assert_eq!(decided(&harness), decided(&without));
    let snapshot = harness.snapshot();
    assert_eq!(snapshot.run.map(|run| run.phase()), Some(Phase::Delivered));
}

#[test]
fn a_shadow_decider_that_refuses_a_rubric_sends_nothing_and_charges_nothing() {
    // Arrange: a plan rubric with a score question, which the System One decider cannot send.
    let without = harness(Deciders::default());
    let mut harness = harness(Deciders {
        plan: shadow_everywhere().plan,
        ..Deciders::default()
    });
    let mut plan = harness
        .settings
        .rubrics
        .plan
        .clone()
        .expect("the tests have a plan rubric");
    plan.questions.push(
        serde_json::from_value(json!({
            "id": "PLAN-13", "text": "Is the plan easy to review?", "kind": "score",
            "min_score": 3, "blocking": false
        }))
        .expect("a score question"),
    );
    harness.settings.rubrics.plan = Some(plan.clone());
    let mut without = without;
    without.settings.rubrics.plan = Some(plan);

    // Act
    run(&without);
    let reports = run(&harness);

    // Assert
    let calls = shadow_calls(&reports);
    let [call] = calls.as_slice() else {
        panic!("the plan gate should decide once: {calls:?}");
    };
    assert_eq!(call.gate, Gate::Plan);
    assert_eq!(call.charged, Cost::ZERO);
    assert!(
        matches!(&call.outcome, ShadowOutcome::Refused(reason) if reason.contains("PLAN-13 is a score question")),
        "{call:?}"
    );
    assert!(harness.shadow.requests.borrow().is_empty(), "nothing sent");
    assert_eq!(
        harness.snapshot().run.map(|run| run.spent()),
        without.snapshot().run.map(|run| run.spent())
    );
}

#[test]
fn the_kill_switch_holds_a_shadow_call_and_its_charge() {
    // Arrange: a shadow decider on triage. In the first wake, the switch is read at the start of
    // the wake, then before the deciding call, then before the shadow call: on for the last one.
    let without = harness(Deciders::default());
    let harness = harness(Deciders {
        triage: shadow_everywhere().triage,
        ..Deciders::default()
    });
    run(&without);
    harness.start(config());
    harness
        .switch
        .script([Ok(KillSwitch::Off), Ok(KillSwitch::Off), Ok(KillSwitch::On)]);

    // Act
    let reports = harness.run_to_rest();

    // Assert: the triage gate decided, the shadow call was not sent, and nothing was charged for it.
    let calls = shadow_calls(&reports);
    let [call] = calls.as_slice() else {
        panic!("the triage gate should decide once: {calls:?}");
    };
    assert_eq!((call.gate, call.charged), (Gate::Triage, Cost::ZERO));
    assert_eq!(call.outcome, ShadowOutcome::Held);
    assert!(harness.shadow.requests.borrow().is_empty(), "nothing sent");
    assert_eq!(decided(&harness), decided(&without));
    assert_eq!(
        harness.snapshot().run.map(|run| run.spent()),
        without.snapshot().run.map(|run| run.spent())
    );
}

#[test]
fn the_estimate_of_a_decision_holds_the_largest_shadow_estimate() {
    // Arrange: a budget that holds the deciding call of triage, 10, and not its shadow call.
    let harness = harness(Deciders {
        triage: GateDeciders {
            shadow: Some(ShadowSettings {
                model: SystemOneModel::Clef,
                estimate: Cost(1_000),
            }),
            ..GateDeciders::default()
        },
        ..Deciders::default()
    });
    let mut config = config();
    config.limits = Limits {
        budget: Cost(100),
        ..config.limits
    };

    // Act
    harness.start(config);
    harness.run_to_rest();

    // Assert: the run stops on its budget before any call of a decider.
    assert!(harness.shadow.requests.borrow().is_empty());
    let run = harness.snapshot().run.expect("the run should exist");
    assert_eq!(run.phase(), Phase::Escalated(EscalationReason::Budget));
    assert_eq!(
        run.spent(),
        Cost::ZERO,
        "no call is made, so none is charged"
    );
}
