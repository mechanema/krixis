// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What the loop stores next to the run state, which the state machine does not hold.

use alloc::vec::Vec;

use krixis_core::id::CommandId;
use krixis_core::run::Agent;
use krixis_core::units::Timestamp;
use serde::{Deserialize, Serialize};

use crate::github::RunBase;
use crate::hard_gates::GateCommands;
use crate::intent::Intent;

/// The loop's own data about a run, stored next to the state in the same commits.
///
/// The state machine counts and sequences; this holds the text the agents and the gates read, and
/// what the loop needs to write the artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunContext {
    /// The intent of the run.
    pub intent: Intent,
    /// The decision records reserved so far. The next one gets `records + 1` as its `seq`.
    #[serde(default)]
    pub records: u64,
    /// The `seq` of the last triage decision record: the question of a `clarify` outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_triage: Option<u64>,
    /// What the next turn of an agent must address: a hard gate failure, the reason of the final
    /// diff gate, the review of the Critic, or the answers of a gate that sent the run back.
    #[serde(default)]
    pub findings: Vec<Finding>,
    /// The baseline of the sandbox workspace, recorded before the first sandbox call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<SandboxBaseline>,
    /// The base of the run, resolved once before the first sandbox call: the workspace is seeded
    /// from its commit, the commit of the run has it as its parent, and the pull request targets
    /// its branch (issue #7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<RunBase>,
    /// Where the commands of the format, lint and test hard gates come from: the gate file of the
    /// managed repository at the commit of the base, read once after the seed, or the settings
    /// when the repository has none (issue #88). `None` until the seed, and for a host that seeds
    /// its workspace itself: the settings apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_gates: Option<GateCommands>,
    /// The author and committer date of the commit of the run, fixed before the first attempt of
    /// the push, so that a retry builds the same commit (issue #7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<Timestamp>,
    /// The last command that failed, and why. `CommandFailed` carries no message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<CommandError>,
}

impl RunContext {
    /// The context of a new run.
    #[must_use]
    pub const fn new(intent: Intent) -> Self {
        Self {
            intent,
            records: 0,
            last_triage: None,
            findings: Vec::new(),
            baseline: None,
            base: None,
            hard_gates: None,
            committed_at: None,
            last_error: None,
        }
    }

    /// The findings for the next turn of `agent`, in order.
    pub fn findings_of(&self, agent: Agent) -> impl Iterator<Item = &str> {
        self.findings
            .iter()
            .filter(move |finding| finding.agent == agent)
            .map(|finding| finding.text.as_str())
    }

    /// Removes the findings of `agent`: its next turn read them.
    pub fn clear_findings(&mut self, agent: Agent) {
        self.findings.retain(|finding| finding.agent != agent);
    }
}

/// One thing that the next turn of an agent must address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// The agent whose next turn reads it.
    pub agent: Agent,
    /// What to address, cut to [`Settings::context_limit`](crate::Settings::context_limit).
    pub text: String,
}

/// The baseline of the sandbox workspace: the patch of each `Coding` iteration is computed from
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxBaseline {
    /// The boot id of the sandbox agent that holds the baseline. Another boot id means that the
    /// container restarted, and the workspace is gone.
    pub boot_id: String,
    /// The Git tree id of the baseline.
    pub tree: String,
}

/// Why an attempt of a command failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandError {
    /// The command.
    pub command: CommandId,
    /// The attempt, counted from 0.
    pub attempt: u32,
    /// Why it failed.
    pub message: String,
}
