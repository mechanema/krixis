// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! How long the factory keeps each kind of data (issue #17): section 10 of the specification,
//! "Audit Trail and Retention".
//!
//! One constant per data kind. The values are set here, in code; the operator applies the rules
//! of the R2 bucket with Wrangler, as `docs/how-to/lock-the-audit-trail.md` writes them, and a
//! test keeps that how-to and these constants in step.
//!
//! - [`RUN_ARTIFACTS`]: the keys under `runs/` of the artifacts bucket. A lifecycle rule deletes
//!   them, and no lock holds them: they hold private code, diffs and issue text, and a leaked
//!   secret must stay deletable.
//! - [`AUDIT_TRAIL`]: the decision records and the transition records, under `audit/`. A bucket
//!   lock keeps them from being deleted or overwritten, and a lifecycle rule deletes them once the
//!   lock ends.
//! - [`TRACES`] and [`LOGS`]: what Workers Logs and Workers traces keep. Cloudflare fixes it, and
//!   the operator sets the retention of an OpenTelemetry destination to the same value.
//! - [`SANDBOX_SNAPSHOTS`]: none. The Container of a run takes no snapshot, and its disk ends
//!   with it.
//!
//! Bucket lock rules take precedence over lifecycle rules: an object that a lock holds is not
//! deleted. [`contradictions`] lists each lifecycle rule that would delete an object before a lock
//! that covers it ends, and each lock on the run artifacts; the rules below have none.

use alloc::vec::Vec;

/// How long a kind of data is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Retention {
    /// Kept this many days after it is written, then deleted.
    Days(u32),
    /// Never kept: the factory does not make this data.
    NotKept,
}

impl Retention {
    /// The number of days, or `None` for data that is not kept.
    #[must_use]
    pub const fn days(self) -> Option<u32> {
        match self {
            Self::Days(days) => Some(days),
            Self::NotKept => None,
        }
    }
}

/// The run artifacts under `runs/<run_id>/`: the intent, the plans, the questions, the patches,
/// the large tool outputs and the full logs of the hard gates. 90 days: long enough to review the
/// pull request and look into an incident, short enough to limit how long private code stays in
/// the bucket.
pub const RUN_ARTIFACTS: Retention = Retention::Days(90);

/// The audit trail under `audit/<run_id>/`: the decision records and the transition records. 365
/// days: a year of decisions to audit. They hold identifiers, states, scores and hashes only.
pub const AUDIT_TRAIL: Retention = Retention::Days(365);

/// Workers traces: 7 days, the retention of Workers traces. Tracing is off: `wrangler.jsonc` does
/// not turn it on.
pub const TRACES: Retention = Retention::Days(7);

/// Workers Logs and the logs of the containers: 7 days, the longest retention of Workers Logs.
pub const LOGS: Retention = Retention::Days(7);

/// The snapshots of the sandbox: none. A Container snapshot needs the `durable_object` scheduling
/// policy, and the Container of a run uses the default policy; its disk ends with it.
pub const SANDBOX_SNAPSHOTS: Retention = Retention::NotKept;

/// A kind of data that the factory keeps, or could keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataKind {
    /// [`RUN_ARTIFACTS`].
    RunArtifacts,
    /// [`AUDIT_TRAIL`]: the decision records of the issue (#17), with the transition records that
    /// share their chain.
    AuditTrail,
    /// [`TRACES`].
    Traces,
    /// [`LOGS`].
    Logs,
    /// [`SANDBOX_SNAPSHOTS`].
    SandboxSnapshots,
}

impl DataKind {
    /// Every kind of data.
    pub const ALL: [Self; 5] = [
        Self::RunArtifacts,
        Self::AuditTrail,
        Self::Traces,
        Self::Logs,
        Self::SandboxSnapshots,
    ];

    /// How long the kind is kept.
    #[must_use]
    pub const fn retention(self) -> Retention {
        match self {
            Self::RunArtifacts => RUN_ARTIFACTS,
            Self::AuditTrail => AUDIT_TRAIL,
            Self::Traces => TRACES,
            Self::Logs => LOGS,
            Self::SandboxSnapshots => SANDBOX_SNAPSHOTS,
        }
    }

    /// The prefix of the kind in the artifacts bucket, for the kinds that R2 holds.
    #[must_use]
    pub const fn prefix(self) -> Option<&'static str> {
        match self {
            Self::RunArtifacts => Some(RUN_ARTIFACTS_PREFIX),
            Self::AuditTrail => Some(AUDIT_TRAIL_PREFIX),
            Self::Traces | Self::Logs | Self::SandboxSnapshots => None,
        }
    }
}

/// The R2 bucket of the run artifacts and the audit trail, the `ARTIFACTS` binding of
/// `krixis-worker`.
pub const ARTIFACTS_BUCKET: &str = "krixis-artifacts";

/// The prefix of the run artifacts in [`ARTIFACTS_BUCKET`].
pub const RUN_ARTIFACTS_PREFIX: &str = "runs/";

/// The prefix of the audit trail in [`ARTIFACTS_BUCKET`].
pub const AUDIT_TRAIL_PREFIX: &str = "audit/";

/// A bucket lock rule: no object under `prefix` is deleted or overwritten for `days` days after
/// it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LockRule {
    /// The name of the rule in the bucket.
    pub name: &'static str,
    /// The prefix that the rule covers.
    pub prefix: &'static str,
    /// How many days the rule holds each object.
    pub days: u32,
}

/// A lifecycle rule: each object under `prefix` is deleted `days` days after it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LifecycleRule {
    /// The name of the rule in the bucket.
    pub name: &'static str,
    /// The prefix that the rule covers.
    pub prefix: &'static str,
    /// After how many days the rule deletes each object.
    pub days: u32,
}

/// The bucket lock rules of [`ARTIFACTS_BUCKET`]: the audit trail only.
pub const LOCK_RULES: [LockRule; 1] = [LockRule {
    name: "audit-trail",
    prefix: AUDIT_TRAIL_PREFIX,
    days: 365,
}];

/// The lifecycle rules of [`ARTIFACTS_BUCKET`]: one per kind of data that it holds.
pub const LIFECYCLE_RULES: [LifecycleRule; 2] = [
    LifecycleRule {
        name: "run-artifacts",
        prefix: RUN_ARTIFACTS_PREFIX,
        days: 90,
    },
    LifecycleRule {
        name: "audit-trail",
        prefix: AUDIT_TRAIL_PREFIX,
        days: 365,
    },
];

/// A pair of rules of the bucket that disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Contradiction {
    /// The lifecycle rule would delete an object that the lock still holds: the lock wins, and the
    /// lifecycle rule says less than it does.
    ExpiresUnderLock {
        /// The lock rule.
        lock: LockRule,
        /// The lifecycle rule.
        lifecycle: LifecycleRule,
    },
    /// The lock covers run artifacts: a leaked secret could not be deleted from them.
    LocksRunArtifacts {
        /// The lock rule.
        lock: LockRule,
    },
}

/// The contradictions between `locks` and `lifecycles`. Two rules overlap when the prefix of one
/// starts with the prefix of the other; an empty prefix covers the whole bucket.
#[must_use]
pub fn contradictions(locks: &[LockRule], lifecycles: &[LifecycleRule]) -> Vec<Contradiction> {
    let mut found = Vec::new();
    for lock in locks {
        if overlap(lock.prefix, RUN_ARTIFACTS_PREFIX) {
            found.push(Contradiction::LocksRunArtifacts { lock: *lock });
        }
        for lifecycle in lifecycles {
            if overlap(lock.prefix, lifecycle.prefix) && lifecycle.days < lock.days {
                found.push(Contradiction::ExpiresUnderLock {
                    lock: *lock,
                    lifecycle: *lifecycle,
                });
            }
        }
    }
    found
}

fn overlap(left: &str, right: &str) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;

    use similar_asserts::assert_eq;

    use super::{
        ARTIFACTS_BUCKET, AUDIT_TRAIL, Contradiction, DataKind, LIFECYCLE_RULES, LOCK_RULES,
        LifecycleRule, LockRule, RUN_ARTIFACTS, Retention, contradictions,
    };

    /// The how-to that applies the rules of the bucket.
    const HOW_TO: &str = include_str!("../../../docs/how-to/lock-the-audit-trail.md");

    /// The pinned Wrangler of the how-to, as the Makefile pins it (`WRANGLER_VERSION`).
    const WRANGLER: &str = "npx wrangler@4.170.0";

    /// The arguments of each command of the how-to that starts with `command`.
    fn commands(command: &str) -> Vec<Vec<String>> {
        let start = format!("{WRANGLER} {command} ");
        HOW_TO
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_prefix(start.as_str()))
            .map(|arguments| arguments.split_whitespace().map(String::from).collect())
            .collect()
    }

    /// The value of `--flag` in `arguments`.
    fn flag<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
        arguments
            .iter()
            .position(|argument| argument == flag)
            .and_then(|index| arguments.get(index + 1))
            .map(String::as_str)
    }

    #[test]
    fn the_rules_of_the_bucket_do_not_contradict() {
        assert_eq!(contradictions(&LOCK_RULES, &LIFECYCLE_RULES), Vec::new());
    }

    #[test]
    fn a_lifecycle_shorter_than_a_lock_or_a_lock_on_the_run_artifacts_contradicts() {
        let lock = LockRule {
            name: "all",
            prefix: "",
            days: 30,
        };
        let lifecycle = LifecycleRule {
            name: "audit",
            prefix: "audit/",
            days: 7,
        };

        let found = contradictions(&[lock], &[lifecycle]);

        assert_eq!(
            found,
            [
                Contradiction::LocksRunArtifacts { lock },
                Contradiction::ExpiresUnderLock { lock, lifecycle },
            ]
        );
    }

    #[test]
    fn each_kind_that_r2_holds_has_one_lifecycle_rule_of_its_retention() {
        for kind in DataKind::ALL {
            let Some(prefix) = kind.prefix() else {
                continue;
            };
            let rules: Vec<u32> = LIFECYCLE_RULES
                .iter()
                .filter(|rule| rule.prefix == prefix)
                .map(|rule| rule.days)
                .collect();

            assert_eq!(
                rules,
                kind.retention().days().into_iter().collect::<Vec<_>>(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn the_lock_holds_the_audit_trail_for_its_retention_and_nothing_else() {
        assert_eq!(
            LOCK_RULES.map(|rule| (rule.prefix, Retention::Days(rule.days))),
            [(
                DataKind::AuditTrail.prefix().unwrap_or_default(),
                AUDIT_TRAIL
            )]
        );
        assert_eq!(RUN_ARTIFACTS, Retention::Days(90));
    }

    #[test]
    fn the_how_to_applies_the_lock_rules_of_the_code() {
        let documented: Vec<(String, String, String)> = commands("r2 bucket lock add")
            .iter()
            .map(|arguments| {
                assert_eq!(
                    arguments.first().map(String::as_str),
                    Some(ARTIFACTS_BUCKET),
                    "{arguments:?}"
                );
                (
                    flag(arguments, "--name").unwrap_or_default().to_owned(),
                    flag(arguments, "--prefix").unwrap_or_default().to_owned(),
                    flag(arguments, "--retention-days")
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        let code: Vec<(String, String, String)> = LOCK_RULES
            .iter()
            .map(|rule| (rule.name.into(), rule.prefix.into(), rule.days.to_string()))
            .collect();

        assert_eq!(documented, code);
    }

    #[test]
    fn the_how_to_applies_the_lifecycle_rules_of_the_code() {
        let documented: Vec<(String, String, String)> = commands("r2 bucket lifecycle add")
            .iter()
            .map(|arguments| {
                assert_eq!(
                    arguments.first().map(String::as_str),
                    Some(ARTIFACTS_BUCKET),
                    "{arguments:?}"
                );
                (
                    flag(arguments, "--name").unwrap_or_default().to_owned(),
                    flag(arguments, "--prefix").unwrap_or_default().to_owned(),
                    flag(arguments, "--expire-days")
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        let code: Vec<(String, String, String)> = LIFECYCLE_RULES
            .iter()
            .map(|rule| (rule.name.into(), rule.prefix.into(), rule.days.to_string()))
            .collect();

        assert_eq!(documented, code);
    }

    #[test]
    fn the_how_to_states_the_retention_of_logs_and_traces() {
        for (kind, phrase) in [(DataKind::Logs, "logs"), (DataKind::Traces, "traces")] {
            let days = kind.retention().days().unwrap_or_default();

            assert!(
                HOW_TO.contains(&format!("{days} days for {phrase}")),
                "the how-to should say \"{days} days for {phrase}\""
            );
        }
    }
}
