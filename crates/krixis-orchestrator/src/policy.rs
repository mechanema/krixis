// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The policy checks of each tool call: `krixis-policy` behind [`krixis_agent::PolicyCheck`].

use alloc::string::String;
use alloc::vec::Vec;

use krixis_agent::PolicyCheck;
use krixis_agent::ToolInput;
use krixis_agent::tool::{ReadFile, RunCommand, WriteFile};
use krixis_core::gate::PolicyVerdict;
use krixis_core::run::Agent;
use krixis_policy::{
    Case, CommandVerdict, ForbiddenPaths, Override, PathError, PathVerdict, Pattern, PatternError,
    RepoPath, check_command,
};

use crate::intent::Intent;

/// The policy checks of the tool calls of one run, built from its intent.
///
/// | Tool          | Checks                                                                               |
/// | ------------- | ------------------------------------------------------------------------------------ |
/// | `write_file`  | The Coder only. [`RepoPath`], then [`ForbiddenPaths`] (#11), then `allowed_paths`.   |
/// | `read_file`   | [`RepoPath`]: the path stays in the repository.                                      |
/// | `run_command` | [`RepoPath`] on `cwd`, then [`check_command`] (#12): allow, review or deny.          |
/// | `show_diff`   | None: it reads the patch, and names no path.                                         |
/// | `retrieve_context` | [`ContextRef`]: the id names a stored output of this run; the range is not empty. |
///
/// - `allowed_paths` matches with [`Case::Sensitive`]: the final diff gate can match exactly
///   (section 7, "Case"), and this check is early feedback to the Coder. An empty list, or an
///   invalid pattern, denies every write.
/// - The specification checks the forbidden paths on what the change writes: the final diff, and
///   each `write_file` as early feedback. It asks no check of the paths that an agent reads, so
///   `read_file` only checks that the path stays in the repository. The sandbox agent refuses a
///   real path outside the workspace, symbolic links included.
/// - A `cwd` that names the repository root, such as `.`, is the root: [`RepoPath`] refuses it as
///   empty, and it escapes nothing. Every other `cwd` that does not normalize is denied.
/// - A `review` verdict asks the tool watchdog before the command runs.
/// - `retrieve_context` reads R2, never the sandbox. Its id was parsed when the reply was read,
///   and is parsed again here; the loop builds the key from the parsed id and the run id, and
///   bounds the range itself (issue #22).
///
/// [`ContextRef`]: krixis_agent::ContextRef
#[derive(Debug, Clone)]
pub struct RunPolicy {
    forbidden: ForbiddenPaths,
    allowed: Result<Vec<Pattern>, PatternError>,
}

/// The verdict on one tool call, with why it is not an allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The verdict.
    pub verdict: PolicyVerdict,
    /// Why the call is denied or reviewed, for the logs.
    pub reason: Option<String>,
}

impl Checked {
    const fn allow() -> Self {
        Self {
            verdict: PolicyVerdict::Allow,
            reason: None,
        }
    }

    fn deny(reason: impl Into<String>) -> Self {
        Self {
            verdict: PolicyVerdict::Deny,
            reason: Some(reason.into()),
        }
    }
}

impl RunPolicy {
    /// The checks of the run of `intent`.
    #[must_use]
    pub fn new(intent: &Intent) -> Self {
        let forbidden = ForbiddenPaths::new(
            &intent.forbidden_paths,
            intent.overrides.iter().map(Override::from),
        );
        let allowed = intent
            .allowed_paths
            .iter()
            .map(|pattern| Pattern::new(pattern))
            .collect();
        Self { forbidden, allowed }
    }

    /// The verdict on `input`, a tool call of `agent`, with its reason.
    #[must_use]
    pub fn check(&self, agent: Agent, input: &ToolInput) -> Checked {
        match input {
            ToolInput::ReadFile(ReadFile { path }) => match RepoPath::new(path) {
                Ok(_) => Checked::allow(),
                Err(error) => Checked::deny(error.to_string()),
            },
            ToolInput::WriteFile(WriteFile { path, .. }) => self.check_write(agent, path),
            ToolInput::RunCommand(RunCommand { argv, cwd }) => check_run(argv, cwd.as_deref()),
            ToolInput::ShowDiff => Checked::allow(),
            ToolInput::RetrieveContext(read) => match read.reference() {
                Ok(_) if read.length == Some(0) => Checked::deny("the range is empty"),
                Ok(_) => Checked::allow(),
                Err(error) => Checked::deny(error.to_string()),
            },
        }
    }

    fn check_write(&self, agent: Agent, path: &str) -> Checked {
        if agent != Agent::Coder {
            return Checked::deny("only the Coder writes files");
        }
        let path = match RepoPath::new(path) {
            Ok(path) => path,
            Err(error) => return Checked::deny(error.to_string()),
        };
        match self.forbidden.check(&path) {
            PathVerdict::Denied(denial) => {
                return Checked::deny(format!("{path} is a forbidden path: {denial:?}"));
            }
            PathVerdict::Overridden(lifts) => {
                for lift in lifts {
                    tracing::info!(
                        path = %path,
                        entry = %lift.entry,
                        maintainer = %lift.maintainer,
                        at = %lift.at,
                        "a maintainer override allows a forbidden path"
                    );
                }
            }
            PathVerdict::Allowed => {}
        }
        match &self.allowed {
            Err(error) => Checked::deny(format!("allowed_paths is invalid: {error}")),
            Ok(patterns) if patterns.is_empty() => {
                Checked::deny("allowed_paths is empty: it denies every write")
            }
            Ok(patterns) => {
                if patterns
                    .iter()
                    .any(|pattern| pattern.matches(&path, Case::Sensitive))
                {
                    Checked::allow()
                } else {
                    Checked::deny(format!("{path} is outside allowed_paths"))
                }
            }
        }
    }
}

/// The checks of `run_command`: the working directory, then the command allowlist.
fn check_run(argv: &[String], cwd: Option<&str>) -> Checked {
    if let Some(cwd) = cwd {
        match RepoPath::new(cwd) {
            // The working directory is the repository root.
            Ok(_) | Err(PathError::Empty { .. }) => {}
            Err(error) => return Checked::deny(format!("cwd: {error}")),
        }
    }
    match check_command(argv) {
        CommandVerdict::Allow(_) => Checked::allow(),
        CommandVerdict::Review(rule) => Checked {
            verdict: PolicyVerdict::Review,
            reason: Some(format!("`{rule}` asks the tool watchdog")),
        },
        CommandVerdict::Deny(denial) => Checked::deny(denial.to_string()),
    }
}

impl PolicyCheck for RunPolicy {
    fn verdict(&self, agent: Agent, input: &ToolInput) -> PolicyVerdict {
        let checked = self.check(agent, input);
        if let Some(reason) = &checked.reason {
            tracing::info!(?agent, tool = input.tool().name(), verdict = ?checked.verdict, %reason,
                "policy checks of a tool call");
        }
        checked.verdict
    }
}

#[cfg(test)]
mod tests {
    use krixis_agent::ToolInput;
    use krixis_agent::tool::{ReadFile, RetrieveContext, RunCommand, WriteFile};
    use krixis_core::gate::PolicyVerdict;
    use krixis_core::id::{Login, RunId};
    use krixis_core::run::Agent;
    use krixis_core::units::Timestamp;
    use similar_asserts::assert_eq;

    use super::RunPolicy;
    use crate::intent::{Intent, IntentOverride};

    fn intent(allowed: &[&str], forbidden: &[&str]) -> Intent {
        Intent {
            run_id: RunId::new("krixis-policy").expect("the run id should be valid"),
            title: "t".to_owned(),
            body: "b".to_owned(),
            allowed_paths: allowed.iter().map(|path| (*path).to_owned()).collect(),
            forbidden_paths: forbidden.iter().map(|path| (*path).to_owned()).collect(),
            overrides: Vec::new(),
            repository: None,
            issue: None,
            base: None,
        }
    }

    fn write(path: &str) -> ToolInput {
        ToolInput::WriteFile(WriteFile {
            path: path.to_owned(),
            content: "x".to_owned(),
        })
    }

    fn run(argv: &[&str], cwd: Option<&str>) -> ToolInput {
        ToolInput::RunCommand(RunCommand {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: cwd.map(str::to_owned),
        })
    }

    fn verdict(policy: &RunPolicy, agent: Agent, input: &ToolInput) -> PolicyVerdict {
        policy.check(agent, input).verdict
    }

    #[test]
    fn writes_need_an_allowed_path_that_is_not_forbidden() {
        let policy = RunPolicy::new(&intent(&["src/**"], &["src/secret/**"]));

        assert_eq!(
            verdict(&policy, Agent::Coder, &write("src/lib.rs")),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &write("README.md")),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &write("src/secret/key.rs")),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(
                &policy,
                Agent::Coder,
                &write("src/../.github/workflows/ci.yml")
            ),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &write("../outside.rs")),
            PolicyVerdict::Deny
        );
    }

    #[test]
    fn the_built_in_list_wins_over_allowed_paths() {
        let policy = RunPolicy::new(&intent(&["**"], &[]));

        for path in [
            ".github/workflows/ci.yml",
            "crates/a/build.rs",
            "CARGO.LOCK",
        ] {
            assert_eq!(
                verdict(&policy, Agent::Coder, &write(path)),
                PolicyVerdict::Deny,
                "{path} should be denied"
            );
        }
    }

    #[test]
    fn allowed_paths_match_with_exact_case() {
        let policy = RunPolicy::new(&intent(&["src/**"], &[]));

        assert_eq!(
            verdict(&policy, Agent::Coder, &write("SRC/lib.rs")),
            PolicyVerdict::Deny
        );
    }

    #[test]
    fn an_empty_or_invalid_allowed_list_denies_every_write() {
        for allowed in [&[][..], &["/src/**"][..]] {
            let policy = RunPolicy::new(&intent(allowed, &[]));

            assert_eq!(
                verdict(&policy, Agent::Coder, &write("src/lib.rs")),
                PolicyVerdict::Deny,
                "{allowed:?} should deny every write"
            );
        }
    }

    #[test]
    fn an_override_lifts_one_entry_for_one_path() {
        let mut intent = intent(&["**"], &[]);
        intent.overrides.push(IntentOverride {
            entry: "**/Cargo.lock".to_owned(),
            path: "Cargo.lock".to_owned(),
            maintainer: Login::new("maintainer"),
            at: Timestamp(1),
        });
        let policy = RunPolicy::new(&intent);

        assert_eq!(
            verdict(&policy, Agent::Coder, &write("Cargo.lock")),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &write("crates/a/Cargo.lock")),
            PolicyVerdict::Deny
        );
    }

    #[test]
    fn only_the_coder_writes() {
        let policy = RunPolicy::new(&intent(&["**"], &[]));

        for agent in [Agent::Architect, Agent::Critic] {
            assert_eq!(
                verdict(&policy, agent, &write("src/lib.rs")),
                PolicyVerdict::Deny
            );
        }
    }

    #[test]
    fn reads_stay_in_the_repository() {
        let policy = RunPolicy::new(&intent(&[], &[]));
        let read = |path: &str| {
            ToolInput::ReadFile(ReadFile {
                path: path.to_owned(),
            })
        };

        assert_eq!(
            verdict(&policy, Agent::Critic, &read("src/lib.rs")),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(&policy, Agent::Critic, &read("/etc/passwd")),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(&policy, Agent::Critic, &read("src/../../x")),
            PolicyVerdict::Deny
        );
    }

    #[test]
    fn commands_follow_the_allowlist_and_their_cwd_stays_in_the_repository() {
        let policy = RunPolicy::new(&intent(&[], &[]));

        assert_eq!(
            verdict(&policy, Agent::Coder, &run(&["cargo", "test"], None)),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &run(&["cargo", "test"], Some("."))),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(
                &policy,
                Agent::Coder,
                &run(&["cargo", "test"], Some("crates/a"))
            ),
            PolicyVerdict::Allow
        );
        assert_eq!(
            verdict(
                &policy,
                Agent::Coder,
                &run(&["cargo", "test"], Some("../.."))
            ),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(
                &policy,
                Agent::Coder,
                &run(&["cargo", "test"], Some("/tmp"))
            ),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &run(&["git", "push"], None)),
            PolicyVerdict::Deny
        );
        assert_eq!(
            verdict(&policy, Agent::Coder, &run(&["sed", "-n", "1p", "a"], None)),
            PolicyVerdict::Review
        );
    }

    #[test]
    fn show_diff_needs_no_check() {
        let policy = RunPolicy::new(&intent(&[], &[]));

        assert_eq!(
            verdict(&policy, Agent::Critic, &ToolInput::ShowDiff),
            PolicyVerdict::Allow
        );
    }

    #[test]
    fn a_context_read_names_a_stored_output_of_the_run_and_a_range() {
        let policy = RunPolicy::new(&intent(&[], &[]));
        let read = |id: &str, length: Option<u64>| {
            ToolInput::RetrieveContext(RetrieveContext {
                id: id.to_owned(),
                offset: 0,
                length,
            })
        };

        for agent in [Agent::Architect, Agent::Coder, Agent::Critic] {
            assert_eq!(
                verdict(&policy, agent, &read("context/output-12.txt", None)),
                PolicyVerdict::Allow
            );
            assert_eq!(
                verdict(&policy, agent, &read("logs/30-lint.log", Some(1_024))),
                PolicyVerdict::Allow
            );
        }
        for id in [
            "runs/krixis-other/context/output-12.txt",
            "context/output-12.txt/../../../audit/krixis-policy/transitions/1.json",
            "context/patch-1.patch",
            "intent.json",
        ] {
            assert_eq!(
                verdict(&policy, Agent::Coder, &read(id, None)),
                PolicyVerdict::Deny,
                "{id} should be denied"
            );
        }
        assert_eq!(
            verdict(
                &policy,
                Agent::Coder,
                &read("context/output-12.txt", Some(0))
            ),
            PolicyVerdict::Deny
        );
    }
}
