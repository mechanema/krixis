// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The patch of the fix a human merged, as the sandbox agent writes it.
//!
//! A reference case keeps its fix as whole files under `fix/`, not as a patch: a patch has lines
//! of one space that the formatters of a repository strip. The harness starts the sandbox agent on
//! a copy of the base, records the baseline, writes each file of the fix, and asks the agent for
//! its patch: the same `git diff` as the patch of a run, which the final diff gate then reads.
//!
//! A fix that deletes a file, or changes a mode, cannot be written this way: the agent has no
//! call for it.

use std::fs;
use std::path::{Path, PathBuf};

use krixis_orchestrator::Sandbox as _;
use krixis_sandbox_agent::protocol::{Content, DiffRequest, WriteRequest};

use crate::eval::error::EvalError;
use crate::local::HostSandbox;

/// The patch of the files under `fix`, written over a copy of `repo`, against `repo`.
///
/// # Errors
///
/// Returns an [`EvalError`] when a file of the fix cannot be read, is a symbolic link or not a
/// file, the sandbox cannot start, or the agent fails a call.
pub(crate) fn fix_patch(case: &str, repo: &Path, fix: &Path) -> Result<Vec<u8>, EvalError> {
    let files = fix_files(fix)?;
    let sandbox = HostSandbox::start(repo).map_err(|source| EvalError::Local {
        case: case.to_owned(),
        source,
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(EvalError::Runtime)?;
    let failed = |source| EvalError::Fix {
        case: case.to_owned(),
        source,
    };
    runtime.block_on(async {
        sandbox.baseline().await.map_err(failed)?;
        for (relative, path) in files {
            let content = fs::read(&path).map_err(|source| EvalError::Read {
                path: path.clone(),
                source,
            })?;
            let request = WriteRequest {
                path: relative,
                content: Content::from_bytes(content),
            };
            sandbox.write(&request).await.map_err(failed)?;
        }
        sandbox
            .diff(&DiffRequest { max_bytes: None })
            .await
            .map_err(failed)
    })
}

/// Every file under `fix`, as a path relative to it with `/` as separator, and its path, in order.
fn fix_files(fix: &Path) -> Result<Vec<(String, PathBuf)>, EvalError> {
    let mut found = Vec::new();
    let mut pending = vec![(String::new(), fix.to_path_buf())];
    while let Some((prefix, dir)) = pending.pop() {
        let entries = fs::read_dir(&dir).map_err(|source| EvalError::Read {
            path: dir.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| EvalError::Read {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let kind = entry.file_type().map_err(|source| EvalError::Read {
                path: path.clone(),
                source,
            })?;
            if kind.is_dir() {
                pending.push((relative, path));
            } else if kind.is_file() {
                found.push((relative, path));
            } else {
                return Err(EvalError::Invalid {
                    path,
                    reason: "a file of a fix is a regular file: no symbolic link".to_owned(),
                });
            }
        }
    }
    if found.is_empty() {
        return Err(EvalError::Invalid {
            path: fix.to_path_buf(),
            reason: "the fix holds no file".to_owned(),
        });
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::fix_files;

    #[test]
    fn the_files_of_a_fix_are_listed_in_order_with_their_relative_path() {
        let fix = tempfile::tempdir().expect("should create a directory");
        fs::create_dir_all(fix.path().join("src/bin")).expect("should create");
        fs::write(fix.path().join("src/lib.rs"), "a").expect("should write");
        fs::write(fix.path().join("src/bin/main.rs"), "b").expect("should write");
        fs::write(fix.path().join("README.md"), "c").expect("should write");

        let files: Vec<String> = fix_files(fix.path())
            .expect("should list")
            .into_iter()
            .map(|(relative, _)| relative)
            .collect();

        assert_eq!(files, ["README.md", "src/bin/main.rs", "src/lib.rs"]);
    }

    #[test]
    fn an_empty_fix_is_refused() {
        let fix = tempfile::tempdir().expect("should create a directory");

        assert!(fix_files(fix.path()).is_err());
    }

    #[test]
    fn a_symbolic_link_in_a_fix_is_refused() {
        let fix = tempfile::tempdir().expect("should create a directory");
        std::os::unix::fs::symlink("/etc/hosts", fix.path().join("hosts")).expect("should link");

        assert!(fix_files(fix.path()).is_err());
    }
}
