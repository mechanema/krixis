// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The text of the comments that a run posts on its issue: the question of a `clarify` outcome,
//! and the notice of its end (issue #14); and the message of its commit and the title and the
//! description of its pull request (issue #7).
//!
//! Every text is fixed here, with the run id, the issue number, the base and the reason of the
//! state: no model output, no Decision Model answer and no text of the issue reaches a comment, a
//! commit or a pull request, so an injected prompt cannot make the factory write what it wants.
//! The client adds the hidden marker of a comment.

use alloc::format;
use alloc::string::String;

use crate::github::{PullRequestText, RunBase};

use krixis_core::gate::Gate;
use krixis_core::id::RunId;
use krixis_core::run::{CloseReason, EscalationReason, Phase};

/// The question of a `clarify` outcome of the triage gate.
#[must_use]
pub fn question(run_id: &RunId) -> String {
    format!(
        "Krixis needs a clarification before it plans this issue: its triage found the request \
         unclear or incomplete.\n\n\
         Reply with a comment on this issue. A reply from the requester or a maintainer resumes \
         the run, which reads the issue again with every answer. Without a reply before the \
         deadline, the run closes.\n\n\
         Run `{}`.",
        run_id.as_str()
    )
}

/// The notice of a run that ended in `phase`: `Escalated` or `Closed`.
#[must_use]
pub fn notice(run_id: &RunId, phase: Phase) -> String {
    let reason = match phase {
        Phase::Escalated(reason) => format!(
            "Krixis stopped and hands this issue back to a human: {}.",
            escalation(reason)
        ),
        Phase::Closed(reason) => format!("Krixis closed its run: {}.", closing(reason)),
        Phase::Active(_) | Phase::AwaitingHuman | Phase::Suspended(_) | Phase::Delivered => {
            format!("Krixis stopped its run in the state {}.", phase.name())
        }
    };
    format!("{reason}\n\nRun `{}`.", run_id.as_str())
}

/// The message of the commit of a run.
#[must_use]
pub fn commit_message(run_id: &RunId, issue: Option<u64>, base: &RunBase) -> String {
    let about = issue.map_or_else(String::new, |issue| format!(" for issue #{issue}"));
    format!(
        "Krixis: change of run {run}{about}\n\n\
         The change that the gates of run {run} passed, on top of {commit} of {branch}.",
        run = run_id.as_str(),
        commit = base.commit,
        branch = base.branch,
    )
}

/// The title and the description of the pull request of a run.
#[must_use]
pub fn pull_request(run_id: &RunId, issue: Option<u64>, base: &RunBase) -> PullRequestText {
    let about = issue.map_or_else(String::new, |issue| format!(" for issue #{issue}"));
    PullRequestText {
        title: format!("Krixis: change of run {}{about}", run_id.as_str()),
        body: format!(
            "Krixis opened this pull request from run `{run}`{about}, on top of {commit} of \
             `{branch}`. The change passed its hard gates, the Critic and the pull request review \
             gate.\n\n\
             A human reviews it and decides whether to merge it: Krixis cannot approve it.",
            run = run_id.as_str(),
            commit = base.commit,
            branch = base.branch,
        ),
    }
}

/// Why a run escalated, in words.
const fn escalation(reason: EscalationReason) -> &'static str {
    match reason {
        EscalationReason::Gate(Gate::Triage) => "its triage escalated the request",
        EscalationReason::Gate(Gate::Plan) => "the plan gate escalated the plan",
        EscalationReason::Gate(Gate::ToolWatchdog) => "the tool watchdog escalated a command",
        EscalationReason::Gate(Gate::PrReview) => {
            "the pull request review gate escalated the change"
        }
        EscalationReason::PlanAttempts => "the last plan attempt still needed a revision",
        EscalationReason::RemediationRounds => {
            "the change still failed its checks after the last remediation round"
        }
        EscalationReason::SterileLoop => "a change was empty, or repeated an earlier one",
        EscalationReason::Budget => "the next call would pass the budget of the run",
        EscalationReason::Duration => "the run reached its maximum duration",
        EscalationReason::CommandRetries => "a step failed on every retry",
        EscalationReason::Stuck => {
            "the run was stuck: one of its timers was overdue by more than 30 minutes"
        }
    }
}

/// Why a run closed, in words.
const fn closing(reason: CloseReason) -> &'static str {
    match reason {
        CloseReason::QuestionStored => "its question was stored, with GitHub writes off",
        CloseReason::Unanswered => "nobody answered its question before the deadline",
        CloseReason::LabelRemoved => "the trigger label was removed",
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::Gate;
    use krixis_core::id::RunId;
    use krixis_core::run::{ActivePhase, CloseReason, EscalationReason, Phase};
    use similar_asserts::assert_eq;

    use super::{notice, question};

    fn run_id() -> RunId {
        RunId::new("krixis-42").expect("valid")
    }

    #[test]
    fn the_question_asks_for_a_reply_and_names_the_run() {
        let text = question(&run_id());

        assert!(
            text.contains("Reply with a comment on this issue"),
            "{text}"
        );
        assert!(text.ends_with("Run `krixis-42`."), "{text}");
        assert!(!text.contains("<!--"), "the client adds the marker");
    }

    #[test]
    fn each_notice_says_why_the_run_ended() {
        assert_eq!(
            notice(&run_id(), Phase::Escalated(EscalationReason::Budget)),
            "Krixis stopped and hands this issue back to a human: the next call would pass the \
             budget of the run.\n\nRun `krixis-42`."
        );
        assert_eq!(
            notice(&run_id(), Phase::Closed(CloseReason::Unanswered)),
            "Krixis closed its run: nobody answered its question before the deadline.\n\nRun \
             `krixis-42`."
        );
        assert!(
            notice(
                &run_id(),
                Phase::Escalated(EscalationReason::Gate(Gate::PrReview))
            )
            .contains("pull request review gate")
        );
        assert!(notice(&run_id(), Phase::Active(ActivePhase::Coding)).contains("the state Coding"));
    }
}
