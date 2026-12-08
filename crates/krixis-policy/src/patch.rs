// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The patch parser of the final diff gate: section 7 of the specification, "Final Diff Gate".
//!
//! It reads the patch that `krixis-sandbox-agent` produces with `git diff --binary --full-index
//! --no-renames`, in the format of git-diff(1), "Generating patch text with -p", as Git v2.47.3,
//! the Git of the sandbox image, writes it: `builtin_diff` and `fill_metainfo` of `diff.c`, and
//! `quote_two_c_style` of `quote.c`. It accepts only what Git writes, and fails on anything else.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Range;

use crate::path::{PathError, RepoPath};
use crate::quote::{quote_two, unquote};

/// The line that starts the section of each file.
const DIFF_GIT: &[u8] = b"diff --git ";

/// The line that Git writes after a line with no newline at the end of the file.
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file";

/// The line that starts the binary patch of a file.
const BINARY_PATCH: &[u8] = b"GIT binary patch";

/// The headers that Git writes, to name the one that stands out of its place.
const HEADERS: [&str; 18] = [
    "diff --git ",
    "old mode ",
    "new mode ",
    "deleted file mode ",
    "new file mode ",
    "similarity index ",
    "rename from ",
    "rename to ",
    "copy from ",
    "copy to ",
    "index ",
    "--- ",
    "+++ ",
    "@@ ",
    "GIT binary patch",
    "literal ",
    "delta ",
    "\\ No newline at end of file",
];

/// The headers that Git writes with options other than those of the sandbox agent. The gate
/// refuses them: `dissimilarity index` comes with `-B`, `Binary files ... differ` carries no
/// content, without `--binary`, and `diff --cc` and `diff --combined` show a merge.
const UNSUPPORTED: [&str; 4] = [
    "dissimilarity index ",
    "Binary files ",
    "diff --cc ",
    "diff --combined ",
];

/// The mode of a file in a Git tree, as the patch gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileMode {
    /// `100644`: a regular file.
    Regular,
    /// `100755`: an executable file.
    Executable,
    /// `120000`: a symbolic link.
    Symlink,
    /// `160000`: a gitlink, the commit of a submodule.
    Gitlink,
}

impl FileMode {
    /// The mode as Git writes it, in octal.
    #[must_use]
    pub const fn octal(self) -> u32 {
        match self {
            Self::Regular => 0o100_644,
            Self::Executable => 0o100_755,
            Self::Symlink => 0o120_000,
            Self::Gitlink => 0o160_000,
        }
    }

    /// Whether both modes are of the same type of object: a regular file, executable or not, a
    /// symbolic link or a gitlink. Git shows a change of type as a deletion and a creation.
    const fn same_type(self, other: Self) -> bool {
        matches!(
            (self, other),
            (
                Self::Regular | Self::Executable,
                Self::Regular | Self::Executable
            ) | (Self::Symlink, Self::Symlink)
                | (Self::Gitlink, Self::Gitlink)
        )
    }
}

impl fmt::Display for FileMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:06o}", self.octal())
    }
}

/// One side of a changed file: its path and its mode, before or after the change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSide {
    /// The path, relative to the repository root.
    pub path: RepoPath,
    /// The mode.
    pub mode: FileMode,
}

/// How a file changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// The file is new: it has no old side.
    Added,
    /// The file is deleted: it has no new side.
    Deleted,
    /// The file keeps its path: its content, its mode or both change.
    Modified,
    /// The file moves from its old path to its new one. `git diff --no-renames` never writes one.
    Renamed {
        /// The similarity index, in percent.
        similarity: u8,
    },
    /// The file at the new path is a copy of the one at the old path, which stays. `git diff
    /// --no-renames` never writes one.
    Copied {
        /// The similarity index, in percent.
        similarity: u8,
    },
}

/// What the section of a file carries after its headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    /// No hunk and no binary patch: a change of mode only, a rename with no change, or an empty
    /// file created or deleted.
    Empty,
    /// Hunks of text.
    Text,
    /// A `GIT binary patch`.
    Binary,
}

/// The object names of the `index` line: the blob before and after the change, in full.
///
/// The name of a side that does not exist, the old side of a new file or the new side of a deleted
/// one, is all zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobIds {
    /// The object name of the blob before the change.
    pub old: String,
    /// The object name of the blob after the change.
    pub new: String,
}

/// One changed file of the patch, as its headers give it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// How the file changes.
    pub kind: ChangeKind,
    /// The file before the change, unless it is new.
    pub old: Option<FileSide>,
    /// The file after the change, unless it is deleted.
    pub new: Option<FileSide>,
    /// The blob ids of the `index` line. Git writes none when the content does not change.
    pub index: Option<BlobIds>,
    /// What the section carries after its headers.
    pub content: Content,
}

impl FileChange {
    /// The sides of the file that exist: the old one, then the new one.
    pub fn sides(&self) -> impl Iterator<Item = &FileSide> {
        self.old.iter().chain(&self.new)
    }

    /// The paths that the change touches: the old one, then the new one when it differs.
    pub fn paths(&self) -> impl Iterator<Item = &RepoPath> {
        let old = self.old.as_ref().map(|side| &side.path);
        let new = self
            .new
            .as_ref()
            .map(|side| &side.path)
            .filter(|path| Some(*path) != old);
        old.into_iter().chain(new)
    }
}

/// One changed file of the patch, with where its content lies in the patch.
///
/// The control plane builds the commit of a run from the patch that the final diff gate read
/// (issue #7): it applies the content of each section that this parser delimited, never one that
/// another reading of the patch would find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSection {
    /// The file, as its headers give it.
    pub change: FileChange,
    /// The bytes of the patch after the headers of the section, to its end: the `---` and `+++`
    /// lines and the hunks of a text change, the `GIT binary patch` line and its two blocks of a
    /// binary one, or nothing.
    pub content: Range<usize>,
}

/// Why the parser refuses a line of the patch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PatchErrorKind {
    /// The patch does not end with a newline: it was cut.
    #[error("the patch does not end with a newline")]
    MissingNewline,
    /// The line is not one that the parser accepts here.
    #[error("the line is not a header that the parser accepts here")]
    Unrecognized,
    /// A header that Git writes, out of its place in the section of a file, or twice.
    #[error("header `{0}` is out of its place")]
    OutOfPlace(&'static str),
    /// A header that Git writes only with options the sandbox agent does not pass.
    #[error("header `{0}` comes from other options of `git diff`, and is refused")]
    Unsupported(&'static str),
    /// A header that must come next is missing.
    #[error("expected a `{0}` line")]
    Expected(&'static str),
    /// A header line or a path holds a NUL byte.
    #[error("a header line or a path holds a NUL byte")]
    NulByte,
    /// A quoted path does not unquote: an escape that Git does not write, or no closing quote.
    #[error("a quoted path does not unquote")]
    BadQuoting,
    /// A path lacks the prefix that Git writes: `a/` before the change, `b/` after it.
    #[error("a path does not start with `{0}`")]
    WrongPrefix(&'static str),
    /// A path is not written the way Git writes it: quoted when Git leaves it bare, bare with a
    /// byte that Git quotes, or with an escape that Git does not use for its byte.
    #[error("a path is not quoted the way Git quotes it")]
    NonCanonicalPath,
    /// A path is not valid UTF-8.
    #[error("a path is not valid UTF-8")]
    NonUtf8Path,
    /// A path does not normalize to a file of the repository.
    #[error("invalid path: {0}")]
    InvalidPath(PathError),
    /// A path holds a `.` or `..` segment, which Git never writes.
    #[error("path {path:?} is not normalized")]
    NotNormalized {
        /// The path as written.
        path: String,
    },
    /// The two paths of the `diff --git` line cannot be told apart.
    #[error("the two paths of the `diff --git` line cannot be told apart")]
    AmbiguousPaths,
    /// A header names another path than the `diff --git` line: the two paths of that line differ
    /// with no rename or copy header to explain it, or a `---` or `+++` line disagrees with it.
    #[error("the paths of header `{header}` disagree with the section of the file")]
    PathMismatch {
        /// The header.
        header: &'static str,
    },
    /// A mode is not six octal digits.
    #[error("a mode is not six octal digits")]
    BadMode,
    /// A mode that Git does not write for a file of a tree.
    #[error("mode {0:06o} is not a mode of a file in a Git tree")]
    UnknownMode(u32),
    /// The modes of the section contradict each other: an `old mode` equal to its `new mode`, or
    /// a mode on the `index` line next to an `old mode`, a `new file mode` or a `deleted file
    /// mode`.
    #[error("the modes of the section contradict each other")]
    ConflictingModes,
    /// The section gives no mode for a side of the file.
    #[error("the section gives no mode for a side of the file")]
    MissingMode,
    /// The `index` line is not two full object names of the same length, or contradicts the
    /// section: equal names, or a name of zeros on a side that exists.
    #[error("the `index` line is not two full object names that fit the section")]
    BadIndex,
    /// The section carries content but no `index` line.
    #[error("the section carries content but no `index` line")]
    MissingIndex,
    /// The `index` line of a file that keeps a side on both ends gives two blobs, but the section
    /// carries no hunk and no binary patch: the patch was cut after its headers.
    #[error("the blobs of the `index` line differ, but the section carries no content")]
    MissingContent,
    /// The similarity index is not a percentage.
    #[error("the similarity index is not a percentage")]
    BadSimilarity,
    /// A hunk header is not `@@ -a,b +c,d @@`, or counts no line.
    #[error("the hunk header is not `@@ -a,b +c,d @@`")]
    BadHunkHeader,
    /// The lines of a hunk do not add up to its counts: the patch ends inside it, a line where it
    /// continues does not start with ` `, `+`, `-` or `\`, or a line follows it.
    #[error("the lines of the hunk do not add up to the counts of its header")]
    HunkCounts,
    /// The `---` and `+++` lines are followed by no hunk.
    #[error("the `---` and `+++` lines are followed by no hunk")]
    NoHunk,
    /// A binary patch is not two blocks of `literal` or `delta` data, each ended by an empty line.
    #[error("the binary patch is malformed")]
    BadBinary,
    /// Two sections touch the same path, other than the deletion and the creation that show a
    /// change of type.
    #[error("path {path:?} is in two sections of the patch")]
    DuplicatePath {
        /// The path.
        path: String,
    },
}

/// A patch that the parser refuses: the line and the reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line} of the patch: {kind}")]
pub struct PatchError {
    /// The line, from 1.
    pub line: usize,
    /// Why the parser refuses it.
    pub kind: PatchErrorKind,
}

/// Parses `patch`, the output of `git diff --binary --full-index --no-renames`.
///
/// Returns each changed file, in the order of the patch, with its old and new path and its old and
/// new mode. An empty patch has no file.
///
/// The parser fails closed: it never skips a line or a file.
///
/// - Each section starts with a `diff --git` line. Its extended headers follow in the order Git
///   writes them: `old mode` and `new mode`, or `new file mode`, or `deleted file mode`; then
///   `similarity index` with `rename from` and `rename to`, or `copy from` and `copy to`; then
///   `index`.
/// - The section ends there, or goes on with `---` and `+++` and text hunks, or with a `GIT binary
///   patch`. Each hunk is read by the counts of its `@@ -a,b +c,d @@` header, and each binary block
///   to its empty line, so file content that looks like a header stays content.
/// - Each path must be written exactly as Git writes it, quoted or bare, with its `a/` or `b/`
///   prefix: it is decoded, written again, and compared byte for byte. It must be valid UTF-8,
///   without NUL, and normalized. The two paths of `diff --git` must be equal unless a rename or a
///   copy header names them.
/// - A path is in one section only, but for the deletion and the creation by which Git shows a
///   change of type, such as a file that becomes a symbolic link.
///
/// It runs in time linear in the size of the patch, but for the map of the paths seen, which adds
/// a logarithmic factor per path.
///
/// # Errors
///
/// Returns [`PatchError`] at the first line that Git would not write: see [`PatchErrorKind`].
pub fn parse_patch(patch: &[u8]) -> Result<Vec<FileChange>, PatchError> {
    parse_sections(patch)
        .map(|sections| sections.into_iter().map(|section| section.change).collect())
}

/// Parses `patch` as [`parse_patch`] does, and returns each changed file with the range of its
/// content in `patch`.
///
/// # Errors
///
/// Returns [`PatchError`] as [`parse_patch`] does.
pub fn parse_sections(patch: &[u8]) -> Result<Vec<PatchSection>, PatchError> {
    if patch.is_empty() {
        return Ok(Vec::new());
    }
    if !patch.ends_with(b"\n") {
        let line = patch.iter().filter(|byte| **byte == b'\n').count() + 1;
        return Err(PatchError {
            line,
            kind: PatchErrorKind::MissingNewline,
        });
    }
    let mut lines = Lines::new(patch);
    let mut files: Vec<PatchSection> = Vec::new();
    // The index of the last file that touched each path.
    let mut touched: BTreeMap<RepoPath, usize> = BTreeMap::new();
    while let Some(first) = lines.consume() {
        let line = lines.number();
        let (file, content) = parse_file(first, &mut lines)?;
        for path in file.paths() {
            if let Some(&previous) = touched.get(path) {
                let type_change = previous + 1 == files.len()
                    && files
                        .get(previous)
                        .is_some_and(|before| is_type_change(&before.change, &file));
                if !type_change {
                    return Err(PatchError {
                        line,
                        kind: PatchErrorKind::DuplicatePath {
                            path: path.as_str().into(),
                        },
                    });
                }
            }
        }
        for path in file.paths() {
            touched.insert(path.clone(), files.len());
        }
        files.push(PatchSection {
            change: file,
            content,
        });
    }
    Ok(files)
}

/// The lines of the patch, without their newline, with the number of the last one consumed.
struct Lines<'a> {
    upcoming: Option<&'a [u8]>,
    rest: &'a [u8],
    number: usize,
    /// The length of the whole patch.
    len: usize,
}

impl<'a> Lines<'a> {
    fn new(patch: &'a [u8]) -> Self {
        let (upcoming, rest) = split_line(patch);
        Self {
            upcoming,
            rest,
            number: 0,
            len: patch.len(),
        }
    }

    /// The offset in the patch of the next line, still to consume: the length of the patch at its
    /// end. Every line ends with a newline: [`parse_sections`] checks it first.
    fn offset(&self) -> usize {
        let upcoming = self.upcoming.map_or(0, |line| line.len() + 1);
        self.len - self.rest.len() - upcoming
    }

    /// The next line, still to consume.
    const fn peek(&self) -> Option<&'a [u8]> {
        self.upcoming
    }

    /// Consumes the next line.
    fn consume(&mut self) -> Option<&'a [u8]> {
        let line = self.upcoming?;
        self.number += 1;
        (self.upcoming, self.rest) = split_line(self.rest);
        Some(line)
    }

    /// The number of the last line consumed, from 1.
    const fn number(&self) -> usize {
        self.number
    }

    /// An error on the last line consumed.
    const fn error(&self, kind: PatchErrorKind) -> PatchError {
        PatchError {
            line: self.number,
            kind,
        }
    }

    /// An error on the next line, still to consume.
    const fn error_next(&self, kind: PatchErrorKind) -> PatchError {
        PatchError {
            line: self.number + 1,
            kind,
        }
    }
}

/// Splits the first line off `bytes`.
fn split_line(bytes: &[u8]) -> (Option<&[u8]>, &[u8]) {
    if bytes.is_empty() {
        return (None, bytes);
    }
    match bytes.iter().position(|byte| *byte == b'\n') {
        Some(end) => (bytes.get(..end), bytes.get(end + 1..).unwrap_or_default()),
        None => (Some(bytes), &[]),
    }
}

/// The modes that the first extended headers give.
#[derive(Debug, Clone, Copy)]
enum Modes {
    /// No mode header: the `index` line gives the one mode of both sides.
    Unchanged,
    /// `old mode` and `new mode`.
    Changed(FileMode, FileMode),
    /// `new file mode`.
    Added(FileMode),
    /// `deleted file mode`.
    Deleted(FileMode),
}

/// A rename or a copy, from its headers.
struct Moved {
    kind: ChangeKind,
    from: RepoPath,
    to: RepoPath,
}

/// The `index` line.
struct IndexLine {
    ids: BlobIds,
    mode: Option<FileMode>,
    line: usize,
}

/// Parses the section of one file, from its `diff --git` line, `first`, already consumed, and
/// returns the range of its content.
fn parse_file(
    first: &[u8],
    lines: &mut Lines<'_>,
) -> Result<(FileChange, Range<usize>), PatchError> {
    let diff_line = lines.number();
    let Some(names) = first.strip_prefix(DIFF_GIT) else {
        return Err(lines.error(unexpected(first)));
    };
    if first.contains(&0) {
        return Err(lines.error(PatchErrorKind::NulByte));
    }

    let modes = parse_modes(lines)?;
    let moved = match take(lines, b"similarity index ")? {
        Some(_) if matches!(modes, Modes::Added(_) | Modes::Deleted(_)) => {
            return Err(lines.error(PatchErrorKind::OutOfPlace("similarity index")));
        }
        Some(value) => {
            let similarity = parse_similarity(value).map_err(|kind| lines.error(kind))?;
            Some(parse_move(lines, similarity)?)
        }
        None => None,
    };
    let index = match take(lines, b"index ")? {
        Some(value) => Some(parse_index(value, lines.number()).map_err(|kind| lines.error(kind))?),
        None => None,
    };

    // The headers end here: the section ends, or its content starts.
    let content = match lines.peek() {
        None => Content::Empty,
        Some(line) if line.starts_with(DIFF_GIT) => Content::Empty,
        Some(line) if line.starts_with(b"--- ") => Content::Text,
        Some(BINARY_PATCH) => Content::Binary,
        Some(line) => return Err(lines.error_next(unexpected(line))),
    };
    if content != Content::Empty && index.is_none() {
        return Err(PatchError {
            line: diff_line,
            kind: PatchErrorKind::MissingIndex,
        });
    }

    let (old_mode, new_mode) = side_modes(modes, index.as_ref(), diff_line)?;
    if let Some(index) = &index {
        let zero = |id: &str| id.bytes().all(|byte| byte == b'0');
        let fits = index.ids.old != index.ids.new
            && zero(&index.ids.old) == old_mode.is_none()
            && zero(&index.ids.new) == new_mode.is_none();
        if !fits {
            return Err(PatchError {
                line: index.line,
                kind: PatchErrorKind::BadIndex,
            });
        }
    }
    let (old_path, new_path) = resolve_names(names, moved.as_ref()).map_err(|kind| PatchError {
        line: diff_line,
        kind,
    })?;
    let kind = match (&moved, old_mode, new_mode) {
        (Some(moved), _, _) => moved.kind,
        (None, None, _) => ChangeKind::Added,
        (None, _, None) => ChangeKind::Deleted,
        (None, Some(_), Some(_)) => ChangeKind::Modified,
    };
    // Git writes the content of every change of content, but of an empty file created or deleted.
    if let Some(index) = &index
        && content == Content::Empty
        && old_mode.is_some()
        && new_mode.is_some()
    {
        return Err(PatchError {
            line: index.line,
            kind: PatchErrorKind::MissingContent,
        });
    }
    let old = old_mode.map(|mode| FileSide {
        path: old_path,
        mode,
    });
    let new = new_mode.map(|mode| FileSide {
        path: new_path,
        mode,
    });

    let start = lines.offset();
    match content {
        Content::Empty => {}
        Content::Text => parse_text(lines, old.as_ref(), new.as_ref())?,
        Content::Binary => parse_binary(lines)?,
    }
    let change = FileChange {
        kind,
        old,
        new,
        index: index.map(|index| index.ids),
        content,
    };
    Ok((change, start..lines.offset()))
}

/// Parses `old mode` and `new mode`, `new file mode` or `deleted file mode`, if any.
fn parse_modes(lines: &mut Lines<'_>) -> Result<Modes, PatchError> {
    if let Some(value) = take(lines, b"old mode ")? {
        let old = mode_at(value, lines)?;
        let value = expect(lines, b"new mode ", "new mode")?;
        let new = mode_at(value, lines)?;
        if old == new {
            return Err(lines.error(PatchErrorKind::ConflictingModes));
        }
        return Ok(Modes::Changed(old, new));
    }
    if let Some(value) = take(lines, b"new file mode ")? {
        return Ok(Modes::Added(mode_at(value, lines)?));
    }
    if let Some(value) = take(lines, b"deleted file mode ")? {
        return Ok(Modes::Deleted(mode_at(value, lines)?));
    }
    Ok(Modes::Unchanged)
}

/// Parses the mode `value` of the last line consumed.
fn mode_at(value: &[u8], lines: &Lines<'_>) -> Result<FileMode, PatchError> {
    parse_mode(value).map_err(|kind| lines.error(kind))
}

/// Parses `rename from` and `rename to`, or `copy from` and `copy to`, after `similarity index`.
fn parse_move(lines: &mut Lines<'_>, similarity: u8) -> Result<Moved, PatchError> {
    let (kind, from, to_header, to_name) = if let Some(from) = take(lines, b"rename from ")? {
        let kind = ChangeKind::Renamed { similarity };
        (kind, from, b"rename to ".as_slice(), "rename to")
    } else if let Some(from) = take(lines, b"copy from ")? {
        let kind = ChangeKind::Copied { similarity };
        (kind, from, b"copy to ".as_slice(), "copy to")
    } else {
        return Err(lines.error_next(PatchErrorKind::Expected("rename from")));
    };
    let from = decode(from, "").map_err(|error| lines.error(error))?;
    let to = expect(lines, to_header, to_name)?;
    let to = decode(to, "").map_err(|error| lines.error(error))?;
    Ok(Moved { kind, from, to })
}

/// The modes of the old and the new side, from the mode headers and the `index` line.
fn side_modes(
    modes: Modes,
    index: Option<&IndexLine>,
    diff_line: usize,
) -> Result<(Option<FileMode>, Option<FileMode>), PatchError> {
    match (modes, index.and_then(|index| index.mode)) {
        (Modes::Added(mode), None) => Ok((None, Some(mode))),
        (Modes::Deleted(mode), None) => Ok((Some(mode), None)),
        (Modes::Changed(old, new), None) => Ok((Some(old), Some(new))),
        (Modes::Unchanged, Some(mode)) => Ok((Some(mode), Some(mode))),
        (Modes::Unchanged, None) => Err(PatchError {
            line: diff_line,
            kind: PatchErrorKind::MissingMode,
        }),
        (Modes::Added(_) | Modes::Deleted(_) | Modes::Changed(..), Some(_)) => Err(PatchError {
            line: index.map_or(diff_line, |index| index.line),
            kind: PatchErrorKind::ConflictingModes,
        }),
    }
}

/// Parses the `---` and `+++` lines and the hunks that follow them.
fn parse_text(
    lines: &mut Lines<'_>,
    old: Option<&FileSide>,
    new: Option<&FileSide>,
) -> Result<(), PatchError> {
    file_label(lines, b"--- ", "a/", old, "---")?;
    file_label(lines, b"+++ ", "b/", new, "+++")?;
    let mut hunks = 0_usize;
    loop {
        match lines.peek() {
            Some(line) if line.starts_with(b"@@ ") => {
                lines.consume();
                let (old, new) =
                    hunk_counts(line).ok_or_else(|| lines.error(PatchErrorKind::BadHunkHeader))?;
                parse_hunk(lines, old, new)?;
                hunks += 1;
            }
            _ if hunks == 0 => return Err(lines.error_next(PatchErrorKind::NoHunk)),
            None => return Ok(()),
            Some(line) if line.starts_with(DIFF_GIT) => return Ok(()),
            Some([b' ' | b'+' | b'-' | b'\\', ..]) => {
                return Err(lines.error_next(PatchErrorKind::HunkCounts));
            }
            Some(line) => return Err(lines.error_next(unexpected(line))),
        }
    }
}

/// Checks the `---` or `+++` line: `/dev/null` for a side that does not exist, or the path with
/// its prefix, quoted as Git quotes it, and a tab after it when it holds a space.
fn file_label(
    lines: &mut Lines<'_>,
    keyword: &[u8],
    prefix: &str,
    side: Option<&FileSide>,
    header: &'static str,
) -> Result<(), PatchError> {
    let value = expect(lines, keyword, header)?;
    let mut expected = Vec::with_capacity(value.len());
    match side {
        Some(side) => quote_two(
            &mut expected,
            prefix.as_bytes(),
            side.path.as_str().as_bytes(),
        ),
        None => expected.extend_from_slice(b"/dev/null"),
    }
    if expected.contains(&b' ') {
        expected.push(b'\t');
    }
    if value != expected.as_slice() {
        return Err(lines.error(PatchErrorKind::PathMismatch { header }));
    }
    Ok(())
}

/// Consumes the lines of one hunk, by the counts of its header: `old` lines before the change and
/// `new` lines after it.
fn parse_hunk(lines: &mut Lines<'_>, mut old: u64, mut new: u64) -> Result<(), PatchError> {
    // `\ No newline at end of file` may follow any line of content, not another marker.
    let mut after_content = false;
    while old > 0 || new > 0 {
        let line = lines
            .consume()
            .ok_or_else(|| lines.error(PatchErrorKind::HunkCounts))?;
        match line.first() {
            Some(b' ') if old > 0 && new > 0 => {
                old -= 1;
                new -= 1;
            }
            Some(b'-') if old > 0 => old -= 1,
            Some(b'+') if new > 0 => new -= 1,
            Some(b'\\') if after_content && line == NO_NEWLINE => {
                after_content = false;
                continue;
            }
            _ => return Err(lines.error(PatchErrorKind::HunkCounts)),
        }
        after_content = true;
    }
    if after_content && lines.peek() == Some(NO_NEWLINE) {
        lines.consume();
    }
    Ok(())
}

/// Parses a `GIT binary patch`: two blocks, the change and its reverse, each a `literal` or a
/// `delta` line, lines of base85 data, and an empty line.
fn parse_binary(lines: &mut Lines<'_>) -> Result<(), PatchError> {
    lines.consume();
    for _ in 0..2 {
        let header = lines
            .consume()
            .ok_or_else(|| lines.error(PatchErrorKind::BadBinary))?;
        let size = header
            .strip_prefix(b"literal ")
            .or_else(|| header.strip_prefix(b"delta "));
        if size.and_then(decimal).is_none() {
            return Err(lines.error(PatchErrorKind::BadBinary));
        }
        let mut data = 0_usize;
        loop {
            let line = lines
                .consume()
                .ok_or_else(|| lines.error(PatchErrorKind::BadBinary))?;
            if line.is_empty() {
                break;
            }
            if !is_base85_line(line) {
                return Err(lines.error(PatchErrorKind::BadBinary));
            }
            data += 1;
        }
        if data == 0 {
            return Err(lines.error(PatchErrorKind::BadBinary));
        }
    }
    match lines.peek() {
        None => Ok(()),
        Some(line) if line.starts_with(DIFF_GIT) => Ok(()),
        Some(line) => Err(lines.error_next(unexpected(line))),
    }
}

/// Whether `line` is a line of base85 data, as `emit_binary_diff_body` of `diff.c` writes it: a
/// length from `A` (1 byte) to `Z` (26) and from `a` (27) to `z` (52), then five characters of
/// the alphabet of `base85.c` for each group of up to four bytes.
fn is_base85_line(line: &[u8]) -> bool {
    let Some((&length, data)) = line.split_first() else {
        return false;
    };
    let bytes = match length {
        b'A'..=b'Z' => usize::from(length - b'A') + 1,
        b'a'..=b'z' => usize::from(length - b'a') + 27,
        _ => return false,
    };
    data.len() == bytes.div_ceil(4) * 5 && data.iter().all(|byte| is_base85(*byte))
}

/// Whether `byte` is in the alphabet of `base85.c`.
const fn is_base85(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
            | b'!'
            | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b'-'
            | b';'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'@'
            | b'^'
            | b'_'
            | b'`'
            | b'{'
            | b'|'
            | b'}'
            | b'~'
    )
}

/// Consumes the next line when it starts with `keyword`, and returns what follows it.
fn take<'a>(lines: &mut Lines<'a>, keyword: &[u8]) -> Result<Option<&'a [u8]>, PatchError> {
    let Some(line) = lines.peek() else {
        return Ok(None);
    };
    let Some(value) = line.strip_prefix(keyword) else {
        return Ok(None);
    };
    lines.consume();
    if line.contains(&0) {
        return Err(lines.error(PatchErrorKind::NulByte));
    }
    Ok(Some(value))
}

/// Consumes the next line, which must start with `keyword`, and returns what follows it.
fn expect<'a>(
    lines: &mut Lines<'a>,
    keyword: &[u8],
    header: &'static str,
) -> Result<&'a [u8], PatchError> {
    take(lines, keyword)?.ok_or_else(|| lines.error_next(PatchErrorKind::Expected(header)))
}

/// Why `line` is not accepted where it stands.
fn unexpected(line: &[u8]) -> PatchErrorKind {
    if line.contains(&0) {
        return PatchErrorKind::NulByte;
    }
    if let Some(header) = UNSUPPORTED
        .iter()
        .find(|header| line.starts_with(header.as_bytes()))
    {
        return PatchErrorKind::Unsupported(header.trim_end());
    }
    match HEADERS
        .iter()
        .find(|header| line.starts_with(header.as_bytes()))
    {
        Some(header) => PatchErrorKind::OutOfPlace(header.trim_end()),
        None => PatchErrorKind::Unrecognized,
    }
}

/// Parses a mode: six octal digits, one of the modes of a file in a Git tree.
fn parse_mode(text: &[u8]) -> Result<FileMode, PatchErrorKind> {
    if text.len() != 6 || !text.iter().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err(PatchErrorKind::BadMode);
    }
    let value = text
        .iter()
        .fold(0_u32, |value, byte| value * 8 + u32::from(byte - b'0'));
    match value {
        0o100_644 => Ok(FileMode::Regular),
        0o100_755 => Ok(FileMode::Executable),
        0o120_000 => Ok(FileMode::Symlink),
        0o160_000 => Ok(FileMode::Gitlink),
        other => Err(PatchErrorKind::UnknownMode(other)),
    }
}

/// Parses the value of `similarity index`: a percentage from 0 to 100.
fn parse_similarity(text: &[u8]) -> Result<u8, PatchErrorKind> {
    text.strip_suffix(b"%")
        .and_then(decimal)
        .filter(|value| *value <= 100)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or(PatchErrorKind::BadSimilarity)
}

/// Parses the value of the `index` line: `<old>..<new>`, then ` <mode>` when the mode does not
/// change. With `--full-index`, each object name is in full: 40 hexadecimal digits for SHA-1, 64
/// for SHA-256.
fn parse_index(text: &[u8], line: usize) -> Result<IndexLine, PatchErrorKind> {
    let (ids, mode) = match text.iter().position(|byte| *byte == b' ') {
        Some(space) => (
            text.get(..space).unwrap_or_default(),
            Some(parse_mode(text.get(space + 1..).unwrap_or_default())?),
        ),
        None => (text, None),
    };
    let dots = ids
        .windows(2)
        .position(|pair| pair == b"..")
        .ok_or(PatchErrorKind::BadIndex)?;
    let old = ids.get(..dots).unwrap_or_default();
    let new = ids.get(dots + 2..).unwrap_or_default();
    if old.len() != new.len() || !is_object_name(old) || !is_object_name(new) {
        return Err(PatchErrorKind::BadIndex);
    }
    let text = |id: &[u8]| {
        core::str::from_utf8(id)
            .map(String::from)
            .map_err(|_| PatchErrorKind::BadIndex)
    };
    Ok(IndexLine {
        ids: BlobIds {
            old: text(old)?,
            new: text(new)?,
        },
        mode,
        line,
    })
}

/// Whether `id` is a full object name: 40 or 64 lowercase hexadecimal digits.
fn is_object_name(id: &[u8]) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The counts of the lines before and after the change, from a hunk header: `@@ -a,b +c,d @@`,
/// where a count of one may be left out, and any text may follow after a space.
fn hunk_counts(line: &[u8]) -> Option<(u64, u64)> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (old, rest) = hunk_range(rest)?;
    let rest = rest.strip_prefix(b" +")?;
    let (new, rest) = hunk_range(rest)?;
    let heading = rest.strip_prefix(b" @@")?;
    if !(heading.is_empty() || heading.starts_with(b" ")) || (old == 0 && new == 0) {
        return None;
    }
    Some((old, new))
}

/// Parses `start` or `start,count` at the start of `text`, and returns the count and the rest.
fn hunk_range(text: &[u8]) -> Option<(u64, &[u8])> {
    let (start, rest) = split_digits(text);
    decimal(start)?;
    match rest.strip_prefix(b",") {
        Some(rest) => {
            let (count, rest) = split_digits(rest);
            Some((decimal(count)?, rest))
        }
        None => Some((1, rest)),
    }
}

/// Splits `text` at its first byte that is not an ASCII digit.
fn split_digits(text: &[u8]) -> (&[u8], &[u8]) {
    let end = text
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(text.len());
    text.split_at(end)
}

/// A decimal number as Git writes it: ASCII digits, with no sign and no leading zero.
fn decimal(text: &[u8]) -> Option<u64> {
    if text.is_empty() || (text.len() > 1 && text.first() == Some(&b'0')) {
        return None;
    }
    text.iter().try_fold(0_u64, |value, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
    })
}

/// Decodes the path `token`, written after `prefix`, quoted or bare.
///
/// The path must be written exactly as Git writes it: decoded and quoted again, it gives `token`
/// back, byte for byte. It must be valid UTF-8, hold no NUL, and be normalized.
fn decode(token: &[u8], prefix: &'static str) -> Result<RepoPath, PatchErrorKind> {
    let unquoted;
    let raw = if token.first() == Some(&b'"') {
        let (name, rest) = unquote(token).ok_or(PatchErrorKind::BadQuoting)?;
        if !rest.is_empty() {
            return Err(PatchErrorKind::BadQuoting);
        }
        unquoted = name;
        unquoted.as_slice()
    } else {
        token
    };
    let name = raw
        .strip_prefix(prefix.as_bytes())
        .ok_or(PatchErrorKind::WrongPrefix(prefix))?;
    if name.contains(&0) {
        return Err(PatchErrorKind::NulByte);
    }
    let text = core::str::from_utf8(name).map_err(|_| PatchErrorKind::NonUtf8Path)?;
    let mut canonical = Vec::with_capacity(token.len());
    quote_two(&mut canonical, prefix.as_bytes(), name);
    if canonical != token {
        return Err(PatchErrorKind::NonCanonicalPath);
    }
    let path = RepoPath::new(text).map_err(PatchErrorKind::InvalidPath)?;
    if path.as_str() != text {
        return Err(PatchErrorKind::NotNormalized { path: text.into() });
    }
    Ok(path)
}

/// The old and the new path of the `diff --git` line, `names`.
///
/// With a rename or a copy, its headers name both paths, and the line must name the same ones.
/// Without, both paths are equal, which `--no-renames` ensures: a quoted path ends at its closing
/// quote, and two bare ones of equal length split the line in its middle, even when they hold
/// spaces. A line that does not split this way is refused.
fn resolve_names(
    names: &[u8],
    moved: Option<&Moved>,
) -> Result<(RepoPath, RepoPath), PatchErrorKind> {
    if let Some(moved) = moved {
        let mut expected = Vec::with_capacity(names.len());
        quote_two(&mut expected, b"a/", moved.from.as_str().as_bytes());
        expected.push(b' ');
        quote_two(&mut expected, b"b/", moved.to.as_str().as_bytes());
        if expected != names {
            return Err(PatchErrorKind::PathMismatch {
                header: "diff --git",
            });
        }
        return Ok((moved.from.clone(), moved.to.clone()));
    }
    let split = if names.first() == Some(&b'"') {
        let (_, rest) = unquote(names).ok_or(PatchErrorKind::BadQuoting)?;
        names.len() - rest.len()
    } else if names.len() >= 5 && names.len() % 2 == 1 {
        // `a/P b/P` holds 2 × |P| + 5 bytes.
        names.len() / 2
    } else {
        return Err(PatchErrorKind::AmbiguousPaths);
    };
    let (old, rest) = names.split_at(split);
    let new = rest
        .strip_prefix(b" ")
        .ok_or(PatchErrorKind::AmbiguousPaths)?;
    let old = decode(old, "a/")?;
    let new = decode(new, "b/")?;
    if old != new {
        return Err(PatchErrorKind::PathMismatch {
            header: "diff --git",
        });
    }
    Ok((old, new))
}

/// Whether `before` and `after` are the deletion and the creation by which Git shows a change of
/// type of one path: `run_diff` of `diff.c` splits it in two sections.
fn is_type_change(before: &FileChange, after: &FileChange) -> bool {
    match (&before.old, &before.new, &after.old, &after.new) {
        (Some(gone), None, None, Some(added)) => {
            gone.path == added.path && !gone.mode.same_type(added.mode)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{FileMode, PatchErrorKind, decimal, hunk_counts, is_base85_line, parse_mode};

    #[test]
    fn reads_the_modes_of_a_tree() {
        for file_mode in [
            FileMode::Regular,
            FileMode::Executable,
            FileMode::Symlink,
            FileMode::Gitlink,
        ] {
            let text = file_mode.to_string();
            assert_eq!(parse_mode(text.as_bytes()), Ok(file_mode), "mode {text}");
        }
        assert_eq!(
            parse_mode(b"040000"),
            Err(PatchErrorKind::UnknownMode(0o40_000))
        );
        assert_eq!(
            parse_mode(b"100664"),
            Err(PatchErrorKind::UnknownMode(0o100_664))
        );
        assert_eq!(parse_mode(b"10644"), Err(PatchErrorKind::BadMode));
        assert_eq!(parse_mode(b"100648"), Err(PatchErrorKind::BadMode));
    }

    #[test]
    fn reads_hunk_headers_as_xdiff_writes_them() {
        assert_eq!(hunk_counts(b"@@ -1,3 +1,4 @@"), Some((3, 4)));
        assert_eq!(hunk_counts(b"@@ -1 +1 @@ fn main() {"), Some((1, 1)));
        assert_eq!(hunk_counts(b"@@ -0,0 +1,2 @@"), Some((0, 2)));
        assert_eq!(hunk_counts(b"@@ -0,0 +0,0 @@"), None);
        assert_eq!(hunk_counts(b"@@ -1,3 +1,4 @@x"), None);
        assert_eq!(hunk_counts(b"@@ -01,3 +1,4 @@"), None);
        assert_eq!(hunk_counts(b"@@ -1,3 +1,4"), None);
    }

    #[test]
    fn reads_decimal_numbers_without_overflow() {
        assert_eq!(decimal(b"0"), Some(0));
        assert_eq!(decimal(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(decimal(b"18446744073709551616"), None);
        assert_eq!(decimal(b"+1"), None);
        assert_eq!(decimal(b""), None);
    }

    #[test]
    fn checks_the_length_of_base85_lines() {
        assert!(is_base85_line(b"A00000"), "one byte takes five characters");
        assert!(
            is_base85_line(b"E0000000000"),
            "five bytes take ten characters"
        );
        assert!(
            !is_base85_line(b"E00000"),
            "five bytes take ten characters, not five"
        );
        assert!(!is_base85_line(b"A0000\""), "`\"` is not in the alphabet");
    }

    #[test]
    fn each_section_knows_where_its_content_lies_in_the_patch() {
        let text = "diff --git a/a.txt b/a.txt\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n";
        let mode = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n";
        let binary = "diff --git a/b.bin b/b.bin\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..3333333333333333333333333333333333333333\nGIT binary patch\nliteral 1\nIcmZpX000310RR91\n\nliteral 0\nHcmV?d00001\n\n";
        let patch = format!("{text}{mode}{binary}");

        let sections = super::parse_sections(patch.as_bytes()).expect("should parse");

        let content: Vec<&str> = sections
            .iter()
            .map(|section| &patch[section.content.clone()])
            .collect();
        assert_eq!(
            content,
            [
                "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n",
                "",
                "GIT binary patch\nliteral 1\nIcmZpX000310RR91\n\nliteral 0\nHcmV?d00001\n\n",
            ]
        );
        assert_eq!(
            super::parse_patch(patch.as_bytes()).expect("should parse"),
            sections
                .into_iter()
                .map(|section| section.change)
                .collect::<Vec<_>>()
        );
    }
}
