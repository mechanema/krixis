// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The seed of the workspace: the gzip tarball of the repository at the target commit, which the
//! control plane downloads from GitHub and streams to the agent (issue #7).
//!
//! The sandbox reaches no host and holds no credential, so it never downloads anything itself. The
//! tarball is untrusted input all the same: the agent extracts only what `git archive` writes, and
//! refuses the rest, failing closed.
//!
//! - **Staging.** The body is spooled to a file of the state directory, up to
//!   [`SeedLimits::max_archive_bytes`], then extracted into a staging directory of the state
//!   directory. Only an archive extracted whole reaches the workspace: its entries are then
//!   renamed into it. A refused or cut archive leaves the workspace empty.
//! - **Entries.** GitHub wraps the repository in one top-level directory: every entry must be in
//!   it, and it is stripped. The agent refuses an absolute path, a `.` or `..` segment, a `.git`
//!   segment in any case, a hard link, a device file, a FIFO, any other entry type, a mode with the
//!   setuid, setgid or sticky bit, a symbolic link whose target is absolute or leaves the workspace,
//!   an entry under a symbolic link, and a path that two entries name. Once the whole tree is
//!   extracted, each link is resolved again through the links on its way, so that a chain of links
//!   cannot leave the workspace either. A regular file keeps only
//!   its executable bit: `0755` or `0644`.
//! - **Caps.** The bytes of the body, the bytes of the decompressed tar stream, and the number of
//!   entries. The decompressed cap counts the tar headers too, so a decompression bomb stops at
//!   the cap, whatever its headers claim.
//! - **Retries.** The agent records the commit it seeded, in memory, for the life of its boot. The
//!   same commit again answers the first result and reads nothing, so a retry after a cut
//!   connection is safe; another commit, or a non-empty workspace that this boot did not seed, is
//!   refused. A new boot keeps no record and removes any staging left behind: after a restart, a
//!   workspace that is not empty is never taken for a seeded one.
//! - **One at a time.** A lock covers the whole seed: a retry that arrives while the first attempt
//!   still extracts waits for it, then answers its result.

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use flate2::read::GzDecoder;
use tar::EntryType;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Mutex;

use crate::protocol::SeedResponse;

/// The mode bits that the agent refuses on any entry: setuid, setgid and sticky.
const SPECIAL_MODE_BITS: u32 = 0o7000;
/// The mode bits that make a file executable, for its owner, its group or others.
const EXECUTABLE_BITS: u32 = 0o111;
/// The longest path of an entry, in bytes.
const MAX_PATH_BYTES: usize = 4096;
/// The most links that the resolution of one link goes through, as Linux allows (`MAXSYMLINKS`).
const MAX_LINK_HOPS: usize = 40;
/// The most components that the resolution of one link walks, every link on its way included.
const MAX_LINK_STEPS: usize = 4_096;
/// The most components that the resolution of every link of one archive walks, together.
const MAX_ARCHIVE_LINK_STEPS: u64 = 1_000_000;
/// The name of the staging directory, in the state directory of the agent.
const STAGING: &str = "seed";
/// The name of the spooled body, in the staging directory.
const ARCHIVE_FILE: &str = "archive.tar.gz";
/// The name of the extracted tree, in the staging directory.
const TREE_DIR: &str = "tree";

/// The body of a seed request, read one chunk at a time.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the server awaits the body on the task of its request"
)]
pub trait BodyChunks {
    /// The next chunk of the body, `None` at its end, or why the body was cut.
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>>;
}

/// The caps of one seed. Each one refuses the archive when it is passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedLimits {
    /// The largest body, the gzip tarball as sent, in bytes.
    pub max_archive_bytes: u64,
    /// The largest decompressed tar stream, headers included, in bytes.
    pub max_unpacked_bytes: u64,
    /// The most entries of the archive: files, directories and symbolic links.
    pub max_entries: u64,
}

impl Default for SeedLimits {
    /// 256 MiB of tarball, 2 GiB once decompressed, 200,000 entries: a large repository, well
    /// below the disk of a container.
    fn default() -> Self {
        Self {
            max_archive_bytes: 256 * 1024 * 1024,
            max_unpacked_bytes: 2 * 1024 * 1024 * 1024,
            max_entries: 200_000,
        }
    }
}

/// Why a seed was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    /// The workspace is not empty, or this boot seeded it from another commit.
    #[error("{0}")]
    NotEmpty(String),
    /// The body is not a gzip tarball, or holds an entry that the agent does not extract.
    #[error("{0}")]
    InvalidArchive(String),
    /// The archive passes a cap.
    #[error("{0}")]
    TooLarge(String),
    /// The body could not be read: the connection was cut.
    #[error("cannot read the tarball: {0}")]
    Body(String),
    /// A file system error.
    #[error("{what}: {source}")]
    Io {
        /// What the agent was doing.
        what: String,
        /// The error.
        #[source]
        source: io::Error,
    },
}

impl SeedError {
    fn io(what: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let what = what.into();
        move |source| Self::Io { what, source }
    }
}

/// What one extraction wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) files: u64,
    pub(crate) directories: u64,
    pub(crate) symlinks: u64,
    pub(crate) bytes: u64,
}

/// What an archive must hold, beyond the rules of [the module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout<'a> {
    /// The tarball of a repository, as GitHub writes it: any one top-level directory, and
    /// symbolic links that stay inside the tree.
    Repository,
    /// A `.crate` file of crates.io (issue #51): the top-level directory `top`, regular files and
    /// directories only, and one file at least.
    Crate {
        /// The top-level directory: `<name>-<version>`.
        top: &'a str,
    },
}

/// The seed of one workspace, for the life of one boot.
#[derive(Debug)]
pub struct Seeder {
    workspace: PathBuf,
    staging: PathBuf,
    limits: SeedLimits,
    boot_id: Arc<str>,
    /// The seed of this boot, once it succeeded. The lock also serializes the seeds.
    seeded: Mutex<Option<SeedResponse>>,
}

impl Seeder {
    /// The seeder of `workspace`, that stages in `state_dir`. Removes any staging left by an earlier
    /// boot.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] when the staging left behind cannot be removed.
    pub fn new(
        state_dir: &Path,
        workspace: &Path,
        limits: SeedLimits,
        boot_id: Arc<str>,
    ) -> io::Result<Self> {
        let staging = state_dir.join(STAGING);
        remove_all(&staging)?;
        Ok(Self {
            workspace: workspace.to_path_buf(),
            staging,
            limits,
            boot_id,
            seeded: Mutex::new(None),
        })
    }

    /// Seeds the workspace from the gzip tarball of `commit`, which `body` streams.
    ///
    /// # Errors
    ///
    /// Returns a [`SeedError`]: [`SeedError::NotEmpty`] for a workspace that this seed must not
    /// touch, [`SeedError::InvalidArchive`] and [`SeedError::TooLarge`] for an archive that the
    /// agent refuses. The workspace is left as it was.
    pub async fn seed<B: BodyChunks>(
        &self,
        commit: &str,
        body: &mut B,
    ) -> Result<SeedResponse, SeedError> {
        let mut seeded = self.seeded.lock().await;
        if let Some(done) = seeded.as_ref() {
            if done.commit == commit {
                tracing::info!(%commit, "the workspace is seeded already: a retry");
                return Ok(done.clone());
            }
            return Err(SeedError::NotEmpty(format!(
                "the workspace holds commit {}, not {commit}",
                done.commit
            )));
        }
        if !is_empty(&self.workspace)? {
            return Err(SeedError::NotEmpty(
                "the workspace is not empty, and this boot did not seed it: it is never seeded \
                 again"
                    .to_owned(),
            ));
        }
        remove_all(&self.staging).map_err(SeedError::io("cannot reset the staging directory"))?;
        std::fs::create_dir_all(self.staging.join(TREE_DIR))
            .map_err(SeedError::io("cannot create the staging directory"))?;
        let result = self.stage(body).await;
        let result = match result {
            Ok(counts) => self.publish().map(|()| counts),
            Err(error) => Err(error),
        };
        if let Err(error) = remove_all(&self.staging) {
            tracing::warn!(%error, "cannot remove the staging of the seed");
        }
        let counts = result?;
        let response = SeedResponse {
            boot_id: self.boot_id.to_string(),
            commit: commit.to_owned(),
            files: counts.files,
            directories: counts.directories,
            symlinks: counts.symlinks,
            bytes: counts.bytes,
        };
        tracing::info!(
            %commit,
            files = counts.files,
            bytes = counts.bytes,
            "the workspace is seeded"
        );
        *seeded = Some(response.clone());
        Ok(response)
    }

    /// Spools the body, then extracts it into the staging tree.
    async fn stage<B: BodyChunks>(&self, body: &mut B) -> Result<Counts, SeedError> {
        let archive = self.staging.join(ARCHIVE_FILE);
        let mut file = tokio::fs::File::create(&archive)
            .await
            .map_err(SeedError::io("cannot create the spooled tarball"))?;
        let mut total: u64 = 0;
        while let Some(chunk) = body.next_chunk().await {
            let chunk = chunk.map_err(SeedError::Body)?;
            total = total.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            if total > self.limits.max_archive_bytes {
                return Err(SeedError::TooLarge(format!(
                    "the tarball is larger than {} bytes",
                    self.limits.max_archive_bytes
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(SeedError::io("cannot spool the tarball"))?;
        }
        file.flush()
            .await
            .map_err(SeedError::io("cannot spool the tarball"))?;
        drop(file);
        let tree = self.staging.join(TREE_DIR);
        let limits = self.limits;
        tokio::task::spawn_blocking(move || extract(&archive, &tree, &limits, Layout::Repository))
            .await
            .map_err(|error| SeedError::Io {
                what: "the extraction did not complete".to_owned(),
                source: io::Error::other(error.to_string()),
            })?
    }

    /// Renames each entry of the staging tree into the workspace, once the workspace is still
    /// empty.
    fn publish(&self) -> Result<(), SeedError> {
        if !is_empty(&self.workspace)? {
            return Err(SeedError::NotEmpty(
                "the workspace changed while the tarball was extracted".to_owned(),
            ));
        }
        let tree = self.staging.join(TREE_DIR);
        let entries =
            std::fs::read_dir(&tree).map_err(SeedError::io("cannot list the staging tree"))?;
        for entry in entries {
            let entry = entry.map_err(SeedError::io("cannot list the staging tree"))?;
            std::fs::rename(entry.path(), self.workspace.join(entry.file_name()))
                .map_err(SeedError::io("cannot move the tree into the workspace"))?;
        }
        Ok(())
    }
}

/// Whether `directory` has no entry.
fn is_empty(directory: &Path) -> Result<bool, SeedError> {
    let mut entries =
        std::fs::read_dir(directory).map_err(SeedError::io("cannot list the workspace"))?;
    Ok(entries.next().is_none())
}

/// Removes `path` and everything under it, if it exists.
pub(crate) fn remove_all(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A reader that fails once it has read more than its cap.
struct Capped<R> {
    inner: R,
    remaining: u64,
    cap: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        let read_u64 = u64::try_from(read).unwrap_or(u64::MAX);
        if read_u64 > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("the decompressed tarball is larger than {} bytes", self.cap),
            ));
        }
        self.remaining -= read_u64;
        Ok(read)
    }
}

/// Extracts the gzip tarball at `archive` into the directory `tree`, which is empty, under the
/// rules of [the module](self) and of `layout`.
pub(crate) fn extract(
    archive: &Path,
    tree: &Path,
    limits: &SeedLimits,
    layout: Layout<'_>,
) -> Result<Counts, SeedError> {
    let file = File::open(archive).map_err(SeedError::io("cannot open the spooled tarball"))?;
    let reader = Capped {
        inner: GzDecoder::new(io::BufReader::new(file)),
        remaining: limits.max_unpacked_bytes,
        cap: limits.max_unpacked_bytes,
    };
    let mut tarball = tar::Archive::new(reader);
    let entries = tarball.entries().map_err(invalid)?;
    let mut extractor = Extractor {
        tree,
        limits,
        layout,
        top: None,
        symlinks: HashSet::new(),
        seen: HashSet::new(),
        entries: 0,
        counts: Counts::default(),
    };
    for entry in entries {
        let entry = entry.map_err(invalid)?;
        extractor.entry(entry)?;
    }
    if extractor.top.is_none() {
        return Err(SeedError::InvalidArchive(
            "the tarball holds no entry".to_owned(),
        ));
    }
    if matches!(layout, Layout::Crate { .. }) && extractor.counts.files == 0 {
        return Err(SeedError::InvalidArchive(
            "the crate holds no file".to_owned(),
        ));
    }
    // Each target was checked on its own, lexically. A target can still go through another link of
    // the archive, extracted before or after it: each link is resolved again, now that the whole
    // tree is there, following every link on its way.
    let mut budget = MAX_ARCHIVE_LINK_STEPS;
    for link in &extractor.symlinks {
        resolve_inside(tree, link, &mut budget)?;
    }
    Ok(extractor.counts)
}

/// Checks that the symbolic link at `relative`, in the extracted `tree`, resolves inside the tree:
/// its target is walked one component at a time from the directory of the link, and each link on
/// the way is replaced by its own target, up to [`MAX_LINK_HOPS`] links. A component that does not
/// exist ends the walk inside: a dangling link stays in the workspace.
///
/// The work is bounded: [`MAX_LINK_STEPS`] components for one link, a resolved path of
/// [`MAX_PATH_BYTES`] at most, and `budget`, the components left for every link of the archive.
fn resolve_inside(tree: &Path, relative: &Path, budget: &mut u64) -> Result<(), SeedError> {
    let refuse = |reason: &str| {
        SeedError::InvalidArchive(format!(
            "{}: the symbolic link {reason}",
            relative.display()
        ))
    };
    // The path resolved so far, kept as one buffer, and its depth below the tree.
    let mut candidate = tree.to_path_buf();
    let mut depth = 0_usize;
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            candidate.push(component);
            depth += 1;
        }
    }
    let target = std::fs::read_link(tree.join(relative)).map_err(SeedError::io(format!(
        "cannot read the link {}",
        relative.display()
    )))?;
    let mut pending: VecDeque<OsString> = target
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    let mut hops = 0_usize;
    let mut steps = 0_usize;
    while let Some(component) = pending.pop_front() {
        steps += 1;
        *budget = budget.saturating_sub(1);
        if steps > MAX_LINK_STEPS || *budget == 0 {
            return Err(refuse("takes too many steps to resolve"));
        }
        match Path::new(&component).components().next() {
            Some(Component::Normal(segment)) => {
                candidate.push(segment);
                depth += 1;
                if candidate.as_os_str().len() > tree.as_os_str().len() + MAX_PATH_BYTES {
                    return Err(refuse("resolves to a path that is too long"));
                }
                let is_link = match std::fs::symlink_metadata(&candidate) {
                    Ok(metadata) => metadata.file_type().is_symlink(),
                    // A missing component, or one under a file: the walk ends inside.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        false
                    }
                    Err(error) => {
                        return Err(SeedError::Io {
                            what: format!("cannot resolve the link {}", relative.display()),
                            source: error,
                        });
                    }
                };
                if !is_link {
                    continue;
                }
                hops += 1;
                if hops > MAX_LINK_HOPS {
                    return Err(refuse("goes through too many links"));
                }
                let next = std::fs::read_link(&candidate).map_err(SeedError::io(format!(
                    "cannot read the link {}",
                    candidate.display()
                )))?;
                candidate.pop();
                depth -= 1;
                for part in next.components().rev() {
                    if matches!(part, Component::RootDir | Component::Prefix(_)) {
                        return Err(refuse("goes through an absolute link"));
                    }
                    pending.push_front(part.as_os_str().to_owned());
                }
            }
            Some(Component::ParentDir) => {
                if depth == 0 {
                    return Err(refuse("leaves the workspace through another link"));
                }
                candidate.pop();
                depth -= 1;
            }
            Some(Component::CurDir) | None => {}
            Some(Component::RootDir | Component::Prefix(_)) => {
                return Err(refuse("is absolute"));
            }
        }
    }
    Ok(())
}

/// A read error of the tarball: a cap, or an archive that does not parse.
fn invalid(error: io::Error) -> SeedError {
    if error.kind() == io::ErrorKind::FileTooLarge {
        SeedError::TooLarge(error.to_string())
    } else {
        SeedError::InvalidArchive(format!("not a gzip tarball that the agent reads: {error}"))
    }
}

/// The state of one extraction.
struct Extractor<'a> {
    tree: &'a Path,
    limits: &'a SeedLimits,
    layout: Layout<'a>,
    /// The top-level directory of every entry, which is stripped.
    top: Option<PathBuf>,
    /// The symbolic links written so far, relative to the tree: no entry may go through one.
    symlinks: HashSet<PathBuf>,
    /// The paths written so far, relative to the tree: no path is written twice.
    seen: HashSet<PathBuf>,
    entries: u64,
    counts: Counts,
}

impl Extractor<'_> {
    /// Extracts one entry of the tarball.
    fn entry<R: Read>(&mut self, mut entry: tar::Entry<'_, R>) -> Result<(), SeedError> {
        let kind = entry.header().entry_type();
        // The pax global header of `git archive` carries the commit id, not a file.
        if kind == EntryType::XGlobalHeader {
            return Ok(());
        }
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            return Err(SeedError::TooLarge(format!(
                "the tarball holds more than {} entries",
                self.limits.max_entries
            )));
        }
        let path = entry.path().map_err(invalid)?.into_owned();
        let Some(relative) = self.strip(&path)? else {
            if kind != EntryType::Directory {
                return Err(SeedError::InvalidArchive(format!(
                    "{}: the top-level entry is not a directory",
                    path.display()
                )));
            }
            return Ok(());
        };
        let mode = entry.header().mode().map_err(invalid)?;
        if mode & SPECIAL_MODE_BITS != 0 {
            return Err(SeedError::InvalidArchive(format!(
                "{}: the mode {mode:o} has the setuid, setgid or sticky bit",
                relative.display()
            )));
        }
        if let Some(link) = relative
            .ancestors()
            .skip(1)
            .find(|ancestor| self.symlinks.contains(*ancestor))
        {
            return Err(SeedError::InvalidArchive(format!(
                "{}: the entry is under the symbolic link {}",
                relative.display(),
                link.display()
            )));
        }
        if !self.seen.insert(relative.clone()) && kind != EntryType::Directory {
            return Err(SeedError::InvalidArchive(format!(
                "{}: two entries name this path",
                relative.display()
            )));
        }
        let target = self.tree.join(&relative);
        match kind {
            EntryType::Directory => {
                std::fs::create_dir_all(&target).map_err(SeedError::io(format!(
                    "cannot create {}",
                    relative.display()
                )))?;
                self.counts.directories += 1;
            }
            EntryType::Regular => self.file(&mut entry, &relative, &target, mode)?,
            EntryType::Symlink if matches!(self.layout, Layout::Crate { .. }) => {
                return Err(SeedError::InvalidArchive(format!(
                    "{}: a crate holds no symbolic link",
                    relative.display()
                )));
            }
            EntryType::Symlink => {
                let link = entry
                    .link_name()
                    .map_err(invalid)?
                    .ok_or_else(|| {
                        SeedError::InvalidArchive(format!(
                            "{}: the symbolic link has no target",
                            relative.display()
                        ))
                    })?
                    .into_owned();
                check_link(&relative, &link)?;
                self.parent(&relative, &target)?;
                symlink(&link, &target).map_err(SeedError::io(format!(
                    "cannot create the symbolic link {}",
                    relative.display()
                )))?;
                self.symlinks.insert(relative);
                self.counts.symlinks += 1;
            }
            other => {
                return Err(SeedError::InvalidArchive(format!(
                    "{}: the entry type {other:?} is not a regular file, a directory or a \
                     symbolic link",
                    relative.display()
                )));
            }
        }
        Ok(())
    }

    /// The path of `path` inside the top-level directory, checked, or `None` for the top-level
    /// directory itself.
    fn strip(&mut self, path: &Path) -> Result<Option<PathBuf>, SeedError> {
        let refuse =
            |reason: &str| SeedError::InvalidArchive(format!("{}: {reason}", path.display()));
        if path.as_os_str().len() > MAX_PATH_BYTES {
            return Err(refuse("the path is too long"));
        }
        let mut components = path.components();
        let first = match components.next() {
            Some(Component::Normal(first)) => first,
            Some(Component::RootDir | Component::Prefix(_)) => {
                return Err(refuse("the path is absolute"));
            }
            Some(Component::ParentDir | Component::CurDir) | None => {
                return Err(refuse("the path has a `.` or `..` segment, or is empty"));
            }
        };
        check_segment(first).map_err(&refuse)?;
        match &self.top {
            Some(top) if top.as_os_str() != first => {
                return Err(refuse(
                    "the entry is outside the one top-level directory of the tarball",
                ));
            }
            Some(_) => {}
            None => {
                if let Layout::Crate { top } = self.layout
                    && first != top
                {
                    return Err(refuse(&format!(
                        "the top-level directory of the crate is not {top}"
                    )));
                }
                self.top = Some(PathBuf::from(first));
            }
        }
        let mut relative = PathBuf::new();
        for component in components {
            match component {
                Component::Normal(segment) => {
                    check_segment(segment).map_err(&refuse)?;
                    relative.push(segment);
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(refuse("the path is absolute"));
                }
                Component::ParentDir | Component::CurDir => {
                    return Err(refuse("the path has a `.` or `..` segment"));
                }
            }
        }
        Ok((!relative.as_os_str().is_empty()).then_some(relative))
    }

    /// Creates the parent directories of `target`.
    fn parent(&self, relative: &Path, target: &Path) -> Result<(), SeedError> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(SeedError::io(format!(
                "cannot create the directory of {}",
                relative.display()
            )))?;
        }
        Ok(())
    }

    /// Writes the regular file of `entry` to `target`, with the mode `0755` or `0644`.
    fn file<R: Read>(
        &mut self,
        entry: &mut tar::Entry<'_, R>,
        relative: &Path,
        target: &Path,
        mode: u32,
    ) -> Result<(), SeedError> {
        self.parent(relative, target)?;
        let mode = if mode & EXECUTABLE_BITS == 0 {
            0o644
        } else {
            0o755
        };
        let size = entry.header().size().map_err(invalid)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(target)
            .map_err(SeedError::io(format!(
                "cannot create {}",
                relative.display()
            )))?;
        // The umask filters the mode of `open`: set it again, so that it never depends on it.
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(SeedError::io(format!(
                "cannot set the mode of {}",
                relative.display()
            )))?;
        let copied = io::copy(&mut entry.take(size), &mut file).map_err(invalid)?;
        if copied != size {
            return Err(SeedError::InvalidArchive(format!(
                "{}: the tarball ends inside the file",
                relative.display()
            )));
        }
        self.counts.files += 1;
        self.counts.bytes = self.counts.bytes.saturating_add(size);
        Ok(())
    }
}

/// Checks one segment of a path: not `.git` in any case, which would make the workspace a Git
/// repository of its own. `git archive` never writes one.
fn check_segment(segment: &OsStr) -> Result<(), &'static str> {
    if segment.eq_ignore_ascii_case(".git") {
        return Err("the path has a `.git` segment");
    }
    Ok(())
}

/// Checks the target `link` of the symbolic link at `relative`: relative, and inside the
/// workspace once resolved from the directory of the link, without following any other link.
fn check_link(relative: &Path, link: &Path) -> Result<(), SeedError> {
    let refuse = |reason: &str| {
        SeedError::InvalidArchive(format!(
            "{}: the symbolic link to {} {reason}",
            relative.display(),
            link.display()
        ))
    };
    if link.as_os_str().is_empty() || link.as_os_str().len() > MAX_PATH_BYTES {
        return Err(refuse("has an empty or too long target"));
    }
    // The depth of the directory of the link, below the workspace.
    let mut depth = relative.components().count().saturating_sub(1);
    for component in link.components() {
        match component {
            Component::Normal(segment) => {
                check_segment(segment).map_err(&refuse)?;
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| refuse("leaves the workspace"))?;
            }
            Component::RootDir | Component::Prefix(_) => return Err(refuse("is absolute")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use similar_asserts::assert_eq;
    use tempfile::TempDir;

    use super::{BodyChunks, SeedError, SeedLimits, Seeder};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const TOP: &str = "mechanema-krixis-0123456";

    /// One entry of a test tarball.
    enum Item<'a> {
        Dir(&'a str),
        File(&'a str, &'a [u8], u32),
        Link(&'a str, &'a str),
        Raw(tar::EntryType, &'a str, u32),
    }

    /// Writes `name` into the header, byte for byte: the tar crate refuses `..` and absolute
    /// paths in `set_path`, and the tests need them.
    fn set_name(header: &mut tar::Header, name: &str) {
        let field = &mut header.as_old_mut().name;
        field.fill(0);
        field[..name.len()].copy_from_slice(name.as_bytes());
    }

    /// A gzip tarball of `items`, written as `git archive` would: a pax global header first.
    fn tarball(items: &[Item<'_>]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut global = tar::Header::new_ustar();
        let comment = format!("52 comment={COMMIT}\n");
        global.set_entry_type(tar::EntryType::XGlobalHeader);
        set_name(&mut global, "pax_global_header");
        global.set_size(comment.len() as u64);
        global.set_cksum();
        builder
            .append(&global, comment.as_bytes())
            .expect("should append");
        for item in items {
            let mut header = tar::Header::new_ustar();
            match item {
                Item::Dir(name) => {
                    header.set_entry_type(tar::EntryType::Directory);
                    set_name(&mut header, name);
                    header.set_mode(0o775);
                    header.set_size(0);
                    header.set_cksum();
                    builder.append(&header, &[][..]).expect("should append");
                }
                Item::File(name, content, mode) => {
                    header.set_entry_type(tar::EntryType::Regular);
                    set_name(&mut header, name);
                    header.set_mode(*mode);
                    header.set_size(content.len() as u64);
                    header.set_cksum();
                    builder.append(&header, *content).expect("should append");
                }
                Item::Link(name, target) if target.len() > 100 => {
                    // A target longer than the ustar field goes in a GNU long link entry.
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_mode(0o777);
                    header.set_size(0);
                    builder
                        .append_link(&mut header, name, target)
                        .expect("should append a long link");
                }
                Item::Link(name, target) => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    set_name(&mut header, name);
                    header.set_mode(0o777);
                    header.set_size(0);
                    header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
                    header.set_cksum();
                    builder.append(&header, &[][..]).expect("should append");
                }
                Item::Raw(kind, name, mode) => {
                    header.set_entry_type(*kind);
                    set_name(&mut header, name);
                    header.set_mode(*mode);
                    header.set_size(0);
                    header.set_cksum();
                    builder.append(&header, &[][..]).expect("should append");
                }
            }
        }
        let tar = builder.into_inner().expect("should finish the tarball");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar).expect("should compress");
        encoder.finish().expect("should compress")
    }

    /// A body sent in fixed chunks, then cut with `cut` if it is set.
    struct Chunks {
        chunks: std::collections::VecDeque<Vec<u8>>,
        cut: Option<&'static str>,
    }

    impl Chunks {
        fn of(archive: &[u8]) -> Self {
            Self {
                chunks: archive.chunks(7).map(<[u8]>::to_vec).collect(),
                cut: None,
            }
        }
    }

    impl BodyChunks for Chunks {
        async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>> {
            match self.chunks.pop_front() {
                Some(chunk) => Some(Ok(chunk)),
                None => self.cut.take().map(|reason| Err(reason.to_owned())),
            }
        }
    }

    struct Fixture {
        workspace: TempDir,
        state: TempDir,
        seeder: Seeder,
    }

    impl Fixture {
        fn new(limits: SeedLimits) -> Self {
            let workspace = tempfile::tempdir().expect("should create the workspace");
            let state = tempfile::tempdir().expect("should create the state directory");
            let seeder = Seeder::new(state.path(), workspace.path(), limits, Arc::from("boot-1"))
                .expect("should build the seeder");
            Self {
                workspace,
                state,
                seeder,
            }
        }

        fn ws(&self) -> &Path {
            self.workspace.path()
        }

        /// Seeds from `archive`, sent in chunks of 7 bytes.
        async fn seed(
            &self,
            commit: &str,
            archive: &[u8],
        ) -> Result<super::SeedResponse, SeedError> {
            self.seeder.seed(commit, &mut Chunks::of(archive)).await
        }

        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = walk(self.ws(), self.ws());
            names.sort();
            names
        }
    }

    fn walk(root: &Path, directory: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in fs::read_dir(directory).expect("should list") {
            let entry = entry.expect("should list");
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .expect("under the root")
                .display()
                .to_string();
            let kind = entry.file_type().expect("should stat");
            if kind.is_dir() {
                names.push(format!("{name}/"));
                names.extend(walk(root, &path));
            } else {
                names.push(name);
            }
        }
        names
    }

    fn repository() -> Vec<u8> {
        tarball(&[
            Item::Dir(&format!("{TOP}/")),
            Item::File(&format!("{TOP}/README.md"), b"# Krixis\n", 0o664),
            Item::Dir(&format!("{TOP}/src/")),
            Item::File(&format!("{TOP}/src/lib.rs"), b"pub fn f() {}\n", 0o664),
            Item::File(&format!("{TOP}/run.sh"), b"#!/bin/sh\n", 0o775),
            Item::File(&format!("{TOP}/logo.bin"), &[0, 159, 146, 150, 255], 0o664),
            Item::Link(&format!("{TOP}/src/readme"), "../README.md"),
        ])
    }

    #[tokio::test]
    async fn a_tarball_seeds_the_empty_workspace_without_its_top_directory() {
        let fixture = Fixture::new(SeedLimits::default());

        let response = fixture
            .seed(COMMIT, &repository())
            .await
            .expect("should seed");

        assert_eq!(
            fixture.entries(),
            [
                "README.md",
                "logo.bin",
                "run.sh",
                "src/",
                "src/lib.rs",
                "src/readme"
            ]
        );
        assert_eq!(response.commit, COMMIT);
        assert_eq!(response.boot_id, "boot-1");
        assert_eq!(
            (
                response.files,
                response.directories,
                response.symlinks,
                response.bytes
            ),
            (4, 1, 1, 9 + 14 + 10 + 5)
        );
        let mode = |name: &str| {
            fs::metadata(fixture.ws().join(name))
                .expect("should stat")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("run.sh"), 0o755);
        assert_eq!(mode("README.md"), 0o644);
        assert_eq!(
            fs::read(fixture.ws().join("logo.bin")).expect("should read"),
            [0, 159, 146, 150, 255]
        );
        assert_eq!(
            fs::read_link(fixture.ws().join("src/readme")).expect("should read the link"),
            Path::new("../README.md")
        );
        assert!(
            !fixture.state.path().join("seed").exists(),
            "the staging is removed"
        );
    }

    #[tokio::test]
    async fn a_retry_of_the_same_commit_answers_the_first_seed_and_another_commit_is_refused() {
        let fixture = Fixture::new(SeedLimits::default());
        let first = fixture
            .seed(COMMIT, &repository())
            .await
            .expect("should seed");

        let retry = fixture
            .seed(COMMIT, b"not even a tarball")
            .await
            .expect("a retry should read nothing");
        let other = fixture.seed(OTHER, &repository()).await;

        assert_eq!(retry, first);
        assert!(
            matches!(&other, Err(SeedError::NotEmpty(message)) if message.contains(COMMIT)),
            "got {other:?}"
        );
    }

    #[tokio::test]
    async fn a_workspace_that_this_boot_did_not_seed_is_never_seeded() {
        let fixture = Fixture::new(SeedLimits::default());
        fs::write(fixture.ws().join("left-behind"), b"stale").expect("should write");

        let result = fixture.seed(COMMIT, &repository()).await;

        assert!(
            matches!(&result, Err(SeedError::NotEmpty(_))),
            "got {result:?}"
        );
        assert_eq!(fixture.entries(), ["left-behind"]);
    }

    #[tokio::test]
    async fn a_new_boot_removes_the_staging_left_behind() {
        let workspace = tempfile::tempdir().expect("should create the workspace");
        let state = tempfile::tempdir().expect("should create the state directory");
        fs::create_dir_all(state.path().join("seed/tree/half")).expect("should create");

        let _seeder = Seeder::new(
            state.path(),
            workspace.path(),
            SeedLimits::default(),
            Arc::from("boot-2"),
        )
        .expect("should build");

        assert!(!state.path().join("seed").exists());
    }

    #[tokio::test]
    async fn archives_that_escape_or_hold_special_entries_are_refused_and_leave_the_workspace_empty()
     {
        let top = |name: &str| format!("{TOP}/{name}");
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "absolute path",
                tarball(&[Item::File("/etc/passwd", b"x", 0o644)]),
            ),
            (
                "dot-dot",
                tarball(&[Item::File(&top("../escape"), b"x", 0o644)]),
            ),
            (
                "two top-level directories",
                tarball(&[
                    Item::File(&top("a"), b"x", 0o644),
                    Item::File("other/b", b"x", 0o644),
                ]),
            ),
            (
                "a .git directory",
                tarball(&[Item::File(&top(".GIT/config"), b"x", 0o644)]),
            ),
            (
                "an absolute link",
                tarball(&[Item::Link(&top("passwd"), "/etc/passwd")]),
            ),
            (
                "a link that leaves",
                tarball(&[Item::Link(&top("src/up"), "../../outside")]),
            ),
            (
                "a chain of links that leaves",
                tarball(&[
                    Item::Dir(&top("sub/")),
                    Item::Link(&top("sub/up"), ".."),
                    Item::Link(&top("sub/out"), "up/.."),
                ]),
            ),
            (
                "a link through a link extracted after it",
                tarball(&[
                    Item::Link(&top("escape"), "d/b/../.."),
                    Item::Dir(&top("d/")),
                    Item::Link(&top("d/b"), ".."),
                ]),
            ),
            (
                "a loop of links",
                tarball(&[
                    Item::Link(&top("ping"), "pong/x"),
                    Item::Link(&top("pong"), "ping"),
                ]),
            ),
            (
                "a file under a link",
                tarball(&[
                    Item::Dir(&top("real/")),
                    Item::Link(&top("alias"), "real"),
                    Item::File(&top("alias/x"), b"x", 0o644),
                ]),
            ),
            (
                "a hard link",
                tarball(&[Item::Raw(tar::EntryType::Link, &top("hard"), 0o644)]),
            ),
            (
                "a device",
                tarball(&[Item::Raw(tar::EntryType::Char, &top("tty"), 0o644)]),
            ),
            (
                "a FIFO",
                tarball(&[Item::Raw(tar::EntryType::Fifo, &top("pipe"), 0o644)]),
            ),
            (
                "a setuid file",
                tarball(&[Item::File(&top("suid"), b"x", 0o4755)]),
            ),
            (
                "a path twice",
                tarball(&[
                    Item::File(&top("a"), b"x", 0o644),
                    Item::File(&top("a"), b"y", 0o644),
                ]),
            ),
            ("not gzip", b"plain bytes".to_vec()),
        ];
        for (name, archive) in cases {
            let fixture = Fixture::new(SeedLimits::default());

            let result = fixture.seed(COMMIT, &archive).await;

            assert!(
                matches!(&result, Err(SeedError::InvalidArchive(_))),
                "{name}: got {result:?}"
            );
            assert_eq!(
                fixture.entries(),
                Vec::<String>::new(),
                "{name}: the workspace stays empty"
            );
        }
    }

    #[tokio::test]
    async fn a_chain_of_links_that_stays_inside_is_extracted() {
        let fixture = Fixture::new(SeedLimits::default());
        let top = |name: &str| format!("{TOP}/{name}");
        let archive = tarball(&[
            Item::Dir(&top("docs/v2/")),
            Item::File(&top("docs/v2/README.md"), b"v2\n", 0o644),
            Item::Link(&top("docs/latest"), "v2"),
            Item::Link(&top("readme"), "docs/latest/README.md"),
            Item::Link(&top("dangling"), "docs/latest/missing/../../v2"),
        ]);

        let result = fixture.seed(COMMIT, &archive).await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            fs::read(fixture.ws().join("readme")).expect("the chain should resolve"),
            b"v2\n"
        );
    }

    #[tokio::test]
    async fn a_link_that_takes_too_many_steps_to_resolve_is_refused() {
        // Each link points at the next one through a long detour: within the hops, past the steps.
        let fixture = Fixture::new(SeedLimits::default());
        let top = |name: &str| format!("{TOP}/{name}");
        let detour = "d/../".repeat(200);
        let names: Vec<String> = (0..12).map(|index| top(&format!("l{index}"))).collect();
        let targets: Vec<String> = (0..12)
            .map(|index| format!("{detour}l{}", index + 1))
            .collect();
        let mut items: Vec<Item<'_>> = names
            .iter()
            .zip(&targets)
            .map(|(name, target)| Item::Link(name, target))
            .collect();
        let last = top("l12");
        items.push(Item::File(&last, b"end\n", 0o644));
        let deep = tarball(&items);

        let result = fixture.seed(COMMIT, &deep).await;

        assert!(
            matches!(&result, Err(SeedError::InvalidArchive(message)) if message.contains("too many steps")),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn each_cap_refuses_the_archive() {
        let archive = repository();
        let caps = [
            SeedLimits {
                max_archive_bytes: 64,
                ..SeedLimits::default()
            },
            SeedLimits {
                max_unpacked_bytes: 2048,
                ..SeedLimits::default()
            },
            SeedLimits {
                max_entries: 3,
                ..SeedLimits::default()
            },
        ];
        for limits in caps {
            let fixture = Fixture::new(limits);

            let result = fixture.seed(COMMIT, &archive).await;

            assert!(
                matches!(&result, Err(SeedError::TooLarge(_))),
                "{limits:?}: got {result:?}"
            );
            assert_eq!(fixture.entries(), Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn a_cut_body_seeds_nothing_and_a_retry_seeds_the_workspace() {
        let fixture = Fixture::new(SeedLimits::default());
        let archive = repository();
        let mut body = Chunks::of(&archive[..10]);
        body.cut = Some("the connection was reset");

        let cut = fixture.seeder.seed(COMMIT, &mut body).await;
        let retry = fixture.seed(COMMIT, &archive).await;

        assert!(matches!(&cut, Err(SeedError::Body(_))), "got {cut:?}");
        assert!(retry.is_ok(), "got {retry:?}");
        assert_eq!(fixture.entries().len(), 6);
    }
}
