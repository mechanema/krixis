// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The single check point of every GitHub write, before any token is minted (issue #14).
//!
//! [`ManagedGuard`] allows a write only when, in this order:
//!
//! 1. `managed_repositories` is not empty, and holds the managed repository of the run, ignoring
//!    case;
//! 2. the target resolves: the managed repository itself for a comment or a pull request, its fork
//!    by the fixed rule of [`GitHubSettings::fork_of`] for a push, and that fork is not a managed
//!    repository;
//! 3. the ledger of the managed repository gives the write a slot of the daily write cap
//!    ([`WriteCap`]).
//!
//! The fork is not a managed repository, so a push is checked through the managed repository it
//! derives from, and counted on its cap: the cap of a repository bounds every write of its runs.
//!
//! A read passes the same check point ([`WriteGuard::authorize_read`]): the base of a run and the
//! tarball of its target commit, on the managed repository (issue #7). Only step 1 applies: a read
//! reaches the managed repository itself, and takes no slot of the daily write cap, since the cap
//! is a brake on what the factory changes on GitHub, and a read changes nothing.

use alloc::format;
use alloc::string::String;

use krixis_core::id::{CommandId, RunId};
use krixis_core::run::GitHubWrite;
use krixis_core::units::Timestamp;

use super::cap::{Reservation, Reserved, UtcDay, WriteCap, WriteKey};
use super::repository::Repository;
use super::settings::GitHubSettings;
use crate::settings::GitHubWriteSettings;

/// Why [`NoWritesYet`] denies every write.
pub const WRITES_OFF: &str = "GitHub writes are off in this host: it has no managed_repositories \
                              check and no daily write cap (issue #14)";

/// The `alert` field of the log when the daily write cap of a repository is reached.
pub const CAP_REACHED_ALERT: &str = "krixis.write_cap.reached";

/// The kind of a GitHub write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteKind {
    /// The question of a `clarify` outcome, as a comment on the issue.
    Question,
    /// The commit and the branch of the final patch, on the fork.
    PushToFork,
    /// The pull request from the fork to the managed repository.
    OpenPullRequest,
    /// The comment that says why the run ended in `Escalated` or `Closed`.
    Notice,
}

impl From<&GitHubWrite> for WriteKind {
    fn from(write: &GitHubWrite) -> Self {
        match write {
            GitHubWrite::Question => Self::Question,
            GitHubWrite::PushToFork => Self::PushToFork,
            GitHubWrite::OpenPullRequest { .. } => Self::OpenPullRequest,
            GitHubWrite::Notice { .. } => Self::Notice,
        }
    }
}

/// A write that asks to pass the check point.
#[derive(Debug, Clone, Copy)]
pub struct GuardedWrite<'a> {
    /// The run.
    pub run_id: &'a RunId,
    /// The idempotency key of the command: a retry keeps it.
    pub key: CommandId,
    /// The kind of write.
    pub kind: WriteKind,
    /// The managed repository of the run. Every write is checked against it, a push to the fork
    /// included: the fork derives from it.
    pub managed: &'a Repository,
    /// The repository that the token reaches: the managed repository, or its fork for
    /// [`WriteKind::PushToFork`].
    pub target: &'a Repository,
    /// The time of the write, from the clock of the run: the daily write cap counts its UTC day.
    pub now: Timestamp,
}

/// A read that asks to pass the check point: the base of a run, or the tarball of its target
/// commit. It reaches the managed repository of the run, and nothing else.
#[derive(Debug, Clone, Copy)]
pub struct GuardedRead<'a> {
    /// The run.
    pub run_id: &'a RunId,
    /// The managed repository of the run: the one repository that the read reaches.
    pub managed: &'a Repository,
}

/// A write that the check point denied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WriteDenied(pub String);

/// The check point of every GitHub write. The client calls it once per write, after routing and
/// before any HTTP request: a denied write mints no token and reaches no API.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the daily cap of #14 lives in a Durable Object, whose \
              futures are not Send"
)]
pub trait WriteGuard {
    /// Allows `write`, or says why not.
    ///
    /// # Errors
    ///
    /// Returns a [`WriteDenied`] when the write must not happen.
    async fn authorize(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied>;

    /// Allows `read`, or says why not. A read takes no slot of the daily write cap.
    ///
    /// # Errors
    ///
    /// Returns a [`WriteDenied`] when the read must not happen.
    async fn authorize_read(&self, read: &GuardedRead<'_>) -> Result<(), WriteDenied>;
}

/// A check point that denies every write, with [`WRITES_OFF`]: for a host that has no GitHub
/// writes, such as a local run that keeps its question in its artifacts. It has no
/// `managed_repositories` to check a read against, so it denies every read too.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoWritesYet;

impl WriteGuard for NoWritesYet {
    async fn authorize(&self, _write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        Err(WriteDenied(WRITES_OFF.into()))
    }

    async fn authorize_read(&self, _read: &GuardedRead<'_>) -> Result<(), WriteDenied> {
        Err(WriteDenied(WRITES_OFF.into()))
    }
}

/// The check point of issue #14: `managed_repositories`, the target, and the daily write cap.
///
/// - `writes` holds `managed_repositories` and the cap, from the settings of the loop.
/// - `github` names the fork of a managed repository: the guard derives it again, and never
///   trusts the route alone.
/// - `cap` keeps the ledger of each repository: a Durable Object per repository in the Worker.
#[derive(Debug)]
pub struct ManagedGuard<C> {
    writes: GitHubWriteSettings,
    github: GitHubSettings,
    cap: C,
}

impl<C: WriteCap> ManagedGuard<C> {
    /// The check point of `writes`, with the forks of `github` and the ledgers of `cap`.
    #[must_use]
    pub const fn new(writes: GitHubWriteSettings, github: GitHubSettings, cap: C) -> Self {
        Self {
            writes,
            github,
            cap,
        }
    }

    /// Whether `repository` is in `managed_repositories`, ignoring case.
    fn is_managed(&self, repository: &Repository) -> bool {
        self.writes
            .managed_repositories
            .iter()
            .any(|managed| managed.same_as(repository))
    }

    /// Checks the managed repository of the write against `managed_repositories`.
    fn check_managed(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        if self.writes.managed_repositories.is_empty() {
            return Err(WriteDenied(format!(
                "managed_repositories is empty: every GitHub write is denied, the {:?} write to \
                 {} included",
                write.kind, write.target
            )));
        }
        if !self.is_managed(write.managed) {
            return Err(WriteDenied(format!(
                "{} is not in managed_repositories: the {:?} write is denied",
                write.managed, write.kind
            )));
        }
        Ok(())
    }

    /// Checks the managed repository of a read against `managed_repositories`.
    fn check_read(&self, read: &GuardedRead<'_>) -> Result<(), WriteDenied> {
        if self.writes.managed_repositories.is_empty() {
            return Err(WriteDenied(format!(
                "managed_repositories is empty: every GitHub call is denied, the read of {} \
                 included",
                read.managed
            )));
        }
        if !self.is_managed(read.managed) {
            return Err(WriteDenied(format!(
                "{} is not in managed_repositories: the read is denied",
                read.managed
            )));
        }
        Ok(())
    }

    /// Resolves the target of the write: the repository it must reach for its kind. A target that
    /// is not that repository, or a fork that cannot be named, is refused.
    fn check_target(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        let unresolved = |reason: String| {
            WriteDenied(format!(
                "cannot resolve the target of the {:?} write to {}: {reason}",
                write.kind, write.target
            ))
        };
        let expected = match write.kind {
            WriteKind::Question | WriteKind::Notice | WriteKind::OpenPullRequest => {
                write.managed.clone()
            }
            WriteKind::PushToFork => {
                let fork = self
                    .github
                    .fork_of(write.managed)
                    .map_err(|error| unresolved(error.to_string()))?;
                if self.is_managed(&fork) {
                    return Err(WriteDenied(format!(
                        "{fork}, the fork of {}, is in managed_repositories: the factory never \
                         pushes to a managed repository",
                        write.managed
                    )));
                }
                fork
            }
        };
        if write.target.same_as(&expected) {
            Ok(())
        } else {
            Err(unresolved(format!(
                "a {:?} write of a run on {} reaches {expected} only",
                write.kind, write.managed
            )))
        }
    }

    /// Takes a slot of the daily write cap of the managed repository, and alerts when the cap is
    /// reached.
    async fn take_slot(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        let reservation = Reservation::new(
            write.managed,
            write.now,
            WriteKey::new(write.run_id, write.key),
            self.writes.daily_write_cap,
        );
        let reserved = self.cap.reserve(&reservation).await.map_err(|error| {
            WriteDenied(format!(
                "cannot reach the daily write cap of {}, so the {:?} write is denied: {error}",
                write.managed, write.kind
            ))
        })?;
        if !reservation.expects(&reserved) {
            return Err(WriteDenied(format!(
                "the daily write cap of {} answered {reserved:?} to a cap of {}, so the {:?} \
                 write is denied",
                write.managed, reservation.limit, write.kind
            )));
        }
        match reserved {
            Reserved::Counted { count, limit } => {
                if count >= limit {
                    alert(
                        write,
                        reservation.day,
                        count,
                        limit,
                        "the last slot is taken",
                    );
                } else {
                    tracing::info!(
                        repository = %write.managed,
                        count,
                        limit,
                        kind = ?write.kind,
                        "a GitHub write took a slot of the daily write cap"
                    );
                }
                Ok(())
            }
            Reserved::AlreadyCounted { .. } => Ok(()),
            Reserved::Full { count, limit } => {
                alert(write, reservation.day, count, limit, "a write is denied");
                Err(WriteDenied(format!(
                    "the daily write cap of {} is reached: {count} of {limit} writes on {} (UTC), \
                     so the {:?} write is denied until the next UTC day",
                    write.managed, reservation.day, write.kind
                )))
            }
        }
    }
}

/// The alert of a reached cap: an error log with a fixed `alert` field, for the host to route.
fn alert(write: &GuardedWrite<'_>, day: UtcDay, count: u32, limit: u32, what: &str) {
    tracing::error!(
        alert = CAP_REACHED_ALERT,
        repository = %write.managed,
        day = %day,
        count,
        limit,
        kind = ?write.kind,
        run_id = %write.run_id,
        "the daily write cap of the repository is reached: {what}"
    );
}

impl<C: WriteCap> WriteGuard for ManagedGuard<C> {
    async fn authorize(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        self.check_managed(write)?;
        self.check_target(write)?;
        self.take_slot(write).await
    }

    async fn authorize_read(&self, read: &GuardedRead<'_>) -> Result<(), WriteDenied> {
        self.check_read(read)?;
        tracing::info!(repository = %read.managed, run_id = %read.run_id, "a GitHub read passed the check point");
        Ok(())
    }
}

impl<C: WriteCap> WriteGuard for &ManagedGuard<C> {
    async fn authorize(&self, write: &GuardedWrite<'_>) -> Result<(), WriteDenied> {
        (**self).authorize(write).await
    }

    async fn authorize_read(&self, read: &GuardedRead<'_>) -> Result<(), WriteDenied> {
        (**self).authorize_read(read).await
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;
    use std::sync::Barrier;

    use krixis_core::id::{CommandId, RunId};
    use krixis_core::units::Timestamp;
    use similar_asserts::assert_eq;

    use super::{GuardedRead, GuardedWrite, ManagedGuard, WriteDenied, WriteGuard, WriteKind};
    use crate::github::{
        CapError, GitHubSettings, MemoryCap, Repository, Reservation, Reserved, UtcDay, WriteCap,
    };
    use crate::settings::GitHubWriteSettings;

    /// 2026-12-03T00:00:00Z, in milliseconds.
    const NOW: Timestamp = Timestamp(1_796_256_000_000);
    /// One day, in milliseconds.
    const DAY: u64 = 86_400_000;

    fn repository(value: &str) -> Repository {
        Repository::parse(value).expect("valid")
    }

    fn github() -> GitHubSettings {
        GitHubSettings::new("Iv23liTEST", "krixis-factory").expect("valid")
    }

    fn writes(managed: &[&str], cap: u32) -> GitHubWriteSettings {
        GitHubWriteSettings {
            managed_repositories: managed.iter().map(|value| repository(value)).collect(),
            daily_write_cap: cap,
        }
    }

    fn run_id() -> RunId {
        RunId::new("krixis-42").expect("valid")
    }

    /// Asks `guard` for the write `kind` of command `key`, from a run on `managed`, to `target`.
    fn authorize<C: WriteCap>(
        guard: &ManagedGuard<C>,
        kind: WriteKind,
        (managed, target): (&str, &str),
        key: u64,
        now: Timestamp,
    ) -> Result<(), WriteDenied> {
        let run_id = run_id();
        let managed = repository(managed);
        let target = repository(target);
        pollster::block_on(guard.authorize(&GuardedWrite {
            run_id: &run_id,
            key: CommandId(key),
            kind,
            managed: &managed,
            target: &target,
            now,
        }))
    }

    fn denial(result: Result<(), WriteDenied>) -> String {
        result.expect_err("the write should be denied").to_string()
    }

    /// A ledger that cannot be reached.
    struct Unreachable;

    impl WriteCap for Unreachable {
        async fn reserve(&self, _reservation: &Reservation) -> Result<Reserved, CapError> {
            Err(CapError("the Durable Object answered HTTP 500".into()))
        }
    }

    /// A ledger that answers `reserved` whatever it is asked.
    struct Answers(Reserved);

    impl WriteCap for Answers {
        async fn reserve(&self, _reservation: &Reservation) -> Result<Reserved, CapError> {
            Ok(self.0)
        }
    }

    const PAIR: (&str, &str) = ("mechanema/krixis", "mechanema/krixis");

    #[test]
    fn a_managed_repository_under_its_cap_passes_and_takes_a_slot() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 5), github(), &cap);

        for (key, kind, pair) in [
            (1, WriteKind::Question, PAIR),
            (2, WriteKind::Notice, PAIR),
            (3, WriteKind::OpenPullRequest, PAIR),
            (
                4,
                WriteKind::PushToFork,
                ("mechanema/krixis", "krixis-factory/krixis"),
            ),
        ] {
            assert_eq!(authorize(&guard, kind, pair, key, NOW), Ok(()), "{kind:?}");
        }
        assert_eq!(
            cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
            4,
            "the push to the fork counts on the cap of its managed repository"
        );
    }

    #[test]
    fn an_empty_list_denies_every_write() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(GitHubWriteSettings::default(), github(), &cap);

        for kind in [
            WriteKind::Question,
            WriteKind::Notice,
            WriteKind::OpenPullRequest,
        ] {
            let message = denial(authorize(&guard, kind, PAIR, 1, NOW));

            assert!(
                message.contains("managed_repositories is empty"),
                "{message}"
            );
        }
        assert_eq!(
            cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
            0
        );
    }

    #[test]
    fn a_write_to_an_unmanaged_repository_is_denied_before_the_cap() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 5), github(), &cap);

        let message = denial(authorize(
            &guard,
            WriteKind::Question,
            ("attacker/krixis", "attacker/krixis"),
            1,
            NOW,
        ));

        assert_eq!(
            message,
            "attacker/krixis is not in managed_repositories: the Question write is denied"
        );
        assert_eq!(
            cap.count(&repository("attacker/krixis"), UtcDay::of(NOW)),
            0
        );
    }

    #[test]
    fn a_repository_named_with_another_case_is_the_same_repository() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["Mechanema/Krixis"], 1), github(), &cap);

        assert_eq!(
            authorize(
                &guard,
                WriteKind::Question,
                ("mechanema/krixis", "MECHANEMA/krixis"),
                1,
                NOW
            ),
            Ok(())
        );
        let message = denial(authorize(
            &guard,
            WriteKind::Notice,
            ("MECHANEMA/KRIXIS", "mechanema/KRIXIS"),
            2,
            NOW,
        ));
        assert!(
            message.contains("cap") && message.contains("is reached"),
            "one ledger, whatever the case: {message}"
        );
    }

    #[test]
    fn a_target_that_does_not_resolve_is_refused() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(
            writes(&["mechanema/krixis", "mechanema/other"], 5),
            github(),
            &cap,
        );

        for (kind, target) in [
            (WriteKind::Question, "mechanema/other"),
            (WriteKind::Notice, "krixis-factory/krixis"),
            (WriteKind::OpenPullRequest, "attacker/krixis"),
            (WriteKind::PushToFork, "mechanema/krixis"),
            (WriteKind::PushToFork, "krixis-factory/other"),
            (WriteKind::PushToFork, "attacker/krixis"),
        ] {
            let message = denial(authorize(
                &guard,
                kind,
                ("mechanema/krixis", target),
                1,
                NOW,
            ));

            assert!(
                message.starts_with("cannot resolve the target"),
                "{kind:?} to {target}: {message}"
            );
        }
        let message = denial(authorize(
            &guard,
            WriteKind::PushToFork,
            ("krixis-factory/krixis", "krixis-factory/krixis"),
            1,
            NOW,
        ));
        assert!(message.contains("not in managed_repositories"), "{message}");
        assert_eq!(
            cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
            0
        );
    }

    #[test]
    fn a_fork_that_is_itself_managed_is_never_pushed_to() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(
            writes(&["mechanema/krixis", "Krixis-Factory/krixis"], 5),
            github(),
            &cap,
        );

        let message = denial(authorize(
            &guard,
            WriteKind::PushToFork,
            ("mechanema/krixis", "krixis-factory/krixis"),
            1,
            NOW,
        ));

        assert!(
            message.contains("never pushes to a managed repository"),
            "{message}"
        );
    }

    #[test]
    fn the_cap_stops_writes_and_the_next_utc_day_starts_again() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 2), github(), &cap);
        let last_millisecond = Timestamp(NOW.0 + DAY - 1);

        assert_eq!(authorize(&guard, WriteKind::Question, PAIR, 1, NOW), Ok(()));
        assert_eq!(authorize(&guard, WriteKind::Notice, PAIR, 2, NOW), Ok(()));
        let message = denial(authorize(
            &guard,
            WriteKind::Question,
            PAIR,
            3,
            last_millisecond,
        ));
        assert_eq!(
            message,
            "the daily write cap of mechanema/krixis is reached: 2 of 2 writes on 2026-12-03 \
             (UTC), so the Question write is denied until the next UTC day"
        );
        assert_eq!(
            authorize(&guard, WriteKind::Question, PAIR, 3, Timestamp(NOW.0 + DAY)),
            Ok(()),
            "the next UTC day has its own slots"
        );
    }

    #[test]
    fn a_cap_of_zero_denies_every_write() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 0), github(), &cap);

        let message = denial(authorize(&guard, WriteKind::Question, PAIR, 1, NOW));

        assert!(message.contains("0 of 0 writes"), "{message}");
    }

    #[test]
    fn a_retry_with_the_same_key_never_counts_twice() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 1), github(), &cap);

        assert_eq!(authorize(&guard, WriteKind::Question, PAIR, 7, NOW), Ok(()));
        for retry in [NOW, Timestamp(NOW.0 + DAY)] {
            assert_eq!(
                authorize(&guard, WriteKind::Question, PAIR, 7, retry),
                Ok(()),
                "the retry finds its slot, even after midnight"
            );
        }
        assert_eq!(
            cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
            1
        );
        assert!(authorize(&guard, WriteKind::Notice, PAIR, 8, NOW).is_err());
    }

    #[test]
    fn an_unreachable_or_unexpected_cap_denies_the_write() {
        let unreachable =
            ManagedGuard::new(writes(&["mechanema/krixis"], 5), github(), Unreachable);

        let message = denial(authorize(&unreachable, WriteKind::Question, PAIR, 1, NOW));

        assert!(
            message.starts_with("cannot reach the daily write cap of mechanema/krixis"),
            "{message}"
        );
        for answer in [
            Reserved::Counted { count: 6, limit: 5 },
            Reserved::Counted {
                count: 1,
                limit: 50,
            },
            Reserved::Full { count: 1, limit: 5 },
            Reserved::AlreadyCounted { day: UtcDay(0) },
        ] {
            let guard =
                ManagedGuard::new(writes(&["mechanema/krixis"], 5), github(), Answers(answer));

            let message = denial(authorize(&guard, WriteKind::Question, PAIR, 1, NOW));

            assert!(message.contains("answered"), "{answer:?}: {message}");
        }
    }

    #[test]
    fn a_read_is_checked_against_managed_repositories_and_takes_no_slot() {
        let cap = MemoryCap::default();
        let guard = ManagedGuard::new(writes(&["Mechanema/Krixis"], 1), github(), &cap);
        let empty = ManagedGuard::new(GitHubWriteSettings::default(), github(), &cap);
        let run_id = run_id();
        let read = |guard: &ManagedGuard<&MemoryCap>, managed: &str| {
            let managed = repository(managed);
            pollster::block_on(guard.authorize_read(&GuardedRead {
                run_id: &run_id,
                managed: &managed,
            }))
        };

        for _ in 0..3 {
            assert_eq!(read(&guard, "mechanema/krixis"), Ok(()));
        }
        let unmanaged = denial(read(&guard, "attacker/krixis"));
        let none = denial(read(&empty, "mechanema/krixis"));

        assert_eq!(
            cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
            0,
            "a read takes no slot"
        );
        assert!(
            unmanaged.contains("is not in managed_repositories"),
            "{unmanaged}"
        );
        assert!(none.contains("managed_repositories is empty"), "{none}");
        assert_eq!(
            authorize(&guard, WriteKind::Question, PAIR, 1, NOW),
            Ok(()),
            "the reads left the one slot of the day"
        );
    }

    #[test]
    fn two_runs_racing_for_the_last_slot_get_one_write() {
        const RACERS: usize = 6;
        for round in 0..50 {
            let cap = MemoryCap::default();
            let guard = ManagedGuard::new(writes(&["mechanema/krixis"], 3), github(), &cap);
            assert_eq!(authorize(&guard, WriteKind::Question, PAIR, 1, NOW), Ok(()));
            assert_eq!(authorize(&guard, WriteKind::Question, PAIR, 2, NOW), Ok(()));
            let start = Barrier::new(RACERS);

            let outcomes: Vec<Result<(), WriteDenied>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..RACERS)
                    .map(|racer| {
                        let guard = &guard;
                        let start = &start;
                        scope.spawn(move || {
                            start.wait();
                            let key = 100 + u64::try_from(racer).expect("small");
                            authorize(guard, WriteKind::Notice, PAIR, key, NOW)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("the racer should not panic"))
                    .collect()
            });

            assert_eq!(
                outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
                1,
                "round {round}: {outcomes:?}"
            );
            assert_eq!(
                cap.count(&repository("mechanema/krixis"), UtcDay::of(NOW)),
                3
            );
        }
    }
}
