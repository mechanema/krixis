// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The crate prefetch (issue #51): the sandbox has no internet access, so the control plane
//! fetches the crates that a build needs before any command runs.
//!
//! Between the seed and the baseline, the loop reads `Cargo.lock` from the root of the workspace
//! through the sandbox agent, and parses it ([`crate::lockfile`]). The reply of the agent is
//! untrusted: a forged lockfile can only fetch public crates, under the caps. Then, for each crate
//! of crates.io that the lockfile lists, those of every target included, the loop opens its
//! download from [`CRATES_IO_HOST`] through the [`CrateRegistry`] port, and streams it to the
//! sandbox, one chunk at a time. It hashes each chunk on its way: a crate whose SHA-256 differs
//! from the checksum of the lockfile fails at the end of its body, which cuts the request to the
//! sandbox instead of ending it. The agent checks the checksum again, and unpacks the crate outside
//! the workspace.
//!
//! - No lockfile: the prefetch fetches nothing. A build that needs a crate fails offline.
//! - A Git source, another registry or any other source fails the command, with the source in
//!   the reason.
//! - The caps of [`PrefetchSettings`] fail the command on overflow, as #21 rules. So does the end
//!   of the time of the wake: a retry skips the crates that the sandbox holds.
//! - Each download is recorded as a [`CrateFetch`], which the host logs: the host, the crate, the
//!   version, the outcome and the size, never a byte of the body.

use alloc::borrow::ToOwned as _;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::cell::RefCell;

use krixis_core::units::Timestamp;
use krixis_sandbox_agent::protocol::{self, Content, ErrorCode, ReadRequest};
use sha2::{Digest as _, Sha256};

use crate::lockfile::{self, LockedCrate, LockfileError};
use crate::ports::{
    ArchiveError, ArchiveStream, Clock, CrateRegistry, RegistryError, Sandbox, SandboxError,
};
use crate::settings::PrefetchSettings;

/// The lockfile, at the root of the workspace.
pub const LOCKFILE: &str = "Cargo.lock";

/// The host of the downloads of crates.io: the `dl` of its index.
pub const CRATES_IO_HOST: &str = "static.crates.io";

/// The URL of the `.crate` file of `krate` on crates.io, as Cargo downloads it.
#[must_use]
pub fn download_url(krate: &LockedCrate) -> String {
    format!(
        "https://{CRATES_IO_HOST}/crates/{}/{}/download",
        krate.name, krate.version
    )
}

/// One download of a crate by the control plane, as the host logs it: never a byte of the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateFetch {
    /// The host of the download.
    pub host: &'static str,
    /// The crate.
    pub name: String,
    /// Its version.
    pub version: String,
    /// How the download ended.
    pub outcome: FetchOutcome,
    /// The bytes of the body that went through the control plane.
    pub bytes: u64,
}

/// How a download of a crate ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    /// The crate is in the crate directory of the sandbox.
    Installed,
    /// The registry answered with another status than `200`.
    Status(u16),
    /// The registry could not be reached.
    Unreachable,
    /// The body stopped before its end.
    Cut,
    /// The body passed [`PrefetchSettings::crate_max_bytes`].
    CrateTooLarge,
    /// The body passed what is left of [`PrefetchSettings::crates_max_bytes`].
    CratesTooLarge,
    /// The body hashed to another checksum than the one of the lockfile.
    ChecksumMismatch,
    /// The sandbox refused the crate, or could not be reached.
    Refused,
}

impl FetchOutcome {
    /// The name of the outcome in a log line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Status(_) => "http_status",
            Self::Unreachable => "unreachable",
            Self::Cut => "cut",
            Self::CrateTooLarge => "crate_too_large",
            Self::CratesTooLarge => "crates_too_large",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::Refused => "refused_by_the_sandbox",
        }
    }

    /// The HTTP status of the registry, when it answered another one than `200`.
    #[must_use]
    pub const fn status(self) -> Option<u16> {
        match self {
            Self::Status(status) => Some(status),
            _ => None,
        }
    }
}

/// What a prefetch did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Prefetched {
    /// The crates of crates.io that the lockfile lists.
    pub locked: usize,
    /// Those that the sandbox held already, from an earlier attempt: skipped.
    pub held: usize,
    /// Those that this prefetch streamed to the sandbox.
    pub fetched: usize,
    /// The bytes of the crates that it streamed.
    pub bytes: u64,
}

/// Why a prefetch failed: the reason of the failed command.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrefetchError {
    /// The agent did not answer the read of the lockfile.
    #[error("cannot read the lockfile: {0}")]
    Read(String),
    /// The lockfile passes [`PrefetchSettings::lockfile_max_bytes`].
    #[error("the lockfile is larger than {0} bytes")]
    LockfileTooLarge(u64),
    /// The lockfile is not UTF-8 text.
    #[error("the lockfile is not UTF-8 text")]
    NotText,
    /// The lockfile does not parse, or lists a source that the prefetch does not fetch.
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    /// The lockfile passes [`PrefetchSettings::max_crates`].
    #[error(
        "the lockfile lists {count} crates of crates.io, above the {max} that the loop fetches"
    )]
    TooManyCrates {
        /// The crates of crates.io of the lockfile.
        count: usize,
        /// The cap.
        max: u32,
    },
    /// The agent did not list the crates that it holds.
    #[error("cannot list the crates of the sandbox: {0}")]
    List(String),
    /// Another boot of the agent answered: the container restarted.
    #[error(
        "the sandbox agent restarted during the prefetch (boot id {now}, not {seed}): the \
         workspace is gone"
    )]
    Restarted {
        /// The boot id of the seed.
        seed: String,
        /// The boot id of the answer.
        now: String,
    },
    /// The time of the wake ran out.
    #[error(
        "the prefetch ran out of time with {left} crates to fetch, after {fetched}: a retry skips \
         the crates that the sandbox holds"
    )]
    OutOfTime {
        /// The crates fetched by this attempt.
        fetched: usize,
        /// The crates left.
        left: usize,
    },
    /// One crate failed.
    #[error("cannot fetch the crate {name} {version}: {reason}")]
    Crate {
        /// The crate.
        name: String,
        /// Its version.
        version: String,
        /// Why.
        reason: String,
    },
}

/// The crate prefetch of one sandbox, over its ports.
#[derive(Debug)]
pub struct Prefetch<'a, R, X, C> {
    /// The registry of the crates.
    pub registry: &'a R,
    /// The sandbox, which the loop seeded.
    pub sandbox: &'a X,
    /// The clock, for the time of the wake.
    pub clock: &'a C,
    /// The caps.
    pub settings: &'a PrefetchSettings,
}

impl<R: CrateRegistry, X: Sandbox, C: Clock> Prefetch<'_, R, X, C> {
    /// Reads the lockfile of the workspace, then streams each crate of crates.io that it lists,
    /// and that the sandbox does not hold yet, to the sandbox. `boot_id` is the boot of the seed:
    /// an answer of another boot fails the prefetch. No crate starts at or after `deadline`.
    ///
    /// Each download is pushed to `fetches`, whatever its outcome.
    ///
    /// # Errors
    ///
    /// Returns a [`PrefetchError`]: the reason of the failed command.
    pub async fn run(
        &self,
        boot_id: &str,
        deadline: Timestamp,
        fetches: &mut Vec<CrateFetch>,
    ) -> Result<Prefetched, PrefetchError> {
        let Some(text) = self.lockfile().await? else {
            tracing::info!("the workspace has no lockfile: the prefetch fetches nothing");
            return Ok(Prefetched::default());
        };
        let crates = lockfile::parse(&text)?.crates()?;
        let max = usize::try_from(self.settings.max_crates).unwrap_or(usize::MAX);
        if crates.len() > max {
            return Err(PrefetchError::TooManyCrates {
                count: crates.len(),
                max: self.settings.max_crates,
            });
        }
        let mut done = Prefetched {
            locked: crates.len(),
            ..Prefetched::default()
        };
        if crates.is_empty() {
            return Ok(done);
        }
        let listing = self
            .sandbox
            .crates()
            .await
            .map_err(|error| PrefetchError::List(error.to_string()))?;
        if listing.boot_id != boot_id {
            return Err(PrefetchError::Restarted {
                seed: boot_id.to_owned(),
                now: listing.boot_id,
            });
        }
        let held: BTreeSet<(String, String)> = listing
            .crates
            .into_iter()
            .map(|held| (held.directory, held.checksum))
            .collect();
        let pending: Vec<&LockedCrate> = crates
            .iter()
            .filter(|krate| !held.contains(&(krate.directory(), krate.checksum.clone())))
            .collect();
        done.held = crates.len() - pending.len();
        for (index, krate) in pending.iter().enumerate() {
            if self.clock.now() >= deadline {
                return Err(PrefetchError::OutOfTime {
                    fetched: index,
                    left: pending.len() - index,
                });
            }
            let left = self.settings.crates_max_bytes.saturating_sub(done.bytes);
            let (fetch, result) = self.fetch(boot_id, krate, left).await;
            tracing::info!(
                host = fetch.host,
                crate_name = %fetch.name,
                version = %fetch.version,
                outcome = fetch.outcome.name(),
                bytes = fetch.bytes,
                "crate fetch"
            );
            done.bytes = done.bytes.saturating_add(fetch.bytes);
            fetches.push(fetch);
            result.map_err(|reason| PrefetchError::Crate {
                name: krate.name.clone(),
                version: krate.version.clone(),
                reason,
            })?;
            done.fetched += 1;
        }
        Ok(done)
    }

    /// The text of the lockfile, or `None` when the workspace has none.
    async fn lockfile(&self) -> Result<Option<String>, PrefetchError> {
        let max = self.settings.lockfile_max_bytes;
        let request = ReadRequest {
            path: LOCKFILE.to_owned(),
            max_bytes: Some(max),
        };
        let response = match self.sandbox.read(&request).await {
            Ok(response) => response,
            Err(SandboxError::Agent {
                code: ErrorCode::NotFound,
                ..
            }) => return Ok(None),
            Err(error) => return Err(PrefetchError::Read(error.to_string())),
        };
        let Content::Utf8(text) = response.content else {
            return Err(PrefetchError::NotText);
        };
        let size = u64::try_from(text.len()).unwrap_or(u64::MAX);
        if response.truncated || size > max {
            return Err(PrefetchError::LockfileTooLarge(max));
        }
        Ok(Some(text))
    }

    /// Streams one crate from the registry to the sandbox, under `left` bytes of the cap of the
    /// attempt. Returns the record of the download, and the reason of its failure.
    async fn fetch(
        &self,
        boot_id: &str,
        krate: &LockedCrate,
        left: u64,
    ) -> (CrateFetch, Result<(), String>) {
        let record = |outcome, bytes| CrateFetch {
            host: CRATES_IO_HOST,
            name: krate.name.clone(),
            version: krate.version.clone(),
            outcome,
            bytes,
        };
        let download = match self.registry.download(krate).await {
            Ok(download) => download,
            Err(error) => {
                let outcome = match error {
                    RegistryError::Status(status) => FetchOutcome::Status(status),
                    RegistryError::Unreachable(_) => FetchOutcome::Unreachable,
                };
                return (record(outcome, 0), Err(error.to_string()));
            }
        };
        let tally = Rc::new(RefCell::new(Tally::default()));
        let body = VerifiedCrate {
            inner: download,
            hasher: Sha256::new(),
            checksum: krate.checksum.clone(),
            crate_max: self.settings.crate_max_bytes,
            left,
            tally: Rc::clone(&tally),
            ended: false,
        };
        let installed = self.sandbox.install_crate(krate, body).await;
        let Tally { bytes, failure } = tally.take();
        // The failure of the body comes first: the sandbox only saw it as a cut request.
        let (outcome, result) = match (failure, installed) {
            (Some(Failure::Mismatch(actual)), _) => (
                FetchOutcome::ChecksumMismatch,
                Err(format!(
                    "it hashes to {actual}, not to the checksum {} of the lockfile",
                    krate.checksum
                )),
            ),
            (Some(Failure::CrateTooLarge), _) => (
                FetchOutcome::CrateTooLarge,
                Err(format!(
                    "it is larger than {} bytes",
                    self.settings.crate_max_bytes
                )),
            ),
            (Some(Failure::CratesTooLarge), _) => (
                FetchOutcome::CratesTooLarge,
                Err(format!(
                    "the crates of this attempt are larger than {} bytes",
                    self.settings.crates_max_bytes
                )),
            ),
            (Some(Failure::Cut(reason)), _) => (FetchOutcome::Cut, Err(reason)),
            (None, Err(error)) => (
                FetchOutcome::Refused,
                Err(format!("the sandbox did not take it: {error}")),
            ),
            (None, Ok(response)) if response.boot_id != boot_id => (
                FetchOutcome::Refused,
                Err(format!(
                    "the sandbox agent restarted (boot id {}, not {boot_id}): the workspace is \
                     gone",
                    response.boot_id
                )),
            ),
            (None, Ok(_)) => (FetchOutcome::Installed, Ok(())),
        };
        (record(outcome, bytes), result)
    }
}

/// The registry of a host that fetches no crate: the local runner, whose workspace the host
/// seeds, so that the loop never runs the prefetch. Every download fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRegistry;

/// The download of [`NoRegistry`], which never exists.
#[derive(Debug, Clone, Copy)]
pub enum NoDownload {}

impl ArchiveStream for NoDownload {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        match *self {}
    }
}

impl CrateRegistry for NoRegistry {
    type Download = NoDownload;

    async fn download(&self, _krate: &LockedCrate) -> Result<NoDownload, RegistryError> {
        Err(RegistryError::Unreachable(
            "this host has no registry of crates".to_owned(),
        ))
    }
}

/// What the body of one crate saw, shared with the loop while the sandbox port consumes it.
#[derive(Debug, Default)]
struct Tally {
    bytes: u64,
    failure: Option<Failure>,
}

/// Why the body of a crate stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    Cut(String),
    CrateTooLarge,
    CratesTooLarge,
    Mismatch(String),
}

/// The body of one crate on its way to the sandbox: it counts and hashes each chunk, and fails
/// on the chunk that passes a cap, or on its end when the SHA-256 differs from the checksum of the
/// lockfile. One chunk is in memory at a time.
struct VerifiedCrate<A> {
    inner: A,
    hasher: Sha256,
    checksum: String,
    crate_max: u64,
    left: u64,
    tally: Rc<RefCell<Tally>>,
    ended: bool,
}

impl<A> VerifiedCrate<A> {
    fn fail(&mut self, failure: Failure, message: String) -> ArchiveError {
        self.ended = true;
        self.tally.borrow_mut().failure = Some(failure);
        ArchiveError(message)
    }
}

impl<A: ArchiveStream> ArchiveStream for VerifiedCrate<A> {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        if self.ended {
            return Ok(None);
        }
        match self.inner.next_chunk().await {
            Err(error) => Err(self.fail(Failure::Cut(error.to_string()), error.0)),
            Ok(Some(chunk)) => {
                let bytes = {
                    let mut tally = self.tally.borrow_mut();
                    let size = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                    tally.bytes = tally.bytes.saturating_add(size);
                    tally.bytes
                };
                if bytes > self.crate_max {
                    let message = format!("the crate is larger than {} bytes", self.crate_max);
                    return Err(self.fail(Failure::CrateTooLarge, message));
                }
                if bytes > self.left {
                    let message = "the crates of this attempt pass their cap".to_owned();
                    return Err(self.fail(Failure::CratesTooLarge, message));
                }
                self.hasher.update(&chunk);
                Ok(Some(chunk))
            }
            Ok(None) => {
                let digest = core::mem::take(&mut self.hasher).finalize();
                let actual = protocol::lower_hex(digest.as_slice());
                if actual != self.checksum {
                    let message =
                        "the crate does not hash to the checksum of the lockfile".to_owned();
                    return Err(self.fail(Failure::Mismatch(actual), message));
                }
                self.ended = true;
                Ok(None)
            }
        }
    }
}
