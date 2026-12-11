// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The settings of the loop: configuration, not state.

use alloc::string::String;
use alloc::vec::Vec;

use krixis_agent::{ModelSettings, OutputLimit, PriceTable};
use krixis_core::gate::{Gate, HardGate};
use krixis_core::units::Cost;
use krixis_decider::Rubric;
use krixis_policy::{Calibrations, CompiledRubricError, compiled_rubric};
use serde::{Deserialize, Deserializer, Serialize};

use crate::decider::DeciderSettings;
use crate::github::Repository;
use crate::shadow::Deciders;

/// The settings of the loop, the same for every event of a run.
///
/// They hold no secret: the host keeps its credentials in its own ports, such as the gateway token
/// of [`GatewayClient`](crate::gateway::GatewayClient).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// The model of the agents, and the maximum tokens of one reply.
    pub model: ModelSettings,
    /// The prices of the model, which turn the `usage` of each reply into a cost.
    pub prices: PriceTable,
    /// The estimate of one `CallDecider`, checked against the budget before the call. The
    /// deciders report no usage, so the run is charged this estimate.
    pub decider_estimate: Cost,
    /// The model of the fallback decider, and the size of its reply (issue #86). The Worker builds
    /// its decider from it. Missing, every call of a decision gate fails with a clear error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decider: Option<DeciderSettings>,
    /// The deciders of each decision gate (issue #95): the one that decides, and an optional shadow
    /// decider that answers the same questions and decides nothing. Missing, no gate has a shadow
    /// decider, and the run behaves as before.
    #[serde(default)]
    pub deciders: Deciders,
    /// The bytes added to the conversation of an agent before its next request, at most: the task
    /// of a turn or the results of tool calls. The estimate of a model call counts them.
    pub prompt_margin_bytes: u64,
    /// The size threshold of a tool output (issue #22): the largest output that a `tool_result`
    /// block holds whole. A longer one is stored under `runs/<run_id>/context/`, and the
    /// conversation holds its preview. It also bounds the range of one `retrieve_context` call and
    /// the first errors of a hard gate log. 16 KiB when absent: [`DEFAULT_OUTPUT_LIMIT`].
    #[serde(default = "default_output_limit")]
    pub output_limit: OutputLimit,
    /// The size of the preview of a stored tool output: its first and its last bytes, around a
    /// marker that names the id of the whole output. 4 KiB when absent:
    /// [`DEFAULT_PREVIEW_LIMIT`].
    #[serde(default = "default_preview_limit")]
    pub preview_limit: OutputLimit,
    /// The largest text of a finding, cut beyond it, and the largest patch that the pull request
    /// review gate reads: a longer patch is never cut for it, the call fails instead.
    pub context_limit: OutputLimit,
    /// The limits of the sandbox calls, and the rate that turns their run time into a cost.
    pub sandbox: SandboxSettings,
    /// The command of each hard gate that runs in the sandbox, when the managed repository has no
    /// gate file (issue #88).
    #[serde(default)]
    pub hard_gates: HardGateCommands,
    /// The rubric of each decision gate.
    #[serde(default)]
    pub rubrics: Rubrics,
    /// The calibrated thresholds of the decision gates. A provider, model and rubric version with no
    /// calibration gets the uncalibrated defaults.
    #[serde(skip)]
    pub calibrations: Calibrations,
    /// The most commands that one wake runs. The next wake goes on, so that each wake stays within
    /// the wall time of an alarm handler.
    pub max_commands_per_wake: u32,
    /// No command starts once the wake has run this long, in milliseconds. An alarm handler has 15
    /// minutes of wall time: this bound plus the longest command, such as a model call up to its
    /// gateway timeout, must stay below it. A wake cut by the limit costs a retry of its command.
    /// A `CallDecider` of a gate with a shadow decider waits for both calls: its longest run is the
    /// timeout of the deciding call plus the timeout of the shadow call.
    pub max_wake_ms: u64,
    /// Where the GitHub writes may go, and how many a day (issue #14). Missing, every write is
    /// denied.
    #[serde(default)]
    pub github: GitHubWriteSettings,
}

/// The default size threshold of a tool output: 16 KiB (section 11 of the specification, "Agent
/// Context").
///
/// The conversation of an agent is sent again with each of its model calls, and stored with the
/// run state after each step. 16 KiB, about 4,000 tokens, holds a source file of a few hundred
/// lines or the output of a short command whole: the common reads need no second call. A longer
/// output would cost its tokens again on every later call of the agent.
pub const DEFAULT_OUTPUT_LIMIT: OutputLimit = OutputLimit::new(16 * 1024);

/// The default size of the preview of a stored tool output: 4 KiB, its first 2 KiB and its last
/// 2 KiB.
///
/// The start of a command output says how the command ended, and its end usually holds the error.
/// A quarter of the threshold keeps a stored output well below the cost of one kept whole.
pub const DEFAULT_PREVIEW_LIMIT: OutputLimit = OutputLimit::new(4 * 1024);

const fn default_output_limit() -> OutputLimit {
    DEFAULT_OUTPUT_LIMIT
}

const fn default_preview_limit() -> OutputLimit {
    DEFAULT_PREVIEW_LIMIT
}

/// The default daily write cap of a managed repository: 20 writes a UTC day.
///
/// A run that asks one question takes four slots at most: the question, the push to the fork, the
/// pull request and the notice of an escalation. Its retries reuse their slots. Twenty writes is
/// five such runs a day on one repository, each with a pull request that a human reviews. The cap
/// is a brake on a run or a loop that writes too much, not a quota: raise it in the settings.
pub const DEFAULT_DAILY_WRITE_CAP: u32 = 20;

/// The GitHub writes of the control plane (issue #14): the managed repositories, and the daily
/// write cap of each one.
///
/// Every field has a default that denies: no list denies every write, and a cap of 0 does too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubWriteSettings {
    /// The repositories that the factory may write to, as `owner/name`, compared without case.
    /// The fork of each one is written through it. Empty, every write is denied.
    ///
    /// The ingress keeps its own copy, to drop the triggers of other repositories (ADR-0003):
    /// both lists must be equal, and equal to the repositories that the installation of the App
    /// selects (`docs/how-to/set-up-github-app-and-fork.md`).
    #[serde(default)]
    pub managed_repositories: Vec<Repository>,
    /// How many writes each managed repository may take on one UTC day: comments, pushes to its
    /// fork and pull requests together. 0 denies every write.
    #[serde(default = "default_daily_write_cap")]
    pub daily_write_cap: u32,
}

impl Default for GitHubWriteSettings {
    fn default() -> Self {
        Self {
            managed_repositories: Vec::new(),
            daily_write_cap: DEFAULT_DAILY_WRITE_CAP,
        }
    }
}

const fn default_daily_write_cap() -> u32 {
    DEFAULT_DAILY_WRITE_CAP
}

/// The limits of the sandbox calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SandboxSettings {
    /// How long a command may run, in milliseconds. The agent kills it then.
    pub timeout_ms: u64,
    /// How long one request waits for a command to end, in milliseconds. A command that runs
    /// longer is polled on the next wakes.
    pub wait_ms: u64,
    /// The delay between two polls of a command that still runs, in milliseconds.
    pub poll_interval_ms: u64,
    /// How many bytes of standard output the agent keeps. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_limit: Option<u64>,
    /// How many bytes of standard error the agent keeps. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_limit: Option<u64>,
    /// How many bytes of a file `read_file` returns. `None` is the agent default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_max_bytes: Option<u64>,
    /// The largest patch, in bytes: at most [`MAX_PATCH_BYTES`], and the settings refuse a
    /// larger one. `None` is [`MAX_PATCH_BYTES`]. The loop asks the agent for this limit, for the
    /// patch of each iteration and for `show_diff`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "patch_limit"
    )]
    pub diff_max_bytes: Option<u64>,
    /// The largest tarball of the target commit that the loop streams to the sandbox, in bytes
    /// (issue #7). A larger one stops the download and fails the seed. The agent has caps of its
    /// own on the tarball and on what it extracts.
    #[serde(default = "default_archive_max_bytes")]
    pub archive_max_bytes: u64,
    /// The caps of the crate prefetch, between the seed and the baseline (issue #51).
    #[serde(default)]
    pub prefetch: PrefetchSettings,
    /// The cost of one second of command run time.
    pub cost_per_second: Cost,
}

/// The caps of the crate prefetch (issue #51): the loop reads the lockfile of the workspace, then
/// streams each crate of crates.io that it lists from the registry to the sandbox. A cap that
/// overflows fails the command, which the state machine retries, then escalates: no crate is ever
/// cut (section 11 of the specification, "Rust as Wasm in a Worker", issue #21).
///
/// Each crate costs two subrequests, its download and its request to the sandbox, and a prefetch
/// two more, the lockfile and the listing of the crates that the sandbox holds: 4,002 at most with
/// the default [`max_crates`](Self::max_crates), under the 10,000 of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefetchSettings {
    /// The largest lockfile that the loop reads, in bytes. A larger one fails the command. The
    /// sandbox agent reads 8 MiB at most.
    pub lockfile_max_bytes: u64,
    /// The largest `.crate` file, in bytes: above the 10MB that the Cargo book gives as the limit
    /// of crates.io.
    pub crate_max_bytes: u64,
    /// The most bytes of `.crate` files that one attempt streams. A retry skips the crates that
    /// the sandbox holds, and counts again from zero.
    pub crates_max_bytes: u64,
    /// The most crates of crates.io that the lockfile may list.
    pub max_crates: u32,
}

impl Default for PrefetchSettings {
    /// 4 MiB of lockfile, 16 MiB per crate, 256 MiB of crates and 2,000 crates. The lockfile of
    /// Krixis, on 2026-12-09: 210 crates of crates.io, 22 MB of `.crate` files, the largest 3 MB.
    fn default() -> Self {
        Self {
            lockfile_max_bytes: 4 * 1024 * 1024,
            crate_max_bytes: 16 * 1024 * 1024,
            crates_max_bytes: 256 * 1024 * 1024,
            max_crates: 2_000,
        }
    }
}

/// The largest patch that the loop takes from the sandbox, in bytes: 16 MiB (section 11 of the
/// specification, "Rust as Wasm in a Worker", issue #21).
///
/// The loop holds a patch whole: it hashes it, parses it for the final diff gate, sends it to the
/// secret scan and builds the commit from it. It bounds it instead of streaming it. 16 MiB is the
/// default limit of the sandbox agent, so the cap refuses no patch that the agent sends by
/// default. A few copies of it, about 48 MiB, stay well within the 128 MB of memory of an isolate.
/// A larger patch fails its command, which escalates the run once its retries run out: it is never
/// cut.
pub const MAX_PATCH_BYTES: u64 = 16 * 1024 * 1024;

/// Reads [`SandboxSettings::diff_max_bytes`], refusing a limit above [`MAX_PATCH_BYTES`].
fn patch_limit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let limit = Option::<u64>::deserialize(deserializer)?;
    match limit {
        Some(limit) if limit > MAX_PATCH_BYTES => Err(serde::de::Error::custom(format_args!(
            "diff_max_bytes is {limit}, above the {MAX_PATCH_BYTES} bytes of a patch that the \
             loop holds (MAX_PATCH_BYTES)"
        ))),
        _ => Ok(limit),
    }
}

/// The default of [`SandboxSettings::archive_max_bytes`]: 256 MiB, the cap of the agent.
pub const DEFAULT_ARCHIVE_MAX_BYTES: u64 = 256 * 1024 * 1024;

const fn default_archive_max_bytes() -> u64 {
    DEFAULT_ARCHIVE_MAX_BYTES
}

impl SandboxSettings {
    /// The cost of `elapsed_ms` of run time, rounded up, so that the budget is never charged less
    /// than the time cost.
    #[must_use]
    pub fn cost(&self, elapsed_ms: u64) -> Cost {
        let total = u128::from(elapsed_ms).saturating_mul(u128::from(self.cost_per_second.0));
        Cost(u64::try_from(total.div_ceil(1_000)).unwrap_or(u64::MAX))
    }

    /// The estimate of one `CallSandbox`: the cost of a command that runs until its timeout
    /// (section 6, "Budget metering").
    #[must_use]
    pub fn estimate(&self) -> Cost {
        self.cost(self.timeout_ms)
    }

    /// The largest patch that the loop asks the agent for: [`diff_max_bytes`], at most
    /// [`MAX_PATCH_BYTES`].
    ///
    /// [`diff_max_bytes`]: Self::diff_max_bytes
    #[must_use]
    pub fn patch_max_bytes(&self) -> u64 {
        self.diff_max_bytes
            .map_or(MAX_PATCH_BYTES, |limit| limit.min(MAX_PATCH_BYTES))
    }
}

/// The argv of the format, lint and test hard gates, which run in the sandbox.
///
/// A managed repository declares them in its gate file, which the loop reads at the commit of the
/// base of the run ([`crate::hard_gates`], issue #88). The settings hold them for a repository with
/// no gate file. A gate with no command fails its `CallSandbox` with a clear error: no default runs
/// in its place.
///
/// The secret scan has no command here (issue #9). The sandbox agent runs gitleaks with an argv
/// and a configuration fixed in its image, on the stored patch: an argv from the settings or from
/// a managed repository could name another configuration, an ignore file, a baseline or another
/// program, and silence the gate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HardGateCommands {
    /// The formatter, in check mode, such as `cargo fmt --all -- --check`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Vec<String>>,
    /// The linter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lint: Option<Vec<String>>,
    /// The test suite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<Vec<String>>,
}

impl HardGateCommands {
    /// The argv of `gate`, if it has one. The secret scan has none: the sandbox agent fixes it.
    /// The final diff gate runs in the control plane, never in the sandbox.
    #[must_use]
    pub fn of(&self, gate: HardGate) -> Option<&[String]> {
        match gate {
            HardGate::Format => self.format.as_deref(),
            HardGate::Lint => self.lint.as_deref(),
            HardGate::Tests => self.tests.as_deref(),
            HardGate::SecretScan | HardGate::FinalDiff => None,
        }
    }
}

/// The rubric of each decision gate.
///
/// The host passes them in, with the rest of the settings. The rubrics of the repository are
/// `rubrics/<gate>.yaml`, which the build validates and compiles to JSON, and
/// [`krixis_policy::compiled_rubric`] reads (section 7, "Rubrics", issue #21). The Worker fills
/// them with [`Rubrics::compiled`], and refuses settings that carry their own (issue #86). The
/// local runner reads them from its configuration. A gate with no rubric fails its `CallDecider`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rubrics {
    /// The triage gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<Rubric>,
    /// The plan gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Rubric>,
    /// The tool watchdog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_watchdog: Option<Rubric>,
    /// The pull request review gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_review: Option<Rubric>,
}

impl Rubrics {
    /// The rubric of each gate, as the build compiled it from `rubrics/<gate>.yaml`
    /// ([`krixis_policy::compiled_rubric`]).
    ///
    /// # Errors
    ///
    /// Returns the [`CompiledRubricError`] of the first rubric that does not load: a gate never
    /// decides on a rubric that fails its checks.
    pub fn compiled() -> Result<Self, CompiledRubricError> {
        Ok(Self {
            triage: Some(compiled_rubric(Gate::Triage)?),
            plan: Some(compiled_rubric(Gate::Plan)?),
            tool_watchdog: Some(compiled_rubric(Gate::ToolWatchdog)?),
            pr_review: Some(compiled_rubric(Gate::PrReview)?),
        })
    }

    /// The rubric of `gate`, if any.
    #[must_use]
    pub const fn of(&self, gate: Gate) -> Option<&Rubric> {
        match gate {
            Gate::Triage => self.triage.as_ref(),
            Gate::Plan => self.plan.as_ref(),
            Gate::ToolWatchdog => self.tool_watchdog.as_ref(),
            Gate::PrReview => self.pr_review.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::units::Cost;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use krixis_core::gate::Gate;
    use krixis_policy::compiled_rubric;

    use super::{
        DEFAULT_ARCHIVE_MAX_BYTES, DEFAULT_DAILY_WRITE_CAP, DEFAULT_OUTPUT_LIMIT,
        DEFAULT_PREVIEW_LIMIT, GitHubWriteSettings, MAX_PATCH_BYTES, PrefetchSettings, Rubrics,
        SandboxSettings,
    };
    use crate::github::Repository;

    #[test]
    fn the_compiled_rubrics_fill_every_gate() {
        let rubrics = Rubrics::compiled().expect("the compiled rubrics should load");

        for gate in [Gate::Triage, Gate::Plan, Gate::ToolWatchdog, Gate::PrReview] {
            assert_eq!(
                rubrics.of(gate),
                Some(&compiled_rubric(gate).expect("the rubric should load")),
                "the rubric of {gate:?} should be the compiled one"
            );
        }
    }

    #[test]
    fn missing_github_settings_deny_every_write() {
        let missing: GitHubWriteSettings = serde_json::from_value(json!({})).expect("parses");

        assert!(missing.managed_repositories.is_empty());
        assert_eq!(missing.daily_write_cap, DEFAULT_DAILY_WRITE_CAP);
        assert_eq!(missing, GitHubWriteSettings::default());
    }

    #[test]
    fn github_settings_read_owner_slash_name_and_refuse_anything_else() {
        let settings: GitHubWriteSettings = serde_json::from_value(json!({
            "managed_repositories": ["Mechanema/Krixis"],
            "daily_write_cap": 3,
        }))
        .expect("parses");

        assert_eq!(
            settings.managed_repositories,
            [Repository::parse("Mechanema/Krixis").expect("valid")]
        );
        assert_eq!(settings.daily_write_cap, 3);
        assert!(
            serde_json::from_value::<GitHubWriteSettings>(json!({
                "managed_repositories": ["mechanema"],
            }))
            .is_err(),
            "a repository without its owner is refused"
        );
        assert!(
            serde_json::from_value::<GitHubWriteSettings>(json!({"daily_write_cap": -1})).is_err()
        );
    }

    #[test]
    fn the_preview_is_a_quarter_of_the_threshold() {
        assert_eq!(DEFAULT_OUTPUT_LIMIT.max_bytes(), 16 * 1024);
        assert_eq!(
            DEFAULT_PREVIEW_LIMIT.max_bytes() * 4,
            DEFAULT_OUTPUT_LIMIT.max_bytes()
        );
    }

    #[test]
    fn run_time_is_charged_per_millisecond_rounded_up() {
        let sandbox = SandboxSettings {
            timeout_ms: 60_000,
            wait_ms: 1_000,
            poll_interval_ms: 5_000,
            stdout_limit: None,
            stderr_limit: None,
            read_max_bytes: None,
            diff_max_bytes: None,
            archive_max_bytes: DEFAULT_ARCHIVE_MAX_BYTES,
            prefetch: PrefetchSettings::default(),
            cost_per_second: Cost(1_000),
        };

        assert_eq!(sandbox.cost(1), Cost(1));
        assert_eq!(sandbox.cost(1_500), Cost(1_500));
        assert_eq!(sandbox.estimate(), Cost(60_000));
    }

    fn sandbox_json(diff_max_bytes: Option<u64>) -> serde_json::Value {
        let mut sandbox = json!({
            "timeout_ms": 60_000,
            "wait_ms": 1_000,
            "poll_interval_ms": 5_000,
            "cost_per_second": 1_000,
        });
        if let Some(limit) = diff_max_bytes {
            sandbox["diff_max_bytes"] = json!(limit);
        }
        sandbox
    }

    #[test]
    fn the_loop_asks_for_the_patch_cap_unless_the_settings_set_a_lower_limit() {
        let default: SandboxSettings =
            serde_json::from_value(sandbox_json(None)).expect("the settings should parse");
        let lower: SandboxSettings =
            serde_json::from_value(sandbox_json(Some(1_024))).expect("the settings should parse");
        let cap: SandboxSettings = serde_json::from_value(sandbox_json(Some(MAX_PATCH_BYTES)))
            .expect("the settings should parse");

        assert_eq!(MAX_PATCH_BYTES, 16 * 1024 * 1024);
        assert_eq!(default.patch_max_bytes(), MAX_PATCH_BYTES);
        assert_eq!(lower.patch_max_bytes(), 1_024);
        assert_eq!(cap.patch_max_bytes(), MAX_PATCH_BYTES);
    }

    #[test]
    fn the_settings_refuse_a_patch_limit_above_the_cap() {
        let error =
            serde_json::from_value::<SandboxSettings>(sandbox_json(Some(MAX_PATCH_BYTES + 1)))
                .expect_err("a limit above the cap should be refused");

        assert!(error.to_string().contains("MAX_PATCH_BYTES"), "{error}");
    }

    #[test]
    fn a_patch_limit_set_in_code_above_the_cap_still_asks_for_the_cap() {
        let mut sandbox: SandboxSettings =
            serde_json::from_value(sandbox_json(None)).expect("the settings should parse");
        sandbox.diff_max_bytes = Some(u64::MAX);

        assert_eq!(sandbox.patch_max_bytes(), MAX_PATCH_BYTES);
    }
}
