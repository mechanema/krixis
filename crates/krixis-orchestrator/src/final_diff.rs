// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The final diff gate, in the control plane (section 7, "Final Diff Gate").
//!
//! The loop runs [`final_diff`] on the patch of each `Coding` iteration, when it arrives, and the
//! state machine reads its outcome after the sandbox gates. The rules are those of
//! [`krixis_policy::check_final_diff`] (issue #10): this module only passes in the scope of the
//! intent, and keeps every reason of a failure for the next turn of the Coder.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use krixis_core::gate::HardGateOutcome;
use krixis_policy::{ForbiddenPaths, Override, check_final_diff};

use crate::intent::Intent;

/// The outcome of the final diff gate on one patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalDiff {
    /// Whether the patch passes.
    pub outcome: HardGateOutcome,
    /// Every reason why it fails, for the Coder and the logs.
    pub reason: Option<String>,
}

/// The final diff gate on `patch`, the patch of the sandbox agent against the baseline, with the
/// `allowed_paths`, the `forbidden_paths` and the overrides of `intent`.
///
/// Each override that lifts a built-in entry for a path of the patch is logged: section 7 asks the
/// run's Durable Object to log them.
#[must_use]
pub fn final_diff(patch: &[u8], intent: &Intent) -> FinalDiff {
    let forbidden = ForbiddenPaths::new(
        &intent.forbidden_paths,
        intent.overrides.iter().map(Override::from),
    );
    let verdict = check_final_diff(patch, &intent.allowed_paths, &forbidden);
    for lift in verdict.overrides() {
        tracing::info!(
            entry = %lift.entry,
            path = %lift.path,
            maintainer = %lift.maintainer,
            at = %lift.at,
            "a maintainer override lifts a forbidden path of the final diff"
        );
    }
    let failures: Vec<String> = verdict.failures().iter().map(ToString::to_string).collect();
    FinalDiff {
        outcome: verdict.outcome(),
        reason: (!failures.is_empty()).then(|| failures.join("; ")),
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::HardGateOutcome;
    use krixis_core::id::RunId;
    use similar_asserts::assert_eq;

    use super::final_diff;
    use crate::intent::Intent;

    fn intent() -> Intent {
        Intent {
            run_id: RunId::new("krixis-diff").expect("the run id should be valid"),
            title: "t".to_owned(),
            body: "b".to_owned(),
            allowed_paths: vec!["src/**".to_owned()],
            forbidden_paths: Vec::new(),
            overrides: Vec::new(),
            repository: None,
            issue: None,
            base: None,
        }
    }

    /// A patch that adds `path`, as `git diff` writes it.
    fn new_file(path: &str) -> Vec<u8> {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\nindex {}..{}\n--- /dev/null\n\
             +++ b/{path}\n@@ -0,0 +1 @@\n+x\n",
            "0".repeat(40),
            "2".repeat(40)
        )
        .into_bytes()
    }

    #[test]
    fn a_patch_inside_the_scope_of_the_intent_passes() {
        let verdict = final_diff(&new_file("src/lib.rs"), &intent());

        assert_eq!(verdict.outcome, HardGateOutcome::Pass);
        assert_eq!(verdict.reason, None);
    }

    #[test]
    fn a_patch_outside_the_scope_fails_with_its_reasons() {
        let verdict = final_diff(&new_file("docs/notes.md"), &intent());

        assert_eq!(verdict.outcome, HardGateOutcome::Fail);
        assert!(
            verdict
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("docs/notes.md")),
            "{verdict:?}"
        );
    }

    #[test]
    fn an_empty_patch_fails() {
        let verdict = final_diff(b"", &intent());

        assert_eq!(verdict.outcome, HardGateOutcome::Fail);
    }
}
