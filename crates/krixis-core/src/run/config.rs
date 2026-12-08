// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The limits and the settings of a run, fixed when the run starts.

use core::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::units::{Cost, DurationMs};

/// The limits of a run: section 6, "Limits". They come from `limits` in `intent.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Limits {
    /// The budget. The run escalates when the estimate of the next call would pass it. The default
    /// is open.
    pub budget: Cost,
    /// The maximum time spent in active states. The time spent in `AwaitingHuman` and in
    /// `Suspended` does not count. The default is open.
    pub max_duration: DurationMs,
    /// The number of plans, the first one included. When the plan gate returns `revise` on the last
    /// attempt, the run escalates.
    pub plan_attempts: NonZeroU32,
    /// The number of returns to `Coding`: a hard gate `fail`, a Critic `changes` or a pull request
    /// review gate `fix`. When no round is left, the run escalates.
    pub remediation_rounds: u32,
}

impl Limits {
    /// The default number of plan attempts, proposed in the specification: the Architect gets one
    /// revision.
    pub const DEFAULT_PLAN_ATTEMPTS: NonZeroU32 = NonZeroU32::MIN.saturating_add(1);

    /// The default number of remediation rounds, proposed in the specification.
    pub const DEFAULT_REMEDIATION_ROUNDS: u32 = 3;

    /// Limits with the given budget and maximum duration, and the default plan attempts and
    /// remediation rounds.
    #[must_use]
    pub const fn new(budget: Cost, max_duration: DurationMs) -> Self {
        Self {
            budget,
            max_duration,
            plan_attempts: Self::DEFAULT_PLAN_ATTEMPTS,
            remediation_rounds: Self::DEFAULT_REMEDIATION_ROUNDS,
        }
    }
}

/// The retries of a failed command. The number and the delays are open in the specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Retries {
    /// How many times a failed command is sent again. When its retries run out, the run escalates.
    pub max: u32,
    /// The delay before the first retry. Each next retry waits twice as long.
    pub delay: DurationMs,
}

impl Retries {
    /// The delay before the retry that follows failure number `failures`, counted from 1.
    #[must_use]
    pub const fn delay_after(&self, failures: u32) -> DurationMs {
        let doublings = failures.saturating_sub(1);
        let factor = match 1_u64.checked_shl(doublings) {
            Some(factor) => factor,
            None => u64::MAX,
        };
        DurationMs(self.delay.0.saturating_mul(factor))
    }
}

/// The settings of a run. The run keeps them from its start, so that replaying its events gives the
/// same states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunConfig {
    /// The limits of the run.
    pub limits: Limits,
    /// The retries of a failed command.
    pub retries: Retries,
    /// How often a `Suspended` run checks the kill switch again: [`Self::DEFAULT_KILL_SWITCH_INTERVAL`]
    /// when the settings leave it out (issue #16). A check comes at least 1 ms after the one before.
    #[serde(default = "RunConfig::default_kill_switch_interval")]
    pub kill_switch_interval: DurationMs,
    /// How long a question waits for an answer before the run closes.
    pub clarification_deadline: DurationMs,
    /// Whether the run writes to GitHub. In the first two phases of the roadmap it does not:
    /// `Publishing` only stores the patch, and a `clarify` outcome stores the question in R2 and
    /// closes the run.
    pub github_writes: bool,
}

impl RunConfig {
    /// The default clarification deadline, proposed in the specification: 7 days, which cover a
    /// weekend and a short absence.
    pub const DEFAULT_CLARIFICATION_DEADLINE: DurationMs = DurationMs::from_days(7);

    /// The default interval of the kill switch checks of a `Suspended` run: 60 seconds (issue #16).
    /// A shorter one would not resume a run sooner: a change to the switch can take 60 seconds or
    /// more to reach every location of Workers KV, and an alarm can be up to a minute late.
    pub const DEFAULT_KILL_SWITCH_INTERVAL: DurationMs = DurationMs(60_000);

    /// [`Self::DEFAULT_KILL_SWITCH_INTERVAL`], for serde.
    const fn default_kill_switch_interval() -> DurationMs {
        Self::DEFAULT_KILL_SWITCH_INTERVAL
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{Limits, Retries, RunConfig};
    use crate::units::{Cost, DurationMs};

    #[test]
    fn settings_without_a_kill_switch_interval_check_it_every_60_seconds() {
        let config: RunConfig = serde_json::from_value(serde_json::json!({
            "limits": {"budget": 1_000, "max_duration": 3_600_000, "plan_attempts": 2,
                       "remediation_rounds": 3},
            "retries": {"max": 2, "delay": 1_000},
            "clarification_deadline": 604_800_000,
            "github_writes": false,
        }))
        .expect("the settings should parse");

        assert_eq!(config.kill_switch_interval, DurationMs(60_000));
    }

    #[test]
    fn the_default_limits_are_two_plans_and_three_rounds() {
        let limits = Limits::new(Cost(100), DurationMs(1_000));
        assert_eq!(limits.plan_attempts.get(), 2);
        assert_eq!(limits.remediation_rounds, 3);
    }

    #[test]
    fn each_retry_waits_twice_as_long() {
        let retries = Retries {
            max: 3,
            delay: DurationMs(1_000),
        };
        assert_eq!(retries.delay_after(1), DurationMs(1_000));
        assert_eq!(retries.delay_after(2), DurationMs(2_000));
        assert_eq!(retries.delay_after(3), DurationMs(4_000));
        assert_eq!(retries.delay_after(200), DurationMs(u64::MAX));
    }
}
