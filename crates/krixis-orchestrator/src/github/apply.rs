// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The files of the commit of a run, applied in the control plane from the patch that the final
//! diff gate read (issue #7).
//!
//! The sandbox is untrusted, and so is its patch: a process of the sandbox can change the Git
//! directory of the agent, so the `index` line of a patch need not match its hunks. Reading each
//! file back from the sandbox and checking its blob id against the `index` line would bind the
//! commit to that line, not to the hunks that the secret scan, the Critic and the pull request
//! review gate read. So the control plane applies the patch itself, to the old files of the base
//! commit that GitHub holds:
//!
//! - the sections are the ones that the parser of the final diff gate delimited
//!   ([`krixis_policy::parse_sections`]): the gate and the commit read the same bytes;
//! - a text change applies its hunks to the old file, line by line, each context and removed line
//!   checked byte for byte, with no fuzz and no offset;
//! - a binary change decodes its first block, the change and not its reverse: base85 as
//!   `base85.c` of Git writes it, then zlib, then a literal or a Git delta against the old file;
//! - the result must have the blob id that the `index` line names: the SHA-1 of `blob <size>`, a
//!   NUL byte and the content. Any mismatch fails the push, so a wrong reading of the patch can
//!   stop a run, never commit something else.
//!
//! What the final diff gate refuses, this module refuses again: symbolic links and gitlinks, and a
//! rename or a copy, which `git diff --no-renames` never writes.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use krixis_policy::{ChangeKind, Content, FileMode, PatchSection, parse_sections};
use sha1::{Digest as _, Sha1};

/// The object name of a side that does not exist.
const ZERO_ID: &str = "0000000000000000000000000000000000000000";

/// The alphabet of base85, as `base85.c` of Git writes it.
const BASE85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// Why the control plane cannot build the files of the commit from the patch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ApplyError(pub String);

/// One side of a file of the commit: its mode, and its blob id when the patch names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    /// The mode: `100644` or `100755`.
    pub mode: FileMode,
    /// The full blob id of the `index` line. `None` when only the mode changes: Git writes no
    /// `index` line then, and the blob stays the one of the base.
    pub blob: Option<String>,
}

/// One file of the patch, as the commit changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    /// The path, relative to the root of the repository.
    pub path: String,
    /// The file in the base commit, unless the patch creates it.
    pub old: Option<Side>,
    /// The file in the commit, unless the patch deletes it.
    pub new: Option<Side>,
    content: Content,
    range: Range<usize>,
}

impl PlannedFile {
    /// Whether the new content is computed from the old one: a text change, or a binary delta.
    #[must_use]
    pub fn needs_old_content(&self, patch: &[u8]) -> bool {
        let changes_content =
            self.new.as_ref().is_some_and(|side| side.blob.is_some()) && self.old.is_some();
        changes_content
            && match self.content {
                Content::Text => true,
                Content::Binary => binary_block(&patch[self.range.clone()])
                    .is_ok_and(|block| block.kind == BlockKind::Delta),
                Content::Empty => false,
            }
    }
}

/// The files of the commit, one per path, in the order of the patch.
///
/// # Errors
///
/// Returns an [`ApplyError`] when the patch does not parse, is empty, or holds what the final
/// diff gate refuses: a rename, a copy, a symbolic link, a gitlink, or a path in two sections.
pub fn plan(patch: &[u8]) -> Result<Vec<PlannedFile>, ApplyError> {
    let sections =
        parse_sections(patch).map_err(|error| ApplyError(format!("the patch: {error}")))?;
    if sections.is_empty() {
        return Err(ApplyError("the patch is empty".to_owned()));
    }
    let mut files: Vec<PlannedFile> = Vec::with_capacity(sections.len());
    for section in sections {
        let file = planned(section)?;
        if files.iter().any(|other| other.path == file.path) {
            return Err(ApplyError(format!(
                "{}: the patch changes the path twice",
                file.path
            )));
        }
        files.push(file);
    }
    Ok(files)
}

/// The planned file of one section.
fn planned(section: PatchSection) -> Result<PlannedFile, ApplyError> {
    let PatchSection { change, content } = section;
    if matches!(
        change.kind,
        ChangeKind::Renamed { .. } | ChangeKind::Copied { .. }
    ) {
        return Err(ApplyError(
            "the patch holds a rename or a copy, which `git diff --no-renames` never writes"
                .to_owned(),
        ));
    }
    let path = change
        .new
        .as_ref()
        .or(change.old.as_ref())
        .map(|side| side.path.as_str().to_owned())
        .ok_or_else(|| ApplyError("a section of the patch has no path".to_owned()))?;
    for side in change.sides() {
        if !matches!(side.mode, FileMode::Regular | FileMode::Executable) {
            return Err(ApplyError(format!(
                "{path}: the mode {} is not a regular file",
                side.mode
            )));
        }
    }
    let blob = |id: Option<&String>| id.filter(|id| id.as_str() != ZERO_ID).cloned();
    let old = change.old.as_ref().map(|side| Side {
        mode: side.mode,
        blob: blob(change.index.as_ref().map(|index| &index.old)),
    });
    let new = change.new.as_ref().map(|side| Side {
        mode: side.mode,
        blob: blob(change.index.as_ref().map(|index| &index.new)),
    });
    Ok(PlannedFile {
        path,
        old,
        new,
        content: change.content,
        range: content,
    })
}

/// The new content of `file`, from the patch and its `old` content when it needs one, checked
/// against the blob id of the `index` line. At most `max` bytes.
///
/// # Errors
///
/// Returns an [`ApplyError`] when the file is deleted or keeps its content, the old content is
/// missing, a hunk does not apply, the binary data does not decode, the content passes `max`
/// bytes, or its blob id is not the one of the patch.
pub fn new_content(
    patch: &[u8],
    file: &PlannedFile,
    old: Option<&[u8]>,
    max: usize,
) -> Result<Vec<u8>, ApplyError> {
    let path = &file.path;
    let expected = file
        .new
        .as_ref()
        .and_then(|side| side.blob.as_deref())
        .ok_or_else(|| ApplyError(format!("{path}: the patch changes no content")))?;
    let needs_old = file.needs_old_content(patch);
    let old = match (needs_old, old) {
        (true, None) => {
            return Err(ApplyError(format!("{path}: the old content is missing")));
        }
        (true, Some(old)) => old,
        (false, _) => &[],
    };
    let body = &patch[file.range.clone()];
    let content = match file.content {
        Content::Empty => Vec::new(),
        Content::Text => {
            apply_text(old, body).map_err(|reason| ApplyError(format!("{path}: {reason}")))?
        }
        Content::Binary => apply_binary(old, body, max)
            .map_err(|reason| ApplyError(format!("{path}: {reason}")))?,
    };
    if content.len() > max {
        return Err(ApplyError(format!(
            "{path}: the new content is larger than {max} bytes"
        )));
    }
    let id = blob_id(&content);
    if id != expected {
        return Err(ApplyError(format!(
            "{path}: the content that the patch gives has the blob id {id}, not {expected} as its \
             index line says"
        )));
    }
    Ok(content)
}

/// The Git blob id of `content`: the SHA-1 of `blob <size>`, a NUL byte and the content, in
/// lowercase hexadecimal.
#[must_use]
pub fn blob_id(content: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()).as_bytes());
    hasher.update(content);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Applies the hunks of `body`, the `---` and `+++` lines first, to `old`.
fn apply_text(old: &[u8], body: &[u8]) -> Result<Vec<u8>, String> {
    let old_lines: Vec<&[u8]> = old.split_inclusive(|byte| *byte == b'\n').collect();
    let mut lines = body.split_inclusive(|byte| *byte == b'\n').peekable();
    for label in [b"--- ".as_slice(), b"+++ ".as_slice()] {
        if !lines.next().is_some_and(|line| line.starts_with(label)) {
            return Err("the text change has no `---` and `+++` lines".to_owned());
        }
    }
    let mut out = Vec::with_capacity(old.len());
    let mut cursor = 0_usize;
    while let Some(header) = lines.next() {
        let (old_start, old_count, new_count) =
            hunk_header(header).ok_or_else(|| "a hunk header does not parse".to_owned())?;
        // An empty old range starts after line `old_start`; any other at line `old_start`.
        let start = if old_count == 0 {
            old_start
        } else {
            old_start
                .checked_sub(1)
                .ok_or_else(|| "a hunk starts at line 0".to_owned())?
        };
        if start < cursor || start > old_lines.len() {
            return Err(format!(
                "a hunk starts at line {old_start}, outside the old file"
            ));
        }
        for line in &old_lines[cursor..start] {
            out.extend_from_slice(line);
        }
        cursor = start;
        let (mut old_left, mut new_left) = (old_count, new_count);
        while old_left > 0 || new_left > 0 {
            let line = lines
                .next()
                .ok_or_else(|| "a hunk ends before its counts".to_owned())?;
            let no_newline = lines.peek().is_some_and(|next| next.starts_with(b"\\"));
            if no_newline {
                lines.next();
            }
            let (&tag, text) = line
                .split_first()
                .ok_or_else(|| "a hunk holds an empty line".to_owned())?;
            let text = if no_newline {
                text.strip_suffix(b"\n").unwrap_or(text)
            } else {
                text
            };
            match tag {
                b' ' | b'-' => {
                    let found = old_lines.get(cursor).copied();
                    if found != Some(text) {
                        return Err(format!(
                            "line {} of the old file is not the one that the hunk names",
                            cursor + 1
                        ));
                    }
                    cursor += 1;
                    old_left = old_left
                        .checked_sub(1)
                        .ok_or_else(|| "a hunk passes its old count".to_owned())?;
                    if tag == b' ' {
                        out.extend_from_slice(text);
                        new_left = new_left
                            .checked_sub(1)
                            .ok_or_else(|| "a hunk passes its new count".to_owned())?;
                    }
                }
                b'+' => {
                    out.extend_from_slice(text);
                    new_left = new_left
                        .checked_sub(1)
                        .ok_or_else(|| "a hunk passes its new count".to_owned())?;
                }
                _ => {
                    return Err(
                        "a hunk holds a line that is not context, added or removed".to_owned()
                    );
                }
            }
        }
    }
    for line in &old_lines[cursor..] {
        out.extend_from_slice(line);
    }
    Ok(out)
}

/// The old start, the old count and the new count of `@@ -a[,b] +c[,d] @@`.
fn hunk_header(line: &[u8]) -> Option<(usize, usize, usize)> {
    let line = core::str::from_utf8(line).ok()?;
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let range = |value: &str| -> Option<(usize, usize)> {
        match value.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((value.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = range(old)?;
    let (_, new_count) = range(new)?;
    Some((old_start, old_count, new_count))
}

/// Whether a block of a binary patch is the whole content or a delta against the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Literal,
    Delta,
}

/// The first block of a `GIT binary patch`: its kind, the size of its inflated data, and its
/// base85 lines.
struct Block<'a> {
    kind: BlockKind,
    size: usize,
    lines: Vec<&'a [u8]>,
}

/// Reads the first block of `body`, which starts with the `GIT binary patch` line.
fn binary_block(body: &[u8]) -> Result<Block<'_>, String> {
    let mut lines = body.split(|byte| *byte == b'\n');
    if lines.next() != Some(b"GIT binary patch".as_slice()) {
        return Err("the binary change has no `GIT binary patch` line".to_owned());
    }
    let header = lines
        .next()
        .ok_or_else(|| "the binary change has no block".to_owned())?;
    let (kind, size) = if let Some(size) = header.strip_prefix(b"literal ") {
        (BlockKind::Literal, size)
    } else if let Some(size) = header.strip_prefix(b"delta ") {
        (BlockKind::Delta, size)
    } else {
        return Err("a binary block is neither `literal` nor `delta`".to_owned());
    };
    let size = core::str::from_utf8(size)
        .ok()
        .and_then(|size| size.parse().ok())
        .ok_or_else(|| "the size of a binary block does not parse".to_owned())?;
    let lines = lines.take_while(|line| !line.is_empty()).collect();
    Ok(Block { kind, size, lines })
}

/// Applies the first block of the binary change `body` to `old`.
fn apply_binary(old: &[u8], body: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let block = binary_block(body)?;
    if block.size > max {
        return Err(format!("a binary block is larger than {max} bytes"));
    }
    let mut deflated = Vec::new();
    for line in &block.lines {
        decode_base85_line(line, &mut deflated)?;
    }
    let data = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&deflated, block.size)
        .map_err(|_| "the data of a binary block does not inflate to its size".to_owned())?;
    if data.len() != block.size {
        return Err("the data of a binary block does not inflate to its size".to_owned());
    }
    match block.kind {
        BlockKind::Literal => Ok(data),
        BlockKind::Delta => apply_delta(old, &data, max),
    }
}

/// Decodes one line of base85 data, as `emit_binary_diff_body` of `diff.c` writes it: its length
/// as a letter, `A` for 1 byte to `z` for 52, then 5 characters for each group of up to 4 bytes.
fn decode_base85_line(line: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    let (&length, data) = line
        .split_first()
        .ok_or_else(|| "an empty line of base85 data".to_owned())?;
    let length = match length {
        b'A'..=b'Z' => usize::from(length - b'A') + 1,
        b'a'..=b'z' => usize::from(length - b'a') + 27,
        _ => return Err("a line of base85 data has no length".to_owned()),
    };
    let groups = length.div_ceil(4);
    if data.len() != groups * 5 {
        return Err("a line of base85 data does not have the characters of its length".to_owned());
    }
    let mut bytes = Vec::with_capacity(groups * 4);
    for group in data.chunks(5) {
        let mut value: u64 = 0;
        for character in group {
            let digit = BASE85
                .iter()
                .position(|known| known == character)
                .ok_or_else(|| "a character is not base85".to_owned())?;
            value = value * 85 + u64::try_from(digit).unwrap_or(u64::MAX);
        }
        let value = u32::try_from(value).map_err(|_| "a group of base85 overflows".to_owned())?;
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    bytes.truncate(length);
    out.extend_from_slice(&bytes);
    Ok(())
}

/// Reads a size of a Git delta: 7 bits per byte, least significant first.
fn delta_size(data: &[u8], at: &mut usize) -> Result<usize, String> {
    let mut size: usize = 0;
    let mut shift = 0_u32;
    loop {
        let byte = *data
            .get(*at)
            .ok_or_else(|| "the delta ends in a size".to_owned())?;
        *at += 1;
        let bits = usize::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| "a size of the delta overflows".to_owned())?;
        size |= bits;
        if byte & 0x80 == 0 {
            return Ok(size);
        }
        shift += 7;
        if shift > 56 {
            return Err("a size of the delta overflows".to_owned());
        }
    }
}

/// Applies the Git delta `delta` to `old`, as `patch_delta` of `patch-delta.c` does.
fn apply_delta(old: &[u8], delta: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut at = 0;
    let source = delta_size(delta, &mut at)?;
    if source != old.len() {
        return Err("the delta is not against the old content".to_owned());
    }
    let target = delta_size(delta, &mut at)?;
    if target > max {
        return Err(format!("the delta gives more than {max} bytes"));
    }
    let mut out = Vec::with_capacity(target);
    while let Some(&command) = delta.get(at) {
        at += 1;
        if command & 0x80 != 0 {
            let mut offset: usize = 0;
            let mut size: usize = 0;
            for bit in 0..4 {
                if command & (1 << bit) != 0 {
                    let byte = *delta
                        .get(at)
                        .ok_or_else(|| "the delta ends in a copy".to_owned())?;
                    at += 1;
                    offset |= usize::from(byte) << (8 * bit);
                }
            }
            for bit in 0..3 {
                if command & (0x10 << bit) != 0 {
                    let byte = *delta
                        .get(at)
                        .ok_or_else(|| "the delta ends in a copy".to_owned())?;
                    at += 1;
                    size |= usize::from(byte) << (8 * bit);
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let end = offset
                .checked_add(size)
                .filter(|end| *end <= old.len())
                .ok_or_else(|| "a copy of the delta leaves the old content".to_owned())?;
            if out.len() + size > target {
                return Err("the delta gives more than its size".to_owned());
            }
            out.extend_from_slice(&old[offset..end]);
        } else if command != 0 {
            let size = usize::from(command);
            let end = at + size;
            let data = delta
                .get(at..end)
                .ok_or_else(|| "the delta ends in an insert".to_owned())?;
            if out.len() + size > target {
                return Err("the delta gives more than its size".to_owned());
            }
            out.extend_from_slice(data);
            at = end;
        } else {
            return Err("the delta holds a command 0".to_owned());
        }
    }
    if out.len() != target {
        return Err("the delta gives less than its size".to_owned());
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::borrow::ToOwned;
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::Command;

    use krixis_policy::FileMode;
    use similar_asserts::assert_eq;

    use super::{ApplyError, blob_id, new_content, plan};

    /// A file of a test repository: its path, its content, and whether it is executable.
    pub(crate) type TestFile<'a> = (&'a str, &'a [u8], bool);

    /// Runs Git in `dir`, as the agent runs it: no system or global configuration, no
    /// conversion of line ends.
    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn write_files(dir: &Path, files: &[TestFile<'_>]) {
        for (path, content, executable) in files {
            let target = dir.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("should create the directory");
            }
            fs::write(&target, content).expect("should write the file");
            let mode = if *executable { 0o755 } else { 0o644 };
            fs::set_permissions(&target, fs::Permissions::from_mode(mode))
                .expect("should set the mode");
        }
    }

    /// The patch from `before` to `after`, as the agent computes it: `git diff --cached --binary
    /// --full-index --no-renames` against the tree of `before`.
    pub(crate) fn git_patch(before: &[TestFile<'_>], after: &[TestFile<'_>]) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("should create a repository");
        git(dir.path(), &["init", "--quiet"]);
        write_files(dir.path(), before);
        git(dir.path(), &["add", "--all"]);
        let tree = String::from_utf8(git(dir.path(), &["write-tree"]))
            .expect("a tree id")
            .trim()
            .to_owned();
        for entry in fs::read_dir(dir.path()).expect("should list") {
            let path = entry.expect("should list").path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                fs::remove_dir_all(&path).expect("should remove");
            } else {
                fs::remove_file(&path).expect("should remove");
            }
        }
        write_files(dir.path(), after);
        git(dir.path(), &["add", "--all"]);
        git(
            dir.path(),
            &[
                "diff",
                "--cached",
                "--binary",
                "--full-index",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                &tree,
                "--",
            ],
        )
    }

    /// Applies `patch` to `before`, file by file, and returns the files after it.
    fn apply(
        patch: &[u8],
        before: &[TestFile<'_>],
    ) -> Result<BTreeMap<String, (Vec<u8>, FileMode)>, ApplyError> {
        let mut files: BTreeMap<String, (Vec<u8>, FileMode)> = before
            .iter()
            .map(|(path, content, executable)| {
                let mode = if *executable {
                    FileMode::Executable
                } else {
                    FileMode::Regular
                };
                ((*path).to_owned(), (content.to_vec(), mode))
            })
            .collect();
        for file in plan(patch)? {
            let old = files.get(&file.path).map(|(content, _)| content.clone());
            if let Some(side) = &file.old {
                let (_, mode) = files.get(&file.path).expect("the old file exists");
                assert_eq!(*mode, side.mode, "{}: the old mode", file.path);
                if let Some(blob) = &side.blob {
                    let (content, _) = files.get(&file.path).expect("the old file exists");
                    assert_eq!(&blob_id(content), blob, "{}: the old blob", file.path);
                }
            }
            match &file.new {
                None => {
                    files.remove(&file.path);
                }
                Some(side) if side.blob.is_none() => {
                    let entry = files.get_mut(&file.path).expect("a mode change of a file");
                    entry.1 = side.mode;
                }
                Some(side) => {
                    let content = new_content(patch, &file, old.as_deref(), 1 << 20)?;
                    files.insert(file.path.clone(), (content, side.mode));
                }
            }
        }
        Ok(files)
    }

    fn expected(after: &[TestFile<'_>]) -> BTreeMap<String, (Vec<u8>, FileMode)> {
        after
            .iter()
            .map(|(path, content, executable)| {
                let mode = if *executable {
                    FileMode::Executable
                } else {
                    FileMode::Regular
                };
                ((*path).to_owned(), (content.to_vec(), mode))
            })
            .collect()
    }

    /// Bytes that do not compress, so that Git writes a delta for a small change.
    fn noise(size: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..size)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn the_blob_id_is_the_one_of_git() {
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn text_changes_new_deleted_and_executable_files_apply_as_git_wrote_them() {
        let lines: String = (1..=40).map(|line| format!("line {line}\n")).collect();
        let changed = lines
            .replace("line 3\n", "line three\n")
            .replace("line 30\n", "")
            .replace("line 40\n", "line 40\nline 41\n");
        let before: [TestFile<'_>; 5] = [
            ("src/lib.rs", lines.as_bytes(), false),
            ("gone.txt", b"bye\n", false),
            ("run.sh", b"#!/bin/sh\necho hi\n", false),
            ("eol.txt", b"no newline", false),
            ("crlf.txt", b"a\r\nb\r\n", false),
        ];
        let after: [TestFile<'_>; 6] = [
            ("src/lib.rs", changed.as_bytes(), false),
            ("run.sh", b"#!/bin/sh\necho hi\n", true),
            ("eol.txt", b"no newline\nnow one\n", false),
            ("crlf.txt", b"a\r\nB\r\n", false),
            ("new/empty.txt", b"", false),
            ("new/tool", b"#!/bin/sh\n", true),
        ];

        let patch = git_patch(&before, &after);
        let files = apply(&patch, &before).expect("should apply");

        assert_eq!(files, expected(&after));
    }

    #[test]
    fn binary_literals_and_deltas_apply_as_git_wrote_them() {
        let old = noise(8_192, 7);
        let mut changed = old.clone();
        changed[4_000] ^= 0xff;
        changed.extend_from_slice(b"tail");
        let before: [TestFile<'_>; 2] = [
            ("logo.png", &old, false),
            ("data.bin", &[0, 1, 2, 255], false),
        ];
        let after: [TestFile<'_>; 3] = [
            ("logo.png", &changed, false),
            ("data.bin", &[9, 0, 1, 2, 255, 0], false),
            ("new.bin", &[0, 159, 146, 150, 255], false),
        ];

        let patch = git_patch(&before, &after);
        let text = String::from_utf8_lossy(&patch);
        let files = apply(&patch, &before).expect("should apply");

        assert!(
            text.contains("\ndelta "),
            "git should write a delta: {text}"
        );
        assert!(text.contains("\nliteral "), "git should write a literal");
        assert_eq!(files, expected(&after));
    }

    #[test]
    fn an_old_file_that_is_not_the_one_of_the_patch_fails_the_blob_check() {
        let before: [TestFile<'_>; 1] = [("a.txt", b"one\ntwo\nthree\n", false)];
        let after: [TestFile<'_>; 1] = [("a.txt", b"one\n2\nthree\n", false)];
        let patch = git_patch(&before, &after);
        let file = plan(&patch).expect("should plan").remove(0);

        let other = new_content(&patch, &file, Some(b"zero\none\ntwo\nthree\n"), 1 << 20);
        let missing = new_content(&patch, &file, None, 1 << 20);
        let small = new_content(&patch, &file, Some(b"one\ntwo\nthree\n"), 4);

        assert!(other.is_err(), "{other:?}");
        assert!(missing.is_err(), "{missing:?}");
        assert!(
            small.is_err_and(|error| error.0.contains("larger than 4 bytes")),
            "the cap applies"
        );
    }

    #[test]
    fn hunks_that_do_not_match_their_index_line_are_refused() {
        // A forged patch: its hunk adds `evil`, its index line names the blob of `fine\n`.
        let patch = format!(
            "diff --git a/a.txt b/a.txt\nindex {}..{} 100644\n--- a/a.txt\n+++ b/a.txt\n\
             @@ -1 +1 @@\n-one\n+evil\n",
            blob_id(b"one\n"),
            blob_id(b"fine\n")
        );
        let file = plan(patch.as_bytes()).expect("should plan").remove(0);

        let result = new_content(patch.as_bytes(), &file, Some(b"one\n"), 1 << 20);

        assert!(
            result.is_err_and(|error| error.0.contains("not ")),
            "the hunk is what the commit holds, and it does not match"
        );
    }

    #[test]
    fn what_the_final_diff_gate_refuses_is_refused_again() {
        let symlink = format!(
            "diff --git a/link b/link\nnew file mode 120000\nindex {}..{}\n--- /dev/null\n\
             +++ b/link\n@@ -0,0 +1 @@\n+target\n\\ No newline at end of file\n",
            "0".repeat(40),
            blob_id(b"target")
        );
        let rename = "diff --git a/a.txt b/b.txt\nsimilarity index 100%\nrename from a.txt\nrename \
                      to b.txt\n";

        for patch in [symlink.as_str(), rename, ""] {
            assert!(plan(patch.as_bytes()).is_err(), "{patch:?}");
        }
    }
}
