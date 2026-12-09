// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The transition function of the run state machine.

use super::command::{
    Agent, Artifact, Command, DeciderRequest, GitHubWrite, Request, SandboxRequest, Timer,
};
use super::error::TransitionError;
use super::event::{AgentStep, Event, Input, KillSwitch, PatchInfo, Resumer, SandboxReply, Start};
use super::state::{
    Abandoned, ActivePhase, CloseReason, EscalationReason, Paused, Pending, PendingStatus, Phase,
    Run,
};
use crate::decision::{DecisionRecord, PrReviewVerdict, TriageVerdict, Verdict};
use crate::gate::{
    CriticOutcome, Gate, HardGate, HardGateOutcome, PlanOutcome, PolicyVerdict, PrReviewOutcome,
    TriageOutcome, WatchdogOutcome,
};
use crate::id::{CommandId, Login};
use crate::units::{Cost, DurationMs, Timestamp};

/// The result of a transition: the new state of the run, and the commands to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    /// The new state of the run.
    pub state: Run,
    /// The commands to run, in order. The run's Durable Object stores them with the new state, in
    /// one transaction, before it runs them.
    pub commands: Vec<Command>,
}

/// Applies one event to a run: `(state, event) -> (state, commands)`.
///
/// `state` is `None` before the run exists: the only event that applies then is
/// [`Event::IntentReceived`], which creates the run in `Triage`. The function does no I/O, reads no
/// clock and never panics.
///
/// # Errors
///
/// Returns a [`TransitionError`] when the event has no transition from the state of the run. The
/// state is left as it was. See [the module documentation](super) for the events that are ignored
/// instead.
pub fn transition(state: Option<&Run>, input: &Input) -> Result<Transition, TransitionError> {
    let Some(run) = state else {
        return match &input.event {
            Event::IntentReceived(start) => Ok(start_run(start, input)),
            other => Err(TransitionError::NotStarted(other.kind())),
        };
    };
    let mut step = Step {
        run: run.clone(),
        input,
        commands: Vec::new(),
    };
    step.apply()?;
    Ok(step.finish(Some(run.phase)))
}

/// Creates a run in `Triage`.
fn start_run(start: &Start, input: &Input) -> Transition {
    let mut step = Step {
        run: Run::new(start),
        input,
        commands: Vec::new(),
    };
    step.start_clock();
    step.enter(ActivePhase::Triage);
    step.finish(None)
}

/// The agent that works in an active state, if any.
const fn agent_of(phase: ActivePhase) -> Option<Agent> {
    match phase {
        ActivePhase::Planning => Some(Agent::Architect),
        ActivePhase::Coding => Some(Agent::Coder),
        ActivePhase::CriticReview => Some(Agent::Critic),
        ActivePhase::Triage
        | ActivePhase::PlanGate
        | ActivePhase::HardGates
        | ActivePhase::PrReviewGate
        | ActivePhase::Publishing => None,
    }
}

/// One transition in progress: a copy of the run, changed in place, and the commands it asks for.
struct Step<'input> {
    run: Run,
    input: &'input Input,
    commands: Vec<Command>,
}

impl Step<'_> {
    fn finish(mut self, previous: Option<Phase>) -> Transition {
        let changed = previous != Some(self.run.phase);
        if changed {
            self.run.revision = self.run.revision.saturating_add(1);
            self.run.changed_at = self.input.now;
        }
        // The detector reads a run as quiet from its row of the run index. A row that a failed
        // write left behind is written again, at the same revision: the index takes it only if
        // its stored row is older (issue #74).
        if changed || matches!(self.input.event, Event::StuckReported) {
            self.commands.push(Command::UpdateRunIndex {
                phase: self.run.phase,
                revision: self.run.revision,
                changed_at: self.run.changed_at,
            });
        }
        Transition {
            state: self.run,
            commands: self.commands,
        }
    }

    fn no_transition(&self) -> TransitionError {
        TransitionError::NoTransition {
            phase: self.run.phase.name(),
            event: self.input.event.kind(),
        }
    }

    fn apply(&mut self) -> Result<(), TransitionError> {
        if matches!(self.input.event, Event::IntentReceived(_)) {
            return Err(TransitionError::AlreadyStarted);
        }
        match self.run.phase {
            Phase::Active(phase) => self.on_active(phase),
            Phase::AwaitingHuman => self.on_awaiting_human(),
            Phase::Suspended(paused) => self.on_suspended(paused),
            Phase::Delivered | Phase::Escalated(_) | Phase::Closed(_) => self.on_terminal(),
        }
    }

    // Events, by kind of state.

    fn on_active(&mut self, phase: ActivePhase) -> Result<(), TransitionError> {
        let input = self.input;
        match &input.event {
            Event::IntentReceived(_) => Err(TransitionError::AlreadyStarted),
            // A comment that arrives while the run is in another state than `AwaitingHuman` does
            // not reach the agents.
            Event::HumanReplied { .. } => Ok(()),
            Event::LabelRemoved => {
                self.end(Phase::Closed(CloseReason::LabelRemoved));
                Ok(())
            }
            Event::ModelReplied {
                command,
                cost,
                step,
            } => {
                let pending = self.take_result(*command, *cost)?;
                self.on_model_reply(phase, &pending, step)
            }
            Event::DecisionMade {
                command,
                cost,
                record,
            } => {
                let pending = self.take_result(*command, *cost)?;
                self.on_decision(phase, &pending, record)
            }
            Event::SandboxReplied {
                command,
                cost,
                reply,
            } => {
                let pending = self.take_result(*command, *cost)?;
                self.on_sandbox_reply(phase, &pending, reply)
            }
            Event::WriteDone { command } => {
                let pending = self.take_result(*command, None)?;
                self.on_written(&pending)
            }
            Event::CommandFailed { command, cost } => self.on_failure(*command, *cost),
            Event::CommandHeld { command } => self.hold_sent(*command),
            Event::StuckReported => {
                self.escalate_if_stuck();
                Ok(())
            }
            Event::TimerFired { timer } => {
                self.fire(*timer)?;
                match timer {
                    Timer::Duration => {
                        self.on_duration();
                        Ok(())
                    }
                    Timer::Retry => {
                        self.send_pending();
                        Ok(())
                    }
                    // Never set in an active state.
                    Timer::ClarificationDeadline | Timer::KillSwitch => Err(self.no_transition()),
                }
            }
        }
    }

    fn on_awaiting_human(&mut self) -> Result<(), TransitionError> {
        let input = self.input;
        match &input.event {
            Event::HumanReplied { author, rule } => {
                self.resume(author, *rule)?;
                Ok(())
            }
            Event::LabelRemoved => {
                self.end(Phase::Closed(CloseReason::LabelRemoved));
                Ok(())
            }
            Event::TimerFired { timer } => {
                self.fire(*timer)?;
                if *timer != Timer::ClarificationDeadline {
                    return Err(self.no_transition());
                }
                // The ingress drops every comment while the kill switch is on, so an answer sent
                // then never reached the run: wait for the switch, then ask again with a new
                // deadline.
                if self.input.kill_switch == KillSwitch::On {
                    self.suspend(Paused::AwaitingHuman);
                } else {
                    self.end(Phase::Closed(CloseReason::Unanswered));
                }
                Ok(())
            }
            Event::StuckReported => {
                self.escalate_if_stuck();
                Ok(())
            }
            _ => Err(self.no_transition()),
        }
    }

    fn on_suspended(&mut self, paused: Paused) -> Result<(), TransitionError> {
        let input = self.input;
        match &input.event {
            // Only the operator ends a suspension, by turning the kill switch off. A comment does
            // not.
            Event::HumanReplied { .. } => Ok(()),
            // The ingress drops every event while the kill switch is on. A removal that it let
            // through, after the switch went off, closes the run like in any other state that is
            // not terminal.
            Event::LabelRemoved => {
                self.end(Phase::Closed(CloseReason::LabelRemoved));
                Ok(())
            }
            Event::TimerFired { timer } => {
                self.fire(*timer)?;
                if *timer != Timer::KillSwitch {
                    return Err(self.no_transition());
                }
                if self.input.kill_switch == KillSwitch::On {
                    self.check_kill_switch_later();
                    return Ok(());
                }
                match paused {
                    Paused::Active(phase) => {
                        self.run.phase = Phase::Active(phase);
                        self.start_clock();
                        self.send_pending();
                    }
                    Paused::AwaitingHuman => self.ask_human(),
                }
                Ok(())
            }
            Event::StuckReported => {
                self.escalate_if_stuck();
                Ok(())
            }
            _ => Err(self.no_transition()),
        }
    }

    fn on_terminal(&mut self) -> Result<(), TransitionError> {
        let input = self.input;
        match &input.event {
            Event::IntentReceived(_) => Err(TransitionError::AlreadyStarted),
            // A terminal state is final: these events change nothing.
            Event::HumanReplied { .. } | Event::LabelRemoved | Event::StuckReported => Ok(()),
            // The notice of the run, held like any GitHub write.
            Event::CommandHeld { command } => self.hold_sent(*command),
            Event::ModelReplied { command, cost, .. }
            | Event::DecisionMade { command, cost, .. }
            | Event::SandboxReplied { command, cost, .. } => {
                if self.settle_abandoned(*command, *cost) {
                    Ok(())
                } else {
                    // Only the notice comment can be pending, and it is no call.
                    let pending = self.take_result(*command, *cost)?;
                    Err(TransitionError::ResultMismatch(pending.id))
                }
            }
            Event::WriteDone { command } => {
                if self.settle_abandoned(*command, None) {
                    return Ok(());
                }
                let pending = self.take_result(*command, None)?;
                match pending.request {
                    Request::GitHub(GitHubWrite::Notice { .. }) => Ok(()),
                    _ => Err(TransitionError::ResultMismatch(pending.id)),
                }
            }
            Event::CommandFailed { command, cost } => {
                if self.settle_abandoned(*command, *cost) {
                    Ok(())
                } else {
                    self.on_failure(*command, *cost)
                }
            }
            Event::TimerFired { timer } => {
                self.fire(*timer)?;
                match timer {
                    Timer::Retry => self.send_pending(),
                    Timer::KillSwitch if self.input.kill_switch == KillSwitch::On => {
                        self.check_kill_switch_later()
                    }
                    Timer::KillSwitch => self.send_pending(),
                    // Cleared when the run ended.
                    Timer::Duration | Timer::ClarificationDeadline => {
                        return Err(self.no_transition());
                    }
                }
                Ok(())
            }
        }
    }

    // Results of the pending command.

    /// Takes the pending command that `command` answers, and charges the cost of its result.
    fn take_result(
        &mut self,
        command: CommandId,
        cost: Option<Cost>,
    ) -> Result<Pending, TransitionError> {
        let pending = match self.run.pending.take() {
            Some(pending) if pending.id == command && pending.status == PendingStatus::Sent => {
                pending
            }
            other => {
                self.run.pending = other;
                return Err(TransitionError::UnexpectedCommand(command));
            }
        };
        self.charge(cost, pending.estimate);
        Ok(pending)
    }

    /// Charges the result of a command that was in flight when the run ended, and drops the rest of
    /// it.
    fn settle_abandoned(&mut self, command: CommandId, cost: Option<Cost>) -> bool {
        match self.run.abandoned {
            Some(abandoned) if abandoned.id == command => {
                self.run.abandoned = None;
                self.charge(cost, abandoned.estimate);
                true
            }
            _ => false,
        }
    }

    /// Charges the cost that a call reports, or its estimate when it reports none.
    fn charge(&mut self, cost: Option<Cost>, estimate: Cost) {
        self.run.spent = self.run.spent.saturating_add(cost.unwrap_or(estimate));
    }

    fn on_failure(
        &mut self,
        command: CommandId,
        cost: Option<Cost>,
    ) -> Result<(), TransitionError> {
        let mut pending = self.take_result(command, cost)?;
        pending.failures = pending.failures.saturating_add(1);
        let retries = self.run.config.retries;
        if pending.failures > retries.max {
            // A terminal run drops its notice comment: it has nothing left to escalate.
            if !self.run.phase.is_terminal() {
                self.end(Phase::Escalated(EscalationReason::CommandRetries));
            }
            return Ok(());
        }
        let due = self
            .input
            .now
            .saturating_add(retries.delay_after(pending.failures));
        pending.status = PendingStatus::Retrying;
        self.run.pending = Some(pending);
        self.arm(Timer::Retry, due);
        Ok(())
    }

    fn on_model_reply(
        &mut self,
        phase: ActivePhase,
        pending: &Pending,
        step: &AgentStep,
    ) -> Result<(), TransitionError> {
        let Request::Model(agent) = pending.request else {
            return Err(TransitionError::ResultMismatch(pending.id));
        };
        match (step, phase) {
            (AgentStep::ToolCalls(calls), _) => {
                self.run.tool_calls = calls.iter().cloned().collect();
                self.next_tool(agent);
            }
            (AgentStep::PlanWritten, ActivePhase::Planning) => {
                let attempt = self.run.plan_attempts;
                self.dispatch(Request::Artifact(Artifact::Plan { attempt }));
            }
            (AgentStep::CodeWritten, ActivePhase::Coding) => {
                let iteration = self.run.iterations.saturating_add(1);
                self.dispatch(Request::Sandbox(SandboxRequest::Patch { iteration }));
            }
            (AgentStep::Reviewed(outcome), ActivePhase::CriticReview) => match outcome {
                CriticOutcome::Approve => self.enter(ActivePhase::PrReviewGate),
                CriticOutcome::Changes => self.remediate(),
            },
            _ => return Err(TransitionError::ResultMismatch(pending.id)),
        }
        Ok(())
    }

    fn on_decision(
        &mut self,
        phase: ActivePhase,
        pending: &Pending,
        record: &DecisionRecord,
    ) -> Result<(), TransitionError> {
        let mismatch = TransitionError::ResultMismatch(pending.id);
        let Request::Decider(request) = &pending.request else {
            return Err(mismatch);
        };
        if record.run_id != self.run.run_id {
            return Err(mismatch);
        }
        match (request, &record.verdict) {
            (DeciderRequest::Triage, Verdict::Triage(verdict)) => self.on_triage(*verdict),
            (DeciderRequest::Plan { .. }, Verdict::Plan(outcome)) => self.on_plan(*outcome),
            (DeciderRequest::ToolWatchdog { call }, Verdict::ToolWatchdog(outcome)) => {
                let agent = agent_of(phase).ok_or(mismatch)?;
                match outcome {
                    WatchdogOutcome::Allow => {
                        self.dispatch(Request::Sandbox(SandboxRequest::Tool {
                            call: call.clone(),
                        }));
                    }
                    // The agent gets the denial as the tool result.
                    WatchdogOutcome::Deny => self.next_tool(agent),
                }
            }
            (DeciderRequest::PrReview { .. }, Verdict::PrReview(verdict)) => {
                self.on_pr_review(verdict)
            }
            _ => return Err(mismatch),
        }
        Ok(())
    }

    fn on_sandbox_reply(
        &mut self,
        phase: ActivePhase,
        pending: &Pending,
        reply: &SandboxReply,
    ) -> Result<(), TransitionError> {
        let mismatch = TransitionError::ResultMismatch(pending.id);
        let Request::Sandbox(request) = &pending.request else {
            return Err(mismatch);
        };
        match (request, reply) {
            (SandboxRequest::Tool { .. }, SandboxReply::Tool) => {
                let agent = agent_of(phase).ok_or(mismatch)?;
                self.next_tool(agent);
            }
            (SandboxRequest::HardGate(gate), SandboxReply::HardGate(outcome)) => {
                self.on_hard_gate(*gate, *outcome)
            }
            (SandboxRequest::Patch { .. }, SandboxReply::Patch(patch)) => self.on_patch(patch),
            _ => return Err(mismatch),
        }
        Ok(())
    }

    fn on_written(&mut self, pending: &Pending) -> Result<(), TransitionError> {
        match &pending.request {
            Request::GitHub(GitHubWrite::Question) => self.ask_human(),
            Request::Artifact(Artifact::Question) => {
                self.end(Phase::Closed(CloseReason::QuestionStored))
            }
            Request::Artifact(Artifact::Plan { .. }) => self.enter(ActivePhase::PlanGate),
            Request::Artifact(Artifact::Patch { .. }) => {
                if self.run.config.github_writes {
                    self.dispatch(Request::GitHub(GitHubWrite::PushToFork));
                } else {
                    self.end(Phase::Delivered);
                }
            }
            Request::GitHub(GitHubWrite::PushToFork) => {
                let draft = self.run.draft;
                self.dispatch(Request::GitHub(GitHubWrite::OpenPullRequest { draft }));
            }
            Request::GitHub(GitHubWrite::OpenPullRequest { .. }) => self.end(Phase::Delivered),
            Request::GitHub(GitHubWrite::Notice { .. })
            | Request::Model(_)
            | Request::Decider(_)
            | Request::Sandbox(_) => return Err(TransitionError::ResultMismatch(pending.id)),
        }
        Ok(())
    }

    // Gate outcomes.

    fn on_triage(&mut self, verdict: TriageVerdict) {
        self.run.security_mark = verdict.security_mark;
        match verdict.outcome {
            TriageOutcome::Light | TriageOutcome::Full => {
                self.run.track = verdict.outcome.track();
                self.enter(ActivePhase::Planning);
            }
            TriageOutcome::Clarify => {
                let request = if self.run.config.github_writes {
                    Request::GitHub(GitHubWrite::Question)
                } else {
                    Request::Artifact(Artifact::Question)
                };
                self.dispatch(request);
            }
            TriageOutcome::Escalate => {
                self.end(Phase::Escalated(EscalationReason::Gate(Gate::Triage)))
            }
        }
    }

    fn on_plan(&mut self, outcome: PlanOutcome) {
        match outcome {
            PlanOutcome::Pass => self.enter(ActivePhase::Coding),
            PlanOutcome::Revise
                if self.run.plan_attempts < self.run.config.limits.plan_attempts.get() =>
            {
                self.enter(ActivePhase::Planning);
            }
            PlanOutcome::Revise => self.end(Phase::Escalated(EscalationReason::PlanAttempts)),
            PlanOutcome::Escalate => self.end(Phase::Escalated(EscalationReason::Gate(Gate::Plan))),
        }
    }

    fn on_pr_review(&mut self, verdict: &PrReviewVerdict) {
        match verdict.outcome {
            PrReviewOutcome::Ready | PrReviewOutcome::Draft => {
                // The security mark caps the gate at a draft. `krixis-policy` applies the cap; the
                // run applies it again, so that a ready pull request never follows a security mark.
                self.run.draft =
                    verdict.outcome == PrReviewOutcome::Draft || self.run.security_mark;
                self.enter(ActivePhase::Publishing);
            }
            PrReviewOutcome::Fix => {
                // From now on, the fix goes through the hard gates, then straight back to this
                // gate.
                self.run.fix_requested = true;
                self.remediate();
            }
            PrReviewOutcome::Escalate => {
                self.end(Phase::Escalated(EscalationReason::Gate(Gate::PrReview)))
            }
        }
    }

    fn on_hard_gate(&mut self, gate: HardGate, outcome: HardGateOutcome) {
        if outcome == HardGateOutcome::Fail {
            self.remediate();
            return;
        }
        if let Some(next) = gate.next_in_sandbox() {
            self.dispatch(Request::Sandbox(SandboxRequest::HardGate(next)));
            return;
        }
        // The sandbox gates passed: the final diff gate decides, on the patch of the iteration.
        if self.run.final_diff != Some(HardGateOutcome::Pass) {
            self.remediate();
        } else if self.run.fix_requested {
            self.enter(ActivePhase::PrReviewGate);
        } else {
            self.enter(ActivePhase::CriticReview);
        }
    }

    fn on_patch(&mut self, patch: &PatchInfo) {
        // The empty patch counts as an earlier iteration, so an iteration that changes nothing
        // stops the run too.
        if patch.hash.is_empty_patch() || self.run.patches.contains(&patch.hash) {
            self.end(Phase::Escalated(EscalationReason::SterileLoop));
            return;
        }
        self.run.patches.insert(patch.hash);
        self.run.iterations = self.run.iterations.saturating_add(1);
        self.run.final_diff = Some(patch.final_diff);
        self.enter(ActivePhase::HardGates);
    }

    /// Goes back to the Coder while remediation rounds are left, and escalates after.
    fn remediate(&mut self) {
        if self.run.remediation_rounds < self.run.config.limits.remediation_rounds {
            self.run.remediation_rounds = self.run.remediation_rounds.saturating_add(1);
            self.enter(ActivePhase::Coding);
        } else {
            self.end(Phase::Escalated(EscalationReason::RemediationRounds));
        }
    }

    // Moves between states.

    /// Enters an active state, and sends its first command.
    fn enter(&mut self, phase: ActivePhase) {
        self.run.phase = Phase::Active(phase);
        self.run.tool_calls.clear();
        let request = match phase {
            ActivePhase::Triage => Request::Decider(DeciderRequest::Triage),
            ActivePhase::Planning => {
                self.run.plan_attempts = self.run.plan_attempts.saturating_add(1);
                Request::Model(Agent::Architect)
            }
            ActivePhase::PlanGate => Request::Decider(DeciderRequest::Plan {
                attempt: self.run.plan_attempts,
            }),
            ActivePhase::Coding => Request::Model(Agent::Coder),
            ActivePhase::HardGates => {
                Request::Sandbox(SandboxRequest::HardGate(HardGate::SANDBOX[0]))
            }
            ActivePhase::CriticReview => Request::Model(Agent::Critic),
            ActivePhase::PrReviewGate => Request::Decider(DeciderRequest::PrReview {
                security_mark: self.run.security_mark,
            }),
            ActivePhase::Publishing => Request::Artifact(Artifact::Patch {
                iteration: self.run.iterations,
            }),
        };
        self.dispatch(request);
    }

    /// Resumes a run in `AwaitingHuman` on a comment of the requester or a maintainer (ADR-0003).
    fn resume(&mut self, author: &Login, rule: Resumer) -> Result<(), TransitionError> {
        if rule == Resumer::Requester && *author != self.run.requester {
            return Err(TransitionError::NotRequester(author.clone()));
        }
        self.disarm(Timer::ClarificationDeadline);
        self.start_clock();
        self.enter(ActivePhase::Triage);
        Ok(())
    }

    /// Waits for an answer to the question, until the clarification deadline.
    fn ask_human(&mut self) {
        self.stop_clock();
        self.run.phase = Phase::AwaitingHuman;
        let due = self
            .input
            .now
            .saturating_add(self.run.config.clarification_deadline);
        self.arm(Timer::ClarificationDeadline, due);
    }

    /// Moves to `Suspended`, and checks the kill switch again later.
    fn suspend(&mut self, paused: Paused) {
        self.stop_clock();
        self.run.phase = Phase::Suspended(paused);
        self.check_kill_switch_later();
    }

    /// Checks the kill switch again after the interval of the run, and at least 1 ms later: each
    /// check then has its own due time, so the events that a check leads to never share an id.
    fn check_kill_switch_later(&mut self) {
        let interval = self.run.config.kill_switch_interval.max(DurationMs(1));
        let due = self.input.now.saturating_add(interval);
        self.arm(Timer::KillSwitch, due);
    }

    /// Holds the sent command `command`, which the run's Durable Object did not run because it
    /// read the kill switch on just before (issue #16). Only a sent `CallModel`, `CallDecider` or
    /// `WriteGitHub` can be held this way, and only while the switch is on.
    fn hold_sent(&mut self, command: CommandId) -> Result<(), TransitionError> {
        if self.input.kill_switch != KillSwitch::On {
            return Err(self.no_transition());
        }
        match &mut self.run.pending {
            Some(pending)
                if pending.id == command
                    && pending.status == PendingStatus::Sent
                    && pending.request.checks_kill_switch() =>
            {
                // Nothing was spent: the estimate is checked again when the command is sent.
                pending.estimate = Cost::ZERO;
            }
            _ => return Err(TransitionError::UnexpectedCommand(command)),
        }
        self.hold();
        Ok(())
    }

    /// Escalates the run when it is stuck: the stuck-run detector only reports it, and the state
    /// of the run decides ([`Run::is_stuck`]).
    fn escalate_if_stuck(&mut self) {
        if self.run.is_stuck(self.input.now) {
            self.end(Phase::Escalated(EscalationReason::Stuck));
        }
    }

    /// Ends the run in a terminal state.
    ///
    /// A command in flight finishes: the run charges the usage it reports, and drops the rest of
    /// its result. Once GitHub writes are on, an `Escalated` or `Closed` run posts a comment on the
    /// issue that says why.
    fn end(&mut self, phase: Phase) {
        self.stop_clock();
        for timer in Timer::ALL {
            self.disarm(timer);
        }
        if let Some(pending) = self.run.pending.take()
            && pending.status == PendingStatus::Sent
        {
            self.run.abandoned = Some(Abandoned {
                id: pending.id,
                estimate: pending.estimate,
            });
        }
        self.run.tool_calls.clear();
        self.run.phase = phase;
        if self.run.config.github_writes && matches!(phase, Phase::Escalated(_) | Phase::Closed(_))
        {
            self.dispatch(Request::GitHub(GitHubWrite::Notice { phase }));
        }
    }

    // Tool calls.

    /// Sends the next tool call of the agent's step, or the agent's next model call once every tool
    /// call ran.
    fn next_tool(&mut self, agent: Agent) {
        while let Some(call) = self.run.tool_calls.pop_front() {
            match call.policy {
                PolicyVerdict::Allow => {
                    self.dispatch(Request::Sandbox(SandboxRequest::Tool { call: call.id }));
                    return;
                }
                PolicyVerdict::Review => {
                    self.dispatch(Request::Decider(DeciderRequest::ToolWatchdog {
                        call: call.id,
                    }));
                    return;
                }
                // The agent gets the denial as the tool result, with no sandbox call.
                PolicyVerdict::Deny => {}
            }
        }
        self.dispatch(Request::Model(agent));
    }

    // Commands.

    /// Makes `request` the pending command, and sends it.
    fn dispatch(&mut self, request: Request) {
        self.run.last_command = self.run.last_command.saturating_add(1);
        self.run.pending = Some(Pending {
            id: CommandId(self.run.last_command),
            request,
            estimate: Cost::ZERO,
            failures: 0,
            status: PendingStatus::Held,
        });
        self.send_pending();
    }

    /// Sends the pending command, after the checks of its request: the kill switch before
    /// `CallModel`, `CallDecider` and `WriteGitHub`, then the budget before `CallModel`,
    /// `CallDecider` and `CallSandbox`.
    fn send_pending(&mut self) {
        let Some(pending) = &self.run.pending else {
            return;
        };
        if pending.request.checks_kill_switch() && self.input.kill_switch == KillSwitch::On {
            self.hold();
            return;
        }
        let estimate = pending.request.estimate(&self.input.estimates);
        if let Some(estimate) = estimate
            && self.run.spent.saturating_add(estimate) > self.run.config.limits.budget
        {
            // The run escalates without making the call.
            self.run.pending = None;
            self.end(Phase::Escalated(EscalationReason::Budget));
            return;
        }
        if let Some(pending) = &mut self.run.pending {
            pending.estimate = estimate.unwrap_or(Cost::ZERO);
            pending.status = PendingStatus::Sent;
            self.commands.push(pending.request.command(pending.id));
        }
    }

    /// Holds the pending command while the kill switch is on.
    fn hold(&mut self) {
        if let Some(pending) = &mut self.run.pending {
            pending.status = PendingStatus::Held;
        }
        match self.run.phase {
            Phase::Active(phase) => self.suspend(Paused::Active(phase)),
            // A terminal run keeps its last comment until the kill switch is off, and stays
            // terminal.
            _ => self.check_kill_switch_later(),
        }
    }

    // Time.

    /// Counts the time from now as active time, until the remaining time runs out.
    fn start_clock(&mut self) {
        let now = self.input.now;
        self.run.active_since = Some(now);
        let remaining = self
            .run
            .config
            .limits
            .max_duration
            .saturating_sub(self.run.active_time);
        self.arm(Timer::Duration, now.saturating_add(remaining));
    }

    /// Adds the active time used so far, and stops counting.
    fn stop_clock(&mut self) {
        self.run.active_time = self.run.active_time_at(self.input.now);
        self.run.active_since = None;
        self.disarm(Timer::Duration);
    }

    fn on_duration(&mut self) {
        let now = self.input.now;
        let used = self.run.active_time_at(now);
        let max = self.run.config.limits.max_duration;
        if used >= max {
            self.end(Phase::Escalated(EscalationReason::Duration));
        } else {
            self.arm(
                Timer::Duration,
                now.saturating_add(max.saturating_sub(used)),
            );
        }
    }

    // Timers.

    fn arm(&mut self, timer: Timer, due: Timestamp) {
        *self.run.timers.slot(timer) = Some(due);
        self.commands.push(Command::SetTimer { timer, due });
    }

    fn disarm(&mut self, timer: Timer) {
        if self.run.timers.slot(timer).take().is_some() {
            self.commands.push(Command::ClearTimer { timer });
        }
    }

    /// Consumes the row of a timer that fired.
    fn fire(&mut self, timer: Timer) -> Result<(), TransitionError> {
        match self.run.timers.slot(timer).take() {
            Some(_) => Ok(()),
            None => Err(TransitionError::TimerNotSet(timer)),
        }
    }
}
