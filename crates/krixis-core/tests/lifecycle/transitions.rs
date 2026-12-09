// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! One test per transition of the state diagram of section 6. The edges that leave the `Active
//! states` box are tested from each active state where the prose of section 6 applies them.

use krixis_core::decision::{TriageVerdict, Verdict};
use krixis_core::gate::{
    CriticOutcome, Gate, HardGate, HardGateOutcome, PlanOutcome, PolicyVerdict, PrReviewOutcome,
    Track, TriageOutcome, WatchdogOutcome,
};
use krixis_core::id::{CommandId, Login, PatchHash, ToolCallId};
use krixis_core::run::{
    ActivePhase, Agent, AgentStep, Artifact, CloseReason, Command, DeciderRequest,
    EscalationReason, Event, EventKind, GitHubWrite, KillSwitch, PatchInfo, Paused, PendingStatus,
    Phase, Request, Resumer, Run, RunConfig, SandboxReply, SandboxRequest, Start, Timer, ToolCall,
    TransitionError, transition,
};
use krixis_core::units::{Cost, DurationMs, Timestamp};
use similar_asserts::assert_eq;

use super::harness::{
    BUDGET, ESTIMATES, Harness, KILL_SWITCH_INTERVAL, MAX_DURATION, REQUESTER, RETRIES,
    RETRY_DELAY, config, limits, patch_hash, pr_review, record, triage, watchdog,
};

/// The awaited commands among `commands`.
fn calls(commands: &[Command]) -> Vec<Command> {
    commands
        .iter()
        .filter(|command| command.id().is_some())
        .cloned()
        .collect()
}

fn escalated(reason: EscalationReason) -> Phase {
    Phase::Escalated(reason)
}

// [*] --> Triage

#[test]
fn intent_received_creates_the_run_in_triage() {
    let (harness, commands) = Harness::start(config(false));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Triage));
    assert_eq!(
        commands,
        vec![
            Command::SetTimer {
                timer: Timer::Duration,
                due: harness.now.saturating_add(MAX_DURATION),
            },
            Command::CallDecider {
                id: CommandId(1),
                request: DeciderRequest::Triage,
            },
            Command::UpdateRunIndex {
                phase: Phase::Active(ActivePhase::Triage),
                revision: 1,
                changed_at: harness.now,
            },
        ]
    );
}

#[test]
fn an_event_before_the_run_exists_is_rejected() {
    let mut harness = Harness::at(ActivePhase::Triage);
    let input = harness.input(Event::LabelRemoved);

    assert_eq!(
        transition(None, &input),
        Err(TransitionError::NotStarted(EventKind::LabelRemoved))
    );
}

#[test]
fn a_second_intent_is_rejected() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let start = Start {
        run_id: harness.run().run_id().clone(),
        requester: Login::new(REQUESTER),
        config: config(false),
    };

    assert_eq!(
        harness.send(Event::IntentReceived(start)),
        Err(TransitionError::AlreadyStarted)
    );
}

// Triage --> Planning: light or full

#[test]
fn triage_light_moves_to_planning_on_the_light_track() {
    let mut harness = Harness::at(ActivePhase::Triage);

    let commands = harness.decide(triage(TriageOutcome::Light));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Planning));
    assert_eq!(harness.run().track(), Some(Track::Light));
    assert_eq!(harness.run().plan_attempts(), 1);
    assert_eq!(
        calls(&commands),
        vec![Command::CallModel {
            id: CommandId(2),
            agent: Agent::Architect,
        }]
    );
}

#[test]
fn triage_full_moves_to_planning_on_the_full_track_and_keeps_the_security_mark() {
    let mut harness = Harness::at(ActivePhase::Triage);

    harness.decide(Verdict::Triage(TriageVerdict {
        outcome: TriageOutcome::Full,
        security_mark: true,
    }));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Planning));
    assert_eq!(harness.run().track(), Some(Track::Full));
    assert!(
        harness.run().security_mark(),
        "the security mark should be kept"
    );
}

// Planning --> PlanGate: plan written

#[test]
fn planning_moves_to_plan_gate_once_the_plan_is_stored() {
    let mut harness = Harness::at(ActivePhase::Planning);

    let commands = harness.model(AgentStep::PlanWritten);
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Planning));
    assert_eq!(
        calls(&commands),
        vec![Command::WriteArtifact {
            id: CommandId(3),
            artifact: Artifact::Plan { attempt: 1 },
        }]
    );
    let commands = harness.written();

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::PlanGate));
    assert_eq!(
        calls(&commands),
        vec![Command::CallDecider {
            id: CommandId(4),
            request: DeciderRequest::Plan { attempt: 1 },
        }]
    );
}

// PlanGate --> Planning: revise, attempts left

#[test]
fn plan_gate_revise_with_attempts_left_moves_back_to_planning() {
    let mut harness = Harness::at(ActivePhase::PlanGate);

    harness.decide(Verdict::Plan(PlanOutcome::Revise));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Planning));
    assert_eq!(harness.run().plan_attempts(), 2);
}

// PlanGate --> Coding: pass

#[test]
fn plan_gate_pass_moves_to_coding() {
    let mut harness = Harness::at(ActivePhase::PlanGate);

    let commands = harness.decide(Verdict::Plan(PlanOutcome::Pass));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(
        calls(&commands),
        vec![Command::CallModel {
            id: CommandId(5),
            agent: Agent::Coder,
        }]
    );
}

// Coding --> HardGates: new patch

#[test]
fn coding_moves_to_hard_gates_with_a_new_patch() {
    let mut harness = Harness::at(ActivePhase::Coding);

    let commands = harness.model(AgentStep::CodeWritten);
    assert_eq!(
        calls(&commands),
        vec![Command::CallSandbox {
            id: CommandId(6),
            request: SandboxRequest::Patch { iteration: 1 },
        }]
    );
    let patch = harness.new_patch();
    let commands = harness.sandbox(patch);

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::HardGates));
    assert_eq!(harness.run().iterations(), 1);
    assert_eq!(
        calls(&commands),
        vec![Command::CallSandbox {
            id: CommandId(7),
            request: SandboxRequest::HardGate(HardGate::Format),
        }]
    );
}

// HardGates --> Coding: fail, rounds left

#[test]
fn hard_gates_fail_with_rounds_left_moves_back_to_coding() {
    let mut harness = Harness::at(ActivePhase::HardGates);

    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(harness.run().remediation_rounds(), 1);
}

#[test]
fn a_failed_final_diff_moves_back_to_coding_after_the_sandbox_gates() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.model(AgentStep::CodeWritten);
    harness.sandbox(SandboxReply::Patch(PatchInfo {
        hash: patch_hash(200),
        final_diff: HardGateOutcome::Fail,
    }));

    harness.pass_hard_gates();

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(harness.run().remediation_rounds(), 1);
}

// HardGates --> CriticReview: pass, no fix asked yet

#[test]
fn hard_gates_pass_before_any_fix_moves_to_critic_review() {
    let mut harness = Harness::at(ActivePhase::HardGates);

    let mut requests = vec![harness.sent().1];
    for _ in 1..HardGate::SANDBOX.len() {
        harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));
        requests.push(harness.sent().1);
    }
    let commands = harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));

    let expected: Vec<Request> = HardGate::SANDBOX
        .into_iter()
        .map(|gate| Request::Sandbox(SandboxRequest::HardGate(gate)))
        .collect();
    assert_eq!(requests, expected);
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::CriticReview));
    assert!(
        calls(&commands).iter().any(|command| matches!(
            command,
            Command::CallModel {
                agent: Agent::Critic,
                ..
            }
        )),
        "the Critic should start"
    );
}

// HardGates --> PrReviewGate: pass, after a fix

#[test]
fn hard_gates_pass_after_a_fix_moves_straight_to_the_pr_review_gate() {
    let mut harness = Harness::at(ActivePhase::PrReviewGate);
    harness.decide(pr_review(PrReviewOutcome::Fix));
    harness.model(AgentStep::CodeWritten);
    let patch = harness.new_patch();
    harness.sandbox(patch);

    harness.pass_hard_gates();

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::PrReviewGate));
}

// CriticReview --> Coding: changes, rounds left

#[test]
fn critic_changes_with_rounds_left_moves_back_to_coding() {
    let mut harness = Harness::at(ActivePhase::CriticReview);

    harness.model(AgentStep::Reviewed(CriticOutcome::Changes));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(harness.run().remediation_rounds(), 1);
}

// CriticReview --> PrReviewGate: approve

#[test]
fn critic_approve_moves_to_the_pr_review_gate() {
    let mut harness = Harness::at(ActivePhase::CriticReview);

    let commands = harness.model(AgentStep::Reviewed(CriticOutcome::Approve));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::PrReviewGate));
    assert!(
        calls(&commands).iter().any(|command| matches!(
            command,
            Command::CallDecider {
                request: DeciderRequest::PrReview {
                    security_mark: false
                },
                ..
            }
        )),
        "the pull request review gate should be asked"
    );
}

// PrReviewGate --> Coding: fix, rounds left

#[test]
fn pr_review_fix_with_rounds_left_moves_back_to_coding() {
    let mut harness = Harness::at(ActivePhase::PrReviewGate);

    harness.decide(pr_review(PrReviewOutcome::Fix));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert!(harness.run().fix_requested(), "the fix should be recorded");
    assert_eq!(harness.run().remediation_rounds(), 1);
}

// PrReviewGate --> Publishing: ready or draft

#[test]
fn pr_review_ready_moves_to_publishing_for_a_ready_pull_request() {
    let mut harness = Harness::at(ActivePhase::PrReviewGate);

    let commands = harness.decide(pr_review(PrReviewOutcome::Ready));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Publishing));
    assert!(!harness.run().draft(), "the pull request should be ready");
    assert_eq!(
        calls(&commands),
        vec![Command::WriteArtifact {
            id: harness.sent_id(),
            artifact: Artifact::Patch { iteration: 1 },
        }]
    );
}

#[test]
fn pr_review_draft_moves_to_publishing_for_a_draft_pull_request() {
    let mut harness = Harness::at(ActivePhase::PrReviewGate);

    harness.decide(pr_review(PrReviewOutcome::Draft));

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Publishing));
    assert!(harness.run().draft(), "the pull request should be a draft");
}

#[test]
fn the_security_mark_caps_the_pull_request_at_a_draft() {
    let (mut harness, _) = Harness::start(config(true));
    harness.decide(Verdict::Triage(TriageVerdict {
        outcome: TriageOutcome::Full,
        security_mark: true,
    }));
    harness.walk_to(ActivePhase::PrReviewGate);
    assert_eq!(
        harness.sent().1,
        Request::Decider(DeciderRequest::PrReview {
            security_mark: true
        })
    );

    harness.decide(pr_review(PrReviewOutcome::Ready));
    harness.written();
    harness.written();

    assert_eq!(
        harness.sent().1,
        Request::GitHub(GitHubWrite::OpenPullRequest { draft: true })
    );
}

// Triage --> AwaitingHuman: clarify

#[test]
fn triage_clarify_moves_to_awaiting_human_once_the_question_is_posted() {
    let (mut harness, _) = Harness::start(config(true));

    let commands = harness.decide(triage(TriageOutcome::Clarify));
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Triage));
    assert_eq!(
        calls(&commands),
        vec![Command::WriteGitHub {
            id: CommandId(2),
            write: GitHubWrite::Question,
        }]
    );
    let commands = harness.written();

    assert_eq!(harness.phase(), Phase::AwaitingHuman);
    assert!(
        harness.run().pending().is_none(),
        "a run waiting for a human sends nothing"
    );
    assert!(
        commands.contains(&Command::SetTimer {
            timer: Timer::ClarificationDeadline,
            due: harness
                .now
                .saturating_add(RunConfig::DEFAULT_CLARIFICATION_DEADLINE),
        }),
        "the deadline should be set"
    );
    assert!(
        commands.contains(&Command::ClearTimer {
            timer: Timer::Duration
        }),
        "the time should stop"
    );
}

// Triage --> Closed: clarify, no GitHub writes yet

#[test]
fn triage_clarify_without_github_writes_stores_the_question_and_closes_the_run() {
    let mut harness = Harness::at(ActivePhase::Triage);

    let commands = harness.decide(triage(TriageOutcome::Clarify));
    assert_eq!(
        calls(&commands),
        vec![Command::WriteArtifact {
            id: CommandId(2),
            artifact: Artifact::Question,
        }]
    );
    let commands = harness.written();

    assert_eq!(harness.phase(), Phase::Closed(CloseReason::QuestionStored));
    assert!(
        calls(&commands).is_empty(),
        "no notice is posted while GitHub writes are off"
    );
}

// Triage --> Escalated: escalate

#[test]
fn triage_escalate_escalates() {
    let mut harness = Harness::at(ActivePhase::Triage);

    harness.decide(triage(TriageOutcome::Escalate));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Triage))
    );
}

// AwaitingHuman --> Triage: requester or maintainer answers

#[test]
fn an_answer_of_the_requester_resumes_triage() {
    let mut harness = Harness::awaiting_human();

    let commands = harness.apply(Event::HumanReplied {
        author: Login::new(REQUESTER),
        rule: Resumer::Requester,
    });

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Triage));
    assert_eq!(harness.sent().1, Request::Decider(DeciderRequest::Triage));
    assert!(
        commands.contains(&Command::ClearTimer {
            timer: Timer::ClarificationDeadline
        }),
        "the deadline should be cleared"
    );
}

#[test]
fn an_answer_of_a_maintainer_resumes_triage() {
    let mut harness = Harness::awaiting_human();

    harness.apply(Event::HumanReplied {
        author: Login::new("maintainer"),
        rule: Resumer::Maintainer,
    });

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Triage));
}

#[test]
fn an_answer_of_another_author_as_the_requester_is_rejected() {
    let mut harness = Harness::awaiting_human();

    let result = harness.send(Event::HumanReplied {
        author: Login::new("stranger"),
        rule: Resumer::Requester,
    });

    assert_eq!(
        result,
        Err(TransitionError::NotRequester(Login::new("stranger")))
    );
    assert_eq!(harness.phase(), Phase::AwaitingHuman);
}

#[test]
fn triage_can_ask_again_with_a_new_deadline() {
    let mut harness = Harness::awaiting_human();
    harness.apply(Event::HumanReplied {
        author: Login::new(REQUESTER),
        rule: Resumer::Requester,
    });
    harness.advance(DurationMs(5_000));

    harness.decide(triage(TriageOutcome::Clarify));
    harness.written();

    assert_eq!(harness.phase(), Phase::AwaitingHuman);
    assert_eq!(
        harness.run().timer(Timer::ClarificationDeadline),
        Some(
            harness
                .now
                .saturating_add(RunConfig::DEFAULT_CLARIFICATION_DEADLINE)
        )
    );
}

// AwaitingHuman --> Closed: deadline passed, or label removed

#[test]
fn the_deadline_closes_an_unanswered_run() {
    let mut harness = Harness::awaiting_human();

    let commands = harness.fire(Timer::ClarificationDeadline);

    assert_eq!(harness.phase(), Phase::Closed(CloseReason::Unanswered));
    assert_eq!(
        calls(&commands),
        vec![Command::WriteGitHub {
            id: harness.sent_id(),
            write: GitHubWrite::Notice {
                phase: Phase::Closed(CloseReason::Unanswered),
            },
        }]
    );
}

#[test]
fn removing_the_label_closes_a_run_awaiting_a_human() {
    let mut harness = Harness::awaiting_human();

    let commands = harness.apply(Event::LabelRemoved);

    assert_eq!(harness.phase(), Phase::Closed(CloseReason::LabelRemoved));
    assert!(
        commands.contains(&Command::ClearTimer {
            timer: Timer::ClarificationDeadline
        }),
        "the deadline should be cleared"
    );
}

// AwaitingHuman --> Suspended: deadline passed, kill switch on

#[test]
fn the_deadline_with_the_kill_switch_on_suspends_the_run() {
    let mut harness = Harness::awaiting_human();
    harness.kill_switch = KillSwitch::On;

    harness.fire(Timer::ClarificationDeadline);

    assert_eq!(harness.phase(), Phase::Suspended(Paused::AwaitingHuman));
    assert_eq!(
        harness.run().timer(Timer::KillSwitch),
        Some(harness.now.saturating_add(KILL_SWITCH_INTERVAL))
    );
}

#[test]
fn a_comment_does_not_resume_a_suspended_run() {
    let mut harness = Harness::awaiting_human();
    harness.kill_switch = KillSwitch::On;
    harness.fire(Timer::ClarificationDeadline);

    let commands = harness.apply(Event::HumanReplied {
        author: Login::new(REQUESTER),
        rule: Resumer::Requester,
    });

    assert!(commands.is_empty(), "the comment should change nothing");
    assert_eq!(harness.phase(), Phase::Suspended(Paused::AwaitingHuman));
}

// PlanGate --> Escalated: escalate, or revise with no attempts left

#[test]
fn plan_gate_escalate_escalates() {
    let mut harness = Harness::at(ActivePhase::PlanGate);

    harness.decide(Verdict::Plan(PlanOutcome::Escalate));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Plan))
    );
}

#[test]
fn plan_gate_revise_on_the_last_attempt_escalates() {
    let mut harness = Harness::at(ActivePhase::PlanGate);
    harness.decide(Verdict::Plan(PlanOutcome::Revise));
    harness.model(AgentStep::PlanWritten);
    harness.written();
    assert_eq!(
        harness.sent().1,
        Request::Decider(DeciderRequest::Plan { attempt: 2 })
    );

    harness.decide(Verdict::Plan(PlanOutcome::Revise));

    assert_eq!(harness.phase(), escalated(EscalationReason::PlanAttempts));
    assert_eq!(harness.run().plan_attempts(), 2);
}

#[test]
fn one_plan_attempt_escalates_on_the_first_revise() {
    let mut run_config = config(false);
    run_config.limits = limits(1, 3);
    let mut harness = Harness::at_with(run_config, ActivePhase::PlanGate);

    harness.decide(Verdict::Plan(PlanOutcome::Revise));

    assert_eq!(harness.phase(), escalated(EscalationReason::PlanAttempts));
}

// Coding --> Escalated: sterile loop

#[test]
fn a_patch_equal_to_an_earlier_one_escalates_as_a_sterile_loop() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.model(AgentStep::CodeWritten);
    let first = harness.new_patch();
    harness.sandbox(first);
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));
    harness.model(AgentStep::CodeWritten);
    let second = harness.new_patch();
    harness.sandbox(second);
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));
    harness.model(AgentStep::CodeWritten);

    // A, B, A: any earlier iteration counts, not only the last one.
    harness.sandbox(first);

    assert_eq!(harness.phase(), escalated(EscalationReason::SterileLoop));
}

#[test]
fn an_empty_patch_escalates_as_a_sterile_loop() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.model(AgentStep::CodeWritten);

    harness.sandbox(SandboxReply::Patch(PatchInfo {
        hash: PatchHash::EMPTY,
        final_diff: HardGateOutcome::Pass,
    }));

    assert_eq!(harness.phase(), escalated(EscalationReason::SterileLoop));
    assert_eq!(harness.run().iterations(), 0);
}

// HardGates --> Escalated: fail, no rounds left

#[test]
fn hard_gates_fail_with_no_rounds_left_escalates() {
    let mut run_config = config(false);
    run_config.limits = limits(2, 0);
    let mut harness = Harness::at_with(run_config, ActivePhase::HardGates);

    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::RemediationRounds)
    );
}

#[test]
fn the_last_remediation_round_still_goes_back_to_coding() {
    let mut harness = Harness::at(ActivePhase::HardGates);
    for round in 1..=3 {
        harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));
        assert_eq!(
            harness.phase(),
            Phase::Active(ActivePhase::Coding),
            "round {round} should be left"
        );
        harness.model(AgentStep::CodeWritten);
        let patch = harness.new_patch();
        harness.sandbox(patch);
    }

    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Fail));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::RemediationRounds)
    );
    assert_eq!(harness.run().remediation_rounds(), 3);
}

// CriticReview --> Escalated: changes, no rounds left

#[test]
fn critic_changes_with_no_rounds_left_escalates() {
    let mut run_config = config(false);
    run_config.limits = limits(2, 0);
    let mut harness = Harness::at_with(run_config, ActivePhase::CriticReview);

    harness.model(AgentStep::Reviewed(CriticOutcome::Changes));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::RemediationRounds)
    );
}

// PrReviewGate --> Escalated: escalate, or fix with no rounds left

#[test]
fn pr_review_escalate_escalates() {
    let mut harness = Harness::at(ActivePhase::PrReviewGate);

    harness.decide(pr_review(PrReviewOutcome::Escalate));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::PrReview))
    );
}

#[test]
fn pr_review_fix_with_no_rounds_left_escalates() {
    let mut run_config = config(false);
    run_config.limits = limits(2, 0);
    let mut harness = Harness::at_with(run_config, ActivePhase::PrReviewGate);

    harness.decide(pr_review(PrReviewOutcome::Fix));

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::RemediationRounds)
    );
}

// Publishing --> Delivered: patch stored, pull request opened

#[test]
fn publishing_without_github_writes_delivers_once_the_patch_is_stored() {
    let mut harness = Harness::at(ActivePhase::Publishing);

    let commands = harness.written();

    assert_eq!(harness.phase(), Phase::Delivered);
    assert!(calls(&commands).is_empty(), "nothing is written to GitHub");
}

#[test]
fn publishing_with_github_writes_pushes_to_the_fork_then_opens_the_pull_request() {
    let mut harness = Harness::at_with(config(true), ActivePhase::Publishing);

    harness.written();
    assert_eq!(harness.sent().1, Request::GitHub(GitHubWrite::PushToFork));
    harness.written();
    assert_eq!(
        harness.sent().1,
        Request::GitHub(GitHubWrite::OpenPullRequest { draft: false })
    );
    let commands = harness.written();

    assert_eq!(harness.phase(), Phase::Delivered);
    assert!(
        calls(&commands).is_empty(),
        "a delivered run posts no notice"
    );
}

// Active --> Escalated: budget, duration or command retries spent

/// The active states whose pending command is metered once the walk reaches them.
const METERED: [ActivePhase; 7] = [
    ActivePhase::Triage,
    ActivePhase::Planning,
    ActivePhase::PlanGate,
    ActivePhase::Coding,
    ActivePhase::HardGates,
    ActivePhase::CriticReview,
    ActivePhase::PrReviewGate,
];

#[test]
fn every_active_state_with_a_metered_call_escalates_when_the_budget_would_be_passed() {
    for phase in METERED {
        let mut harness = Harness::at(phase);
        harness.fail();
        harness.estimates.model_call = BUDGET;
        harness.estimates.decider_call = BUDGET;
        harness.estimates.sandbox_call = BUDGET;

        let commands = harness.fire(Timer::Retry);

        assert_eq!(
            harness.phase(),
            escalated(EscalationReason::Budget),
            "from {}",
            phase.name()
        );
        assert!(
            calls(&commands).is_empty(),
            "the call should not be made from {}",
            phase.name()
        );
    }
}

#[test]
fn publishing_without_github_writes_makes_no_metered_call() {
    let mut harness = Harness::at(ActivePhase::Publishing);
    harness.estimates.sandbox_call = BUDGET;

    harness.written();

    assert_eq!(harness.phase(), Phase::Delivered);
}

#[test]
fn a_call_whose_estimate_reaches_the_budget_exactly_is_made() {
    let mut harness = Harness::at(ActivePhase::Planning);
    // The reply of the model call is charged its estimate before the tool call is checked.
    let spent = harness.run().spent().saturating_add(ESTIMATES.model_call);
    harness.estimates.sandbox_call = Cost(BUDGET.0 - spent.0);

    harness.model(AgentStep::ToolCalls(vec![ToolCall {
        id: ToolCallId::new("read"),
        policy: PolicyVerdict::Allow,
    }]));
    assert_eq!(
        harness.sent().1,
        Request::Sandbox(SandboxRequest::Tool {
            call: ToolCallId::new("read")
        })
    );

    // The tool call reports no usage: its estimate brings the cost spent to the budget, and no call
    // fits after it.
    harness.estimates.model_call = Cost(1);
    harness.sandbox(SandboxReply::Tool);

    assert_eq!(harness.run().spent(), BUDGET);
    assert_eq!(harness.phase(), escalated(EscalationReason::Budget));
}

#[test]
fn every_active_state_escalates_when_the_duration_runs_out() {
    for phase in ActivePhase::ALL {
        let mut harness = Harness::at(phase);
        harness.advance(MAX_DURATION);

        harness.fire(Timer::Duration);

        assert_eq!(
            harness.phase(),
            escalated(EscalationReason::Duration),
            "from {}",
            phase.name()
        );
    }
}

#[test]
fn a_duration_timer_that_fires_early_is_set_again() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let start = harness
        .run()
        .timer(Timer::Duration)
        .expect("the duration timer should be set");

    let commands = harness.apply(Event::TimerFired {
        timer: Timer::Duration,
    });

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(
        commands,
        vec![Command::SetTimer {
            timer: Timer::Duration,
            due: start
        }]
    );
}

#[test]
fn every_active_state_escalates_when_the_command_retries_run_out() {
    for phase in ActivePhase::ALL {
        let mut harness = Harness::at(phase);
        let id = harness.sent_id();
        for failure in 1..=RETRIES {
            harness.fail();
            assert_eq!(
                harness.run().pending().map(|pending| pending.status),
                Some(PendingStatus::Retrying),
                "failure {failure} from {} should be retried",
                phase.name()
            );
            let commands = harness.fire(Timer::Retry);
            assert_eq!(
                calls(&commands).first().and_then(Command::id),
                Some(id),
                "a retry keeps the id"
            );
        }

        harness.fail();

        assert_eq!(
            harness.phase(),
            escalated(EscalationReason::CommandRetries),
            "from {}",
            phase.name()
        );
    }
}

#[test]
fn each_retry_waits_twice_as_long() {
    let mut harness = Harness::at(ActivePhase::Coding);

    harness.fail();
    assert_eq!(
        harness.run().timer(Timer::Retry),
        Some(harness.now.saturating_add(RETRY_DELAY))
    );
    harness.fire(Timer::Retry);

    harness.fail();

    assert_eq!(
        harness.run().timer(Timer::Retry),
        Some(harness.now.saturating_add(DurationMs(RETRY_DELAY.0 * 2)))
    );
}

// Active --> Closed: label removed

#[test]
fn removing_the_label_closes_every_active_state() {
    for phase in ActivePhase::ALL {
        let mut harness = Harness::at_with(config(true), phase);

        let commands = harness.apply(Event::LabelRemoved);

        assert_eq!(
            harness.phase(),
            Phase::Closed(CloseReason::LabelRemoved),
            "from {}",
            phase.name()
        );
        assert!(
            calls(&commands).iter().all(|command| matches!(
                command,
                Command::WriteGitHub {
                    write: GitHubWrite::Notice { .. },
                    ..
                }
            )),
            "only the notice is sent from {}",
            phase.name()
        );
    }
}

// Active --> Suspended: kill switch on

/// The active states whose pending command checks the kill switch, with GitHub writes on.
const GATED: [ActivePhase; 7] = [
    ActivePhase::Triage,
    ActivePhase::Planning,
    ActivePhase::PlanGate,
    ActivePhase::Coding,
    ActivePhase::CriticReview,
    ActivePhase::PrReviewGate,
    ActivePhase::Publishing,
];

#[test]
fn the_kill_switch_suspends_every_active_state_before_a_gated_command() {
    for phase in GATED {
        let mut harness = Harness::at_with(config(true), phase);
        if phase == ActivePhase::Publishing {
            // The patch is stored first: the next command is the push to the fork.
            harness.written();
        }
        harness.fail();
        harness.kill_switch = KillSwitch::On;

        let commands = harness.fire(Timer::Retry);

        assert_eq!(
            harness.phase(),
            Phase::Suspended(Paused::Active(phase)),
            "from {}",
            phase.name()
        );
        assert!(
            calls(&commands).is_empty(),
            "the command should be held from {}",
            phase.name()
        );
        assert_eq!(
            harness.run().pending().map(|pending| pending.status),
            Some(PendingStatus::Held)
        );
        assert!(
            commands.contains(&Command::ClearTimer {
                timer: Timer::Duration
            }),
            "the time should stop"
        );
    }
}

#[test]
fn hard_gates_keep_running_with_the_kill_switch_on_and_suspend_at_the_critic() {
    let mut harness = Harness::at(ActivePhase::HardGates);
    harness.kill_switch = KillSwitch::On;

    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::HardGates));
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));
    harness.sandbox(SandboxReply::HardGate(HardGateOutcome::Pass));

    assert_eq!(
        harness.phase(),
        Phase::Suspended(Paused::Active(ActivePhase::CriticReview))
    );
}

// Suspended --> Active: kill switch off

#[test]
fn a_suspended_run_returns_to_the_state_it_left_and_sends_the_held_command() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.fail();
    harness.kill_switch = KillSwitch::On;
    harness.fire(Timer::Retry);
    let held = harness
        .run()
        .pending()
        .expect("the command should be held")
        .id;

    harness.kill_switch = KillSwitch::Off;
    let commands = harness.fire(Timer::KillSwitch);

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(
        calls(&commands),
        vec![Command::CallModel {
            id: held,
            agent: Agent::Coder,
        }]
    );
    assert!(
        harness.run().timer(Timer::Duration).is_some(),
        "the time should count again"
    );
}

#[test]
fn a_suspended_run_checks_the_kill_switch_again_while_it_is_on() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.fail();
    harness.kill_switch = KillSwitch::On;
    harness.fire(Timer::Retry);

    let commands = harness.fire(Timer::KillSwitch);

    assert_eq!(
        harness.phase(),
        Phase::Suspended(Paused::Active(ActivePhase::Coding))
    );
    assert_eq!(
        commands,
        vec![Command::SetTimer {
            timer: Timer::KillSwitch,
            due: harness.now.saturating_add(KILL_SWITCH_INTERVAL),
        }]
    );
}

#[test]
fn removing_the_label_closes_a_suspended_run() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.fail();
    harness.kill_switch = KillSwitch::On;
    harness.fire(Timer::Retry);
    harness.kill_switch = KillSwitch::Off;

    harness.apply(Event::LabelRemoved);

    assert_eq!(harness.phase(), Phase::Closed(CloseReason::LabelRemoved));
    assert!(
        harness.run().pending().is_none(),
        "the held command is dropped"
    );
}

// Suspended --> AwaitingHuman: kill switch off, new deadline

#[test]
fn a_suspended_run_returns_to_awaiting_human_with_a_new_deadline() {
    let mut harness = Harness::awaiting_human();
    harness.kill_switch = KillSwitch::On;
    harness.fire(Timer::ClarificationDeadline);
    harness.kill_switch = KillSwitch::Off;

    let commands = harness.fire(Timer::KillSwitch);

    assert_eq!(harness.phase(), Phase::AwaitingHuman);
    assert!(
        commands.contains(&Command::SetTimer {
            timer: Timer::ClarificationDeadline,
            due: harness
                .now
                .saturating_add(RunConfig::DEFAULT_CLARIFICATION_DEADLINE),
        }),
        "the new deadline should be set"
    );
}

// Delivered, Escalated, Closed --> [*]

#[test]
fn a_terminal_state_ignores_comments_and_label_removal() {
    let mut harness = Harness::at(ActivePhase::Triage);
    harness.decide(triage(TriageOutcome::Escalate));

    for event in [
        Event::LabelRemoved,
        Event::HumanReplied {
            author: Login::new(REQUESTER),
            rule: Resumer::Requester,
        },
    ] {
        assert_eq!(harness.send(event), Ok(vec![]));
        assert_eq!(
            harness.phase(),
            escalated(EscalationReason::Gate(Gate::Triage))
        );
    }
}

#[test]
fn a_terminal_run_charges_the_result_in_flight_and_drops_the_rest() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let in_flight = harness.sent_id();
    harness.apply(Event::LabelRemoved);
    let spent = harness.run().spent();

    let commands = harness.apply(Event::ModelReplied {
        command: in_flight,
        cost: Some(Cost(7)),
        step: AgentStep::CodeWritten,
    });

    assert!(commands.is_empty(), "the result should be dropped");
    assert_eq!(harness.run().spent(), spent.saturating_add(Cost(7)));
    assert_eq!(harness.phase(), Phase::Closed(CloseReason::LabelRemoved));
    assert_eq!(
        harness.send(Event::WriteDone { command: in_flight }),
        Err(TransitionError::UnexpectedCommand(in_flight)),
        "a second result of the same command should be rejected"
    );
}

#[test]
fn an_escalated_run_holds_its_notice_until_the_kill_switch_is_off() {
    let mut harness = Harness::at_with(config(true), ActivePhase::PlanGate);
    harness.kill_switch = KillSwitch::On;

    let commands = harness.decide(Verdict::Plan(PlanOutcome::Escalate));
    assert!(calls(&commands).is_empty(), "the notice should be held");
    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Plan))
    );

    harness.fire(Timer::KillSwitch);
    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Plan))
    );
    harness.kill_switch = KillSwitch::Off;
    let commands = harness.fire(Timer::KillSwitch);
    assert_eq!(
        calls(&commands),
        vec![Command::WriteGitHub {
            id: harness.sent_id(),
            write: GitHubWrite::Notice {
                phase: escalated(EscalationReason::Gate(Gate::Plan)),
            },
        }]
    );
    harness.written();

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Plan))
    );
    assert!(harness.run().pending().is_none(), "the notice is posted");
}

#[test]
fn a_terminal_run_drops_its_notice_when_the_retries_run_out() {
    let mut harness = Harness::at_with(config(true), ActivePhase::Triage);
    harness.decide(triage(TriageOutcome::Escalate));

    for _ in 0..RETRIES {
        harness.fail();
        harness.fire(Timer::Retry);
    }
    harness.fail();

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Triage))
    );
    assert!(harness.run().pending().is_none(), "the notice is dropped");
}

// Tool calls inside an agent's state.

#[test]
fn tool_calls_run_one_by_one_through_the_policy_verdicts() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let tool = |id: &str, policy| ToolCall {
        id: ToolCallId::new(id),
        policy,
    };

    harness.model(AgentStep::ToolCalls(vec![
        tool("denied", PolicyVerdict::Deny),
        tool("allowed", PolicyVerdict::Allow),
        tool("reviewed", PolicyVerdict::Review),
        tool("refused", PolicyVerdict::Review),
    ]));
    assert_eq!(
        harness.sent().1,
        Request::Sandbox(SandboxRequest::Tool {
            call: ToolCallId::new("allowed")
        })
    );
    harness.sandbox(SandboxReply::Tool);
    assert_eq!(
        harness.sent().1,
        Request::Decider(DeciderRequest::ToolWatchdog {
            call: ToolCallId::new("reviewed")
        })
    );
    harness.decide(watchdog(WatchdogOutcome::Allow));
    assert_eq!(
        harness.sent().1,
        Request::Sandbox(SandboxRequest::Tool {
            call: ToolCallId::new("reviewed")
        })
    );
    harness.sandbox(SandboxReply::Tool);
    harness.decide(watchdog(WatchdogOutcome::Deny));

    assert_eq!(harness.sent().1, Request::Model(Agent::Coder));
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
}

// Rejected events.

#[test]
fn a_result_of_another_command_is_rejected() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let stale = CommandId(1);

    let result = harness.send(Event::ModelReplied {
        command: stale,
        cost: None,
        step: AgentStep::CodeWritten,
    });

    assert_eq!(result, Err(TransitionError::UnexpectedCommand(stale)));
}

#[test]
fn a_decision_of_another_gate_is_rejected() {
    let mut harness = Harness::at(ActivePhase::PlanGate);
    let command = harness.sent_id();

    let result = harness.send(Event::DecisionMade {
        command,
        cost: None,
        record: Box::new(record(triage(TriageOutcome::Light))),
    });

    assert_eq!(result, Err(TransitionError::ResultMismatch(command)));
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::PlanGate));
}

#[test]
fn an_end_of_turn_of_another_agent_is_rejected() {
    let mut harness = Harness::at(ActivePhase::Planning);
    let command = harness.sent_id();

    let result = harness.send(Event::ModelReplied {
        command,
        cost: None,
        step: AgentStep::CodeWritten,
    });

    assert_eq!(result, Err(TransitionError::ResultMismatch(command)));
}

#[test]
fn a_timer_that_is_not_set_is_rejected() {
    let mut harness = Harness::at(ActivePhase::Coding);

    let result = harness.send(Event::TimerFired {
        timer: Timer::Retry,
    });

    assert_eq!(result, Err(TransitionError::TimerNotSet(Timer::Retry)));
}

#[test]
fn a_result_while_awaiting_a_human_is_rejected() {
    let mut harness = Harness::awaiting_human();

    let result = harness.send(Event::WriteDone {
        command: CommandId(2),
    });

    assert_eq!(
        result,
        Err(TransitionError::NoTransition {
            phase: "AwaitingHuman",
            event: EventKind::WriteDone,
        })
    );
}

// Budget, duration and serialization.

#[test]
fn a_result_that_reports_no_usage_is_charged_its_estimate() {
    let mut harness = Harness::at(ActivePhase::Triage);
    let before = harness.run().spent();

    harness.decide(triage(TriageOutcome::Light));

    assert_eq!(
        harness.run().spent(),
        before.saturating_add(ESTIMATES.decider_call)
    );
}

#[test]
fn the_time_spent_waiting_for_a_human_does_not_count() {
    let (mut harness, _) = Harness::start(config(true));
    harness.advance(DurationMs(1_000));
    harness.decide(triage(TriageOutcome::Clarify));
    harness.advance(DurationMs(2_000));
    harness.written();
    assert_eq!(harness.run().active_time(), DurationMs(3_000));

    harness.advance(DurationMs::from_days(3));
    harness.apply(Event::HumanReplied {
        author: Login::new(REQUESTER),
        rule: Resumer::Requester,
    });

    assert_eq!(harness.run().active_time_at(harness.now), DurationMs(3_000));
    assert_eq!(
        harness.run().timer(Timer::Duration),
        Some(
            harness
                .now
                .saturating_add(MAX_DURATION.saturating_sub(DurationMs(3_000)))
        )
    );
}

#[test]
fn a_clock_that_goes_backwards_counts_no_time() {
    let mut harness = Harness::at(ActivePhase::Coding);
    harness.now = Timestamp(0);

    harness.model(AgentStep::CodeWritten);
    harness.apply(Event::LabelRemoved);

    assert_eq!(harness.run().active_time(), DurationMs::ZERO);
}

#[test]
fn the_state_round_trips_through_json() {
    let mut harness = Harness::at_with(config(true), ActivePhase::Coding);
    harness.model(AgentStep::ToolCalls(vec![
        ToolCall {
            id: ToolCallId::new("a"),
            policy: PolicyVerdict::Review,
        },
        ToolCall {
            id: ToolCallId::new("b"),
            policy: PolicyVerdict::Allow,
        },
    ]));

    let json = serde_json::to_string(harness.run()).expect("the run should serialize");
    let back: Run = serde_json::from_str(&json).expect("the run should deserialize");

    assert_eq!(&back, harness.run());
}

// Active --> Suspended: the kill switch read on just before a sent call (issue #16)

#[test]
fn a_held_call_suspends_the_run_and_is_sent_again_when_the_switch_is_off() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let sent = harness.sent_id();
    harness.kill_switch = KillSwitch::On;

    let commands = harness.apply(Event::CommandHeld { command: sent });

    assert_eq!(
        harness.phase(),
        Phase::Suspended(Paused::Active(ActivePhase::Coding))
    );
    assert!(calls(&commands).is_empty(), "nothing is sent while held");
    assert_eq!(
        harness
            .run()
            .pending()
            .map(|pending| (pending.id, pending.status)),
        Some((sent, PendingStatus::Held))
    );
    assert!(
        commands.contains(&Command::ClearTimer {
            timer: Timer::Duration
        }),
        "the time of a held run stops"
    );
    assert_eq!(
        harness.run().timer(Timer::KillSwitch),
        Some(harness.now.saturating_add(KILL_SWITCH_INTERVAL))
    );

    harness.advance(KILL_SWITCH_INTERVAL);
    harness.kill_switch = KillSwitch::Off;
    let commands = harness.fire(Timer::KillSwitch);

    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));
    assert_eq!(
        calls(&commands),
        vec![Command::CallModel {
            id: sent,
            agent: Agent::Coder,
        }],
        "the same command is sent again"
    );

    // The same command can be held a second time.
    harness.kill_switch = KillSwitch::On;
    harness.apply(Event::CommandHeld { command: sent });
    assert_eq!(
        harness.phase(),
        Phase::Suspended(Paused::Active(ActivePhase::Coding))
    );
}

#[test]
fn a_held_call_is_refused_when_the_switch_is_off_or_the_call_is_not_gated() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let sent = harness.sent_id();

    assert_eq!(
        harness.send(Event::CommandHeld { command: sent }),
        Err(TransitionError::NoTransition {
            phase: "Coding",
            event: EventKind::CommandHeld,
        }),
        "the switch is off"
    );
    harness.kill_switch = KillSwitch::On;
    let other = CommandId(sent.0 + 1);
    assert_eq!(
        harness.send(Event::CommandHeld { command: other }),
        Err(TransitionError::UnexpectedCommand(other)),
        "another command"
    );

    let mut harness = Harness::at(ActivePhase::HardGates);
    let sent = harness.sent_id();
    harness.kill_switch = KillSwitch::On;
    assert_eq!(
        harness.send(Event::CommandHeld { command: sent }),
        Err(TransitionError::UnexpectedCommand(sent)),
        "a sandbox call does not check the switch"
    );
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::HardGates));
}

#[test]
fn a_terminal_run_holds_its_sent_notice_and_stays_terminal() {
    let mut harness = Harness::at_with(config(true), ActivePhase::Triage);
    harness.decide(triage(TriageOutcome::Escalate));
    let notice = harness.sent_id();
    harness.kill_switch = KillSwitch::On;

    harness.apply(Event::CommandHeld { command: notice });

    assert_eq!(
        harness.phase(),
        escalated(EscalationReason::Gate(Gate::Triage))
    );
    assert_eq!(
        harness.run().pending().map(|pending| pending.status),
        Some(PendingStatus::Held)
    );
    assert!(harness.run().timer(Timer::KillSwitch).is_some());
}

// Active, AwaitingHuman, Suspended --> Escalated: stuck (issue #16)

/// The row of the run index of the current state of `harness`, which a report writes again.
fn same_row(harness: &Harness) -> Vec<Command> {
    let run = harness.run();
    vec![Command::UpdateRunIndex {
        phase: run.phase(),
        revision: run.revision(),
        changed_at: run.changed_at(),
    }]
}

#[test]
fn a_report_escalates_a_run_only_once_its_earliest_timer_is_overdue_by_30_minutes() {
    let mut harness = Harness::at(ActivePhase::Coding);
    let due = harness
        .run()
        .earliest_timer()
        .expect("an active run counts its time");

    assert_eq!(harness.send(Event::StuckReported), Ok(same_row(&harness)));
    harness.now = due.saturating_add(Run::STUCK_AFTER);
    assert_eq!(
        harness.send(Event::StuckReported),
        Ok(same_row(&harness)),
        "30 minutes late is not stuck yet"
    );
    assert_eq!(harness.phase(), Phase::Active(ActivePhase::Coding));

    harness.advance(DurationMs(1));
    harness.apply(Event::StuckReported);

    assert_eq!(harness.phase(), escalated(EscalationReason::Stuck));
    assert!(
        harness.run().pending().is_none(),
        "the call in flight is dropped"
    );
    assert_eq!(
        harness.run().earliest_timer(),
        None,
        "every timer is cleared"
    );
}

#[test]
fn a_report_escalates_a_waiting_or_suspended_run_whose_timer_is_overdue() {
    let mut harness = Harness::awaiting_human();
    let deadline = harness
        .run()
        .timer(Timer::ClarificationDeadline)
        .expect("the deadline is set");
    harness.now = deadline
        .saturating_add(Run::STUCK_AFTER)
        .saturating_add(DurationMs(1));
    harness.apply(Event::StuckReported);
    assert_eq!(harness.phase(), escalated(EscalationReason::Stuck));

    let mut harness = Harness::at(ActivePhase::Coding);
    let sent = harness.sent_id();
    harness.kill_switch = KillSwitch::On;
    harness.apply(Event::CommandHeld { command: sent });
    let check = harness
        .run()
        .timer(Timer::KillSwitch)
        .expect("the check of the switch is set");
    harness.now = check
        .saturating_add(Run::STUCK_AFTER)
        .saturating_add(DurationMs(1));
    harness.apply(Event::StuckReported);
    assert_eq!(harness.phase(), escalated(EscalationReason::Stuck));
}

#[test]
fn a_long_wait_past_the_duration_limit_is_not_stuck() {
    // A run suspended for longer than its whole duration limit, plus the stuck threshold, while
    // its kill switch checks fire on time: the duration clock stopped with the run.
    let mut harness = Harness::at(ActivePhase::Coding);
    let sent = harness.sent_id();
    harness.kill_switch = KillSwitch::On;
    harness.apply(Event::CommandHeld { command: sent });
    let until = harness
        .now
        .saturating_add(MAX_DURATION)
        .saturating_add(Run::STUCK_AFTER)
        .saturating_add(DurationMs(1));
    while harness.now < until {
        harness.fire(Timer::KillSwitch);
    }
    assert_eq!(harness.run().timer(Timer::Duration), None);

    assert_eq!(harness.send(Event::StuckReported), Ok(same_row(&harness)));
    assert!(
        matches!(harness.phase(), Phase::Suspended(_)),
        "{:?}",
        harness.phase()
    );

    // A run that waits for a human, past its duration limit and the stuck threshold, but before
    // its clarification deadline.
    let mut harness = Harness::awaiting_human();
    harness.advance(
        MAX_DURATION
            .saturating_add(Run::STUCK_AFTER)
            .saturating_add(DurationMs(1)),
    );

    assert_eq!(harness.send(Event::StuckReported), Ok(same_row(&harness)));
    assert_eq!(harness.phase(), Phase::AwaitingHuman);
}

#[test]
fn a_terminal_run_ignores_a_report_but_writes_its_row_again() {
    let mut harness = Harness::at(ActivePhase::Triage);
    harness.decide(triage(TriageOutcome::Escalate));
    let escalated_at = harness.now;
    let run = harness.run().clone();
    harness.advance(DurationMs::from_days(30));

    let commands = harness.send(Event::StuckReported);

    assert_eq!(
        commands,
        Ok(vec![Command::UpdateRunIndex {
            phase: escalated(EscalationReason::Gate(Gate::Triage)),
            revision: run.revision(),
            changed_at: escalated_at,
        }]),
        "a row that a failed write left behind catches up, with the time the run entered its state"
    );
    assert_eq!(harness.run(), &run, "a terminal state is final");
}
