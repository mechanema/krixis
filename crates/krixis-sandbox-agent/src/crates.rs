// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The crate directory: the crates of crates.io that the lockfile of the workspace lists, which
//! the control plane downloads and streams to the agent before any command runs (issue #51).
//!
//! The container has no internet access, so Cargo reads the crates from a directory source, the
//! layout that `cargo vendor` writes. The `.crate` file is untrusted input, as the tarball of the
//! seed is:
//!
//! - **Checksum.** The body is spooled to the staging directory while it is hashed, up to
//!   [`CrateLimits::max_archive_bytes`]. A body whose SHA-256 differs from the checksum of the
//!   request is refused, and nothing is unpacked.
//! - **Entries.** The crate is extracted with the checks of the seed ([`crate::seed`]), with one
//!   top-level directory, `<name>-<version>`, which is stripped, and with regular files and
//!   directories only: no symbolic link. A crate that holds a `.cargo-checksum.json` is refused.
//! - **Caps.** The bytes of the body, the bytes of the decompressed tar stream and the number of
//!   entries of each crate, and the bytes of the files of every crate of the boot.
//! - **Publication.** Only a crate extracted whole reaches the crate directory: its tree, with its
//!   `.cargo-checksum.json` of `{"files":{},"package":"<checksum>"}`, is renamed into it. Cargo
//!   checks `package` against the lockfile again; the empty `files` asks for no check of each
//!   file, as the Cargo book says the file "is not a security mechanism" anyway.
//! - **Cargo home.** Before the first crate, the agent writes `config.toml` in the Cargo home:
//!   the source replacement of crates.io by the crate directory, and `net.offline`. It never
//!   overwrites a `config.toml` with other content.
//! - **Retries.** A crate that the directory holds with the same checksum is the same crate: the
//!   body is checked, then dropped, and the answer says `held`. A `GET` lists the crates held, so
//!   that a retry of the control plane skips them.
//! - **One at a time.** A lock covers each request.

use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Mutex;

use crate::protocol::{self, CrateResponse, CratesResponse, HeldCrate};
use crate::seed::{self, BodyChunks, Layout, SeedError, SeedLimits};

/// The staging directory of the crates, in the state directory.
const STAGING: &str = "crates-staging";
/// The spooled `.crate` file, in the staging directory.
const ARCHIVE_FILE: &str = "crate.tar.gz";
/// The extracted tree, in the staging directory.
const TREE_DIR: &str = "tree";
/// The file of a directory source that holds the checksum of a crate.
const CHECKSUM_FILE: &str = ".cargo-checksum.json";
/// The file of the Cargo home that the agent writes.
const CONFIG_FILE: &str = "config.toml";
/// The name of the directory source in `config.toml`.
const SOURCE_NAME: &str = "krixis-crates";
/// The largest `.cargo-checksum.json` that the listing reads, in bytes.
const MAX_CHECKSUM_FILE_BYTES: u64 = 4096;

/// Where the crates go, and their caps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateConfig {
    /// The crate directory: one directory per crate, outside the workspace.
    pub directory: PathBuf,
    /// The Cargo home of the commands: the agent writes its `config.toml`. It is the Cargo home
    /// that the jobs inherit, `CARGO_HOME` or `$HOME/.cargo`.
    pub cargo_home: PathBuf,
    /// The caps.
    pub limits: CrateLimits,
}

/// The caps of the crates. Each one refuses the crate that passes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrateLimits {
    /// The largest body of one crate, the `.crate` file as sent, in bytes.
    pub max_archive_bytes: u64,
    /// The largest decompressed tar stream of one crate, headers included, in bytes.
    pub max_unpacked_bytes: u64,
    /// The most entries of one crate.
    pub max_entries: u64,
    /// The most bytes of the files of every crate of the boot.
    pub max_total_unpacked_bytes: u64,
}

impl Default for CrateLimits {
    /// 64 MiB of `.crate` file, 256 MiB once decompressed and 50,000 entries for one crate, and
    /// 2 GiB for every crate. The largest crates of the Cargo cache of the maintainer, on
    /// 2026-12-09: 3 MB of `.crate` file, 18 MB unpacked, 1,734 entries. The 210 crates of the
    /// lockfile of Krixis unpack to 180 MB.
    fn default() -> Self {
        Self {
            max_archive_bytes: 64 * 1024 * 1024,
            max_unpacked_bytes: 256 * 1024 * 1024,
            max_entries: 50_000,
            max_total_unpacked_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

/// Why a crate was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum CrateError {
    /// The agent has no crate directory: the local runner sets none.
    #[error("this agent has no crate directory")]
    Disabled,
    /// The name, the version or the checksum is not valid.
    #[error("{0}")]
    InvalidRequest(String),
    /// The body does not hash to the checksum of the request.
    #[error("the crate hashes to {actual}, not to the checksum {expected} of the lockfile")]
    ChecksumMismatch {
        /// The checksum of the request.
        expected: String,
        /// The SHA-256 of the body.
        actual: String,
    },
    /// The crate directory holds this crate with another checksum.
    #[error("the crate directory holds {directory} with the checksum {held}, not {expected}")]
    Conflict {
        /// The directory of the crate.
        directory: String,
        /// The checksum that it holds.
        held: String,
        /// The checksum of the request.
        expected: String,
    },
    /// The Cargo home holds a `config.toml` that the agent did not write.
    #[error(
        "{0} exists with other content: the agent does not overwrite it, so Cargo would not read \
         the crate directory"
    )]
    ForeignConfig(String),
    /// The archive is refused, passes a cap, or its body was cut, as for the seed.
    #[error(transparent)]
    Archive(#[from] SeedError),
}

impl CrateError {
    fn io(what: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let what = what.into();
        move |source| Self::Archive(SeedError::Io { what, source })
    }
}

/// The crate directory of one boot.
#[derive(Debug)]
pub struct Crates {
    config: Option<CrateConfig>,
    staging: PathBuf,
    boot_id: Arc<str>,
    /// The bytes of the files of the crates that this boot unpacked. The lock also serializes
    /// the requests.
    unpacked: Mutex<u64>,
}

/// The `.cargo-checksum.json` of a crate, as the listing reads it.
#[derive(Debug, Deserialize)]
struct ChecksumFile {
    package: String,
}

impl Crates {
    /// The crate directory of `config`, which stages in `state_dir`, or none. Removes any staging
    /// left by an earlier boot.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] when the staging left behind cannot be removed.
    pub fn new(
        state_dir: &Path,
        config: Option<CrateConfig>,
        boot_id: Arc<str>,
    ) -> io::Result<Self> {
        let staging = state_dir.join(STAGING);
        seed::remove_all(&staging)?;
        Ok(Self {
            config,
            staging,
            boot_id,
            unpacked: Mutex::new(0),
        })
    }

    /// The crates of the crate directory, with the checksum of each one.
    ///
    /// # Errors
    ///
    /// Returns [`CrateError::Disabled`] without a crate directory, and an error when it cannot be
    /// listed.
    pub async fn list(&self) -> Result<CratesResponse, CrateError> {
        let config = self.config.as_ref().ok_or(CrateError::Disabled)?;
        let _lock = self.unpacked.lock().await;
        let directory = config.directory.clone();
        let crates = tokio::task::spawn_blocking(move || held_crates(&directory))
            .await
            .map_err(|error| {
                CrateError::Archive(SeedError::Io {
                    what: "the listing did not complete".to_owned(),
                    source: io::Error::other(error.to_string()),
                })
            })??;
        Ok(CratesResponse {
            boot_id: self.boot_id.to_string(),
            crates,
        })
    }

    /// Checks the `.crate` file of `name` at `version`, which `body` streams, against
    /// `checksum`, then unpacks it into the crate directory.
    ///
    /// # Errors
    ///
    /// Returns a [`CrateError`]: [`CrateError::ChecksumMismatch`] for a body that hashes to
    /// another checksum, [`CrateError::Archive`] for a crate that the agent refuses or that
    /// passes a cap. The crate directory is left as it was.
    pub async fn install<B: BodyChunks>(
        &self,
        name: &str,
        version: &str,
        checksum: &str,
        body: &mut B,
    ) -> Result<CrateResponse, CrateError> {
        let config = self.config.as_ref().ok_or(CrateError::Disabled)?;
        if !protocol::is_crate_name(name)
            || !protocol::is_crate_version(version)
            || !protocol::is_checksum(checksum)
        {
            return Err(CrateError::InvalidRequest(
                "the crate needs a name, a version and a checksum that Krixis takes".to_owned(),
            ));
        }
        let mut unpacked = self.unpacked.lock().await;
        write_config(config)?;
        seed::remove_all(&self.staging).map_err(CrateError::io("cannot reset the staging"))?;
        std::fs::create_dir_all(&self.staging)
            .map_err(CrateError::io("cannot create the staging"))?;
        let result = self
            .stage(config, name, version, checksum, body, *unpacked)
            .await;
        if let Err(error) = seed::remove_all(&self.staging) {
            tracing::warn!(%error, "cannot remove the staging of the crate");
        }
        let (response, files_bytes) = result?;
        *unpacked = unpacked.saturating_add(files_bytes);
        tracing::info!(
            crate_name = name,
            version,
            bytes = response.bytes,
            held = response.held,
            "the crate is in the crate directory"
        );
        Ok(response)
    }

    /// Spools and checks the body, then extracts and publishes the crate. Returns the answer and
    /// the bytes of the files that it added to the crate directory.
    async fn stage<B: BodyChunks>(
        &self,
        config: &CrateConfig,
        name: &str,
        version: &str,
        checksum: &str,
        body: &mut B,
        unpacked: u64,
    ) -> Result<(CrateResponse, u64), CrateError> {
        let archive = self.staging.join(ARCHIVE_FILE);
        let (actual, bytes) = spool(&archive, body, config.limits.max_archive_bytes).await?;
        if actual != checksum {
            return Err(CrateError::ChecksumMismatch {
                expected: checksum.to_owned(),
                actual,
            });
        }
        let directory = protocol::crate_directory(name, version);
        let target = config.directory.join(&directory);
        let response = |held| CrateResponse {
            boot_id: self.boot_id.to_string(),
            directory: directory.clone(),
            checksum: checksum.to_owned(),
            bytes,
            held,
        };
        if let Some(held) = read_checksum(&target)? {
            if held == checksum {
                return Ok((response(true), 0));
            }
            return Err(CrateError::Conflict {
                directory,
                held,
                expected: checksum.to_owned(),
            });
        }
        let left = config
            .limits
            .max_total_unpacked_bytes
            .saturating_sub(unpacked);
        let limits = SeedLimits {
            max_archive_bytes: config.limits.max_archive_bytes,
            max_unpacked_bytes: config.limits.max_unpacked_bytes.min(left),
            max_entries: config.limits.max_entries,
        };
        let tree = self.staging.join(TREE_DIR);
        std::fs::create_dir_all(&tree).map_err(CrateError::io("cannot create the staging tree"))?;
        let top = directory.clone();
        let extracted_tree = tree.clone();
        let counts = tokio::task::spawn_blocking(move || {
            seed::extract(
                &archive,
                &extracted_tree,
                &limits,
                Layout::Crate { top: &top },
            )
        })
        .await
        .map_err(|error| {
            CrateError::Archive(SeedError::Io {
                what: "the extraction did not complete".to_owned(),
                source: io::Error::other(error.to_string()),
            })
        })?
        .map_err(|error| match error {
            SeedError::TooLarge(_) if left < config.limits.max_unpacked_bytes => {
                CrateError::Archive(SeedError::TooLarge(format!(
                    "the crates of this boot unpack to more than {} bytes",
                    config.limits.max_total_unpacked_bytes
                )))
            }
            other => CrateError::Archive(other),
        })?;
        write_checksum(&tree, checksum)?;
        std::fs::create_dir_all(&config.directory)
            .map_err(CrateError::io("cannot create the crate directory"))?;
        std::fs::rename(&tree, &target).map_err(CrateError::io(
            "cannot move the crate into the crate directory",
        ))?;
        Ok((response(false), counts.bytes))
    }
}

/// Spools `body` to `archive`, up to `max` bytes, and returns its SHA-256 in lowercase
/// hexadecimal and its size. One chunk at a time is in memory.
async fn spool<B: BodyChunks>(
    archive: &Path,
    body: &mut B,
    max: u64,
) -> Result<(String, u64), CrateError> {
    let mut file = tokio::fs::File::create(archive)
        .await
        .map_err(CrateError::io("cannot create the spooled crate"))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    while let Some(chunk) = body.next_chunk().await {
        let chunk = chunk.map_err(|reason| CrateError::Archive(SeedError::Body(reason)))?;
        total = total.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if total > max {
            return Err(CrateError::Archive(SeedError::TooLarge(format!(
                "the crate is larger than {max} bytes"
            ))));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(CrateError::io("cannot spool the crate"))?;
    }
    file.flush()
        .await
        .map_err(CrateError::io("cannot spool the crate"))?;
    Ok((protocol::lower_hex(hasher.finalize().as_slice()), total))
}

/// Writes the `.cargo-checksum.json` of the crate extracted in `tree`. A crate that holds one
/// already is refused: the agent never trusts the one that the archive brings.
fn write_checksum(tree: &Path, checksum: &str) -> Result<(), CrateError> {
    let path = tree.join(CHECKSUM_FILE);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                CrateError::Archive(SeedError::InvalidArchive(format!(
                    "the crate holds a {CHECKSUM_FILE} of its own"
                )))
            } else {
                CrateError::Archive(SeedError::Io {
                    what: format!("cannot create the {CHECKSUM_FILE} of the crate"),
                    source: error,
                })
            }
        })?;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))
        .map_err(CrateError::io(format!(
            "cannot set the mode of {CHECKSUM_FILE}"
        )))?;
    file.write_all(checksum_json(checksum).as_bytes())
        .map_err(CrateError::io(format!("cannot write {CHECKSUM_FILE}")))
}

/// The `.cargo-checksum.json` of a crate of `checksum`: no file listed, and the checksum of the
/// package, which Cargo checks against the lockfile.
fn checksum_json(checksum: &str) -> String {
    format!(r#"{{"files":{{}},"package":"{checksum}"}}"#)
}

/// The checksum of the crate in `directory`, from its `.cargo-checksum.json`, or `None` when the
/// directory does not exist.
fn read_checksum(directory: &Path) -> Result<Option<String>, CrateError> {
    let path = directory.join(CHECKSUM_FILE);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if directory.exists() {
                return Err(CrateError::Archive(SeedError::Io {
                    what: format!("{} has no {CHECKSUM_FILE}", directory.display()),
                    source: error,
                }));
            }
            return Ok(None);
        }
        Err(error) => {
            return Err(CrateError::Archive(SeedError::Io {
                what: format!("cannot open {}", path.display()),
                source: error,
            }));
        }
    };
    let mut text = String::new();
    io::Read::read_to_string(
        &mut io::Read::take(file, MAX_CHECKSUM_FILE_BYTES),
        &mut text,
    )
    .map_err(CrateError::io(format!("cannot read {}", path.display())))?;
    let parsed: ChecksumFile = serde_json::from_str(&text).map_err(|error| {
        CrateError::Archive(SeedError::Io {
            what: format!("{} does not parse", path.display()),
            source: io::Error::other(format!(
                "{:?} at line {} column {}",
                error.classify(),
                error.line(),
                error.column()
            )),
        })
    })?;
    Ok(Some(parsed.package))
}

/// The crates of `directory`, sorted by directory name. An entry that is not a directory with a
/// checksum file is skipped.
fn held_crates(directory: &Path) -> Result<Vec<HeldCrate>, CrateError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(CrateError::Archive(SeedError::Io {
                what: "cannot list the crate directory".to_owned(),
                source: error,
            }));
        }
    };
    let mut crates = Vec::new();
    for entry in entries {
        let entry = entry.map_err(CrateError::io("cannot list the crate directory"))?;
        let is_directory = entry
            .file_type()
            .map_err(CrateError::io("cannot list the crate directory"))?
            .is_dir();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_directory {
            continue;
        }
        match read_checksum(&entry.path()) {
            Ok(Some(checksum)) => crates.push(HeldCrate {
                directory: name,
                checksum,
            }),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "a directory of the crate directory is skipped"),
        }
    }
    crates.sort_by(|left, right| left.directory.cmp(&right.directory));
    Ok(crates)
}

/// The `config.toml` of the Cargo home: the crate directory replaces crates.io, and Cargo never
/// reaches the network.
fn config_toml(directory: &Path) -> Result<String, CrateError> {
    let text = directory.to_str().ok_or_else(|| {
        CrateError::InvalidRequest("the crate directory is not a UTF-8 path".to_owned())
    })?;
    if text
        .chars()
        .any(|character| character.is_control() || character == '"' || character == '\\')
    {
        return Err(CrateError::InvalidRequest(
            "the crate directory has a quote, a backslash or a control character".to_owned(),
        ));
    }
    let lines = [
        "# Written by the Krixis sandbox agent (issue #51): Cargo reads the crates of the lockfile"
            .to_owned(),
        "# from the crate directory, and never the network.".to_owned(),
        String::new(),
        "[source.crates-io]".to_owned(),
        format!("replace-with = \"{SOURCE_NAME}\""),
        String::new(),
        format!("[source.{SOURCE_NAME}]"),
        format!("directory = \"{text}\""),
        String::new(),
        "[net]".to_owned(),
        "offline = true".to_owned(),
    ];
    Ok(lines.join("\n") + "\n")
}

/// Writes the `config.toml` of the Cargo home, and creates the crate directory, unless they are
/// there. A `config.toml` with other content is never overwritten.
fn write_config(config: &CrateConfig) -> Result<(), CrateError> {
    let content = config_toml(&config.directory)?;
    let path = config.cargo_home.join(CONFIG_FILE);
    std::fs::create_dir_all(&config.directory)
        .map_err(CrateError::io("cannot create the crate directory"))?;
    match std::fs::read(&path) {
        Ok(existing) if existing == content.as_bytes() => return Ok(()),
        Ok(_) => return Err(CrateError::ForeignConfig(path.display().to_string())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CrateError::Archive(SeedError::Io {
                what: format!("cannot read {}", path.display()),
                source: error,
            }));
        }
    }
    std::fs::create_dir_all(&config.cargo_home)
        .map_err(CrateError::io("cannot create the Cargo home"))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)
        .map_err(CrateError::io(format!("cannot create {}", path.display())))?;
    file.write_all(content.as_bytes())
        .map_err(CrateError::io(format!("cannot write {}", path.display())))
}

#[cfg(test)]
mod tests;
