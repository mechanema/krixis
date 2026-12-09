// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run artifacts and the audit trail in a directory, instead of R2.

use std::fs::{self, File};
use std::io::{self, Read, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use krixis_core::id::RunId;
use krixis_orchestrator::layout::{self, DECISIONS, TRANSITIONS};
use krixis_orchestrator::{
    ArtifactError, ArtifactStore, AuditTrail, Stored, StoredRange, StoredRecord, TrailError,
};

/// The prefix of the temporary file of each write, next to its key.
const TEMP_PREFIX: &str = ".krixis-";

/// The run artifacts in a directory: the key `runs/<run_id>/intent.json` is the file
/// `<root>/runs/<run_id>/intent.json`, so the directory follows the R2 layout of section 8.
///
/// Each key is written once, as in R2: a write goes to a temporary file, then is linked to its
/// key, which fails when the key exists. A key is never overwritten, and never seen half written.
///
/// A key is a relative path of segments of `[A-Za-z0-9._-]`, never `.` or `..`: the store refuses
/// any other, so no key leaves the directory.
///
/// The file operations block: the files are small, and the runner awaits on one thread.
#[derive(Debug, Clone)]
pub struct DirArtifacts {
    root: PathBuf,
}

impl DirArtifacts {
    /// The artifacts under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory of the artifacts.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The file of `key`.
    ///
    /// # Errors
    ///
    /// Returns an [`ArtifactError`] when `key` is not a relative path of plain segments.
    pub fn path(&self, key: &str) -> Result<PathBuf, ArtifactError> {
        let valid = !key.is_empty()
            && key.split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            });
        if !valid {
            return Err(ArtifactError(format!("invalid artifact key {key:?}")));
        }
        Ok(self.root.join(key))
    }
}

impl DirArtifacts {
    /// Writes the bytes of `body` under `key`, unless `key` exists. It copies them from the reader
    /// to the temporary file, so a copy of a stored file never holds it whole.
    fn write_once(&self, key: &str, body: &mut dyn Read) -> Result<Stored, ArtifactError> {
        let path = self.path(key)?;
        let failed = |error: io::Error| ArtifactError(format!("cannot write {key}: {error}"));
        let parent = path
            .parent()
            .ok_or_else(|| ArtifactError(format!("the key {key:?} has no directory")))?;
        fs::create_dir_all(parent).map_err(failed)?;
        let mut temp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(parent)
            .map_err(failed)?;
        io::copy(body, &mut temp).map_err(failed)?;
        temp.as_file().sync_all().map_err(failed)?;
        // The link fails when the key exists: no check-then-write race, and no overwrite. The
        // temporary file is removed when `temp` drops.
        match fs::hard_link(temp.path(), &path) {
            Ok(()) => Ok(Stored::Created),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Stored::Existing),
            Err(error) => Err(failed(error)),
        }
    }
}

impl ArtifactStore for DirArtifacts {
    async fn put(&self, key: &str, body: Vec<u8>) -> Result<Stored, ArtifactError> {
        self.write_once(key, &mut body.as_slice())
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, ArtifactError> {
        let path = self.path(key)?;
        match fs::read(&path) {
            Ok(body) => Ok(Some(body)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ArtifactError(format!("cannot read {key}: {error}"))),
        }
    }

    /// Seeks to `offset` and reads `length` bytes at most, as R2 sends a range: the file is never
    /// read whole.
    async fn get_range(
        &self,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Result<Option<StoredRange>, ArtifactError> {
        let path = self.path(key)?;
        let failed = |error: io::Error| ArtifactError(format!("cannot read {key}: {error}"));
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        let size = file.metadata().map_err(failed)?.len();
        let length = length.min(size.saturating_sub(offset));
        let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
        if length > 0 {
            file.seek(SeekFrom::Start(offset)).map_err(failed)?;
            file.take(length).read_to_end(&mut bytes).map_err(failed)?;
        }
        Ok(Some(StoredRange {
            offset,
            bytes,
            size,
        }))
    }

    /// Copies the file of `from` to `to` through a temporary file, as a write: the file is never
    /// read whole, and `to` is never overwritten.
    async fn copy(&self, from: &str, to: &str) -> Result<Option<Stored>, ArtifactError> {
        if self.path(to)?.exists() {
            return Ok(Some(Stored::Existing));
        }
        let mut file = match File::open(self.path(from)?) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ArtifactError(format!("cannot read {from}: {error}"))),
        };
        self.write_once(to, &mut file).map(Some)
    }
}

/// The audit trail under `<root>/audit/`, as in R2: each record is written once.
impl AuditTrail for DirArtifacts {
    async fn append(&self, key: &str, body: &[u8]) -> Result<(), TrailError> {
        let backend = |error: ArtifactError| TrailError::Backend(error.0);
        match self.write_once(key, &mut &*body).map_err(backend)? {
            Stored::Created => Ok(()),
            Stored::Existing => {
                let stored = self.get(key).await.map_err(backend)?;
                if stored.as_deref() == Some(body) {
                    Ok(())
                } else {
                    Err(TrailError::Conflict {
                        key: key.to_owned(),
                    })
                }
            }
        }
    }

    async fn list(&self, run: &RunId) -> Result<Vec<StoredRecord>, TrailError> {
        let mut records = Vec::new();
        for folder in [DECISIONS, TRANSITIONS] {
            let prefix = format!("{}{folder}", layout::audit(run));
            let directory = self
                .path(prefix.trim_end_matches('/'))
                .map_err(|error| TrailError::Backend(error.0))?;
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(TrailError::Backend(format!(
                        "cannot list {prefix}: {error}"
                    )));
                }
            };
            for entry in entries {
                let entry = entry.map_err(|error| {
                    TrailError::Backend(format!("cannot list {prefix}: {error}"))
                })?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(TEMP_PREFIX) {
                    continue;
                }
                let key = format!("{prefix}{name}");
                let body = fs::read(entry.path())
                    .map_err(|error| TrailError::Backend(format!("cannot read {key}: {error}")))?;
                records.push(StoredRecord { key, body });
            }
        }
        records.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use krixis_core::id::RunId;
    use krixis_orchestrator::{
        ArtifactStore as _, AuditTrail as _, Stored, StoredRange, StoredRecord, TrailError,
    };
    use similar_asserts::assert_eq;

    use super::DirArtifacts;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("should build a runtime")
            .block_on(future)
    }

    #[test]
    fn a_key_is_a_file_under_the_root() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());

        let stored =
            block_on(store.put("runs/krixis-a/intent.json", b"{}".to_vec())).expect("should write");

        assert_eq!(stored, Stored::Created);
        assert_eq!(
            fs::read(root.path().join("runs/krixis-a/intent.json")).expect("should read"),
            b"{}".to_vec()
        );
        assert_eq!(
            block_on(store.get("runs/krixis-a/intent.json")).expect("should read"),
            Some(b"{}".to_vec())
        );
    }

    #[test]
    fn a_key_is_written_once() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());
        block_on(store.put("runs/krixis-a/plans/1.json", b"first".to_vec())).expect("should write");

        let again = block_on(store.put("runs/krixis-a/plans/1.json", b"second".to_vec()))
            .expect("should answer");

        assert_eq!(again, Stored::Existing);
        assert_eq!(
            block_on(store.get("runs/krixis-a/plans/1.json")).expect("should read"),
            Some(b"first".to_vec())
        );
        let names: Vec<String> = fs::read_dir(root.path().join("runs/krixis-a/plans"))
            .expect("should list")
            .map(|entry| {
                entry
                    .expect("should read an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            vec!["1.json".to_owned()],
            "no temporary file should be left"
        );
    }

    #[test]
    fn a_copy_writes_its_target_once_and_reports_a_missing_source() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());
        let from = "runs/krixis-a/context/patch-1.diff";
        let to = "runs/krixis-a/patches/1.diff";
        block_on(store.put(from, b"diff --git a/x b/x\n".to_vec())).expect("should write");

        let copied = block_on(store.copy(from, to)).expect("should copy");
        let again =
            block_on(store.copy("runs/krixis-a/context/patch-2.diff", to)).expect("should answer");
        let missing = block_on(store.copy(
            "runs/krixis-a/context/patch-2.diff",
            "runs/krixis-a/patches/2.diff",
        ))
        .expect("should answer");

        assert_eq!(copied, Some(Stored::Created));
        assert_eq!(
            block_on(store.get(to)).expect("should read"),
            Some(b"diff --git a/x b/x\n".to_vec())
        );
        assert_eq!(
            again,
            Some(Stored::Existing),
            "the target is never overwritten"
        );
        assert_eq!(missing, None, "a missing source copies nothing");
        assert_eq!(
            block_on(store.get("runs/krixis-a/patches/2.diff")).expect("should read"),
            None
        );
    }

    #[test]
    fn a_range_reads_only_the_bytes_asked_for() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());
        let key = "runs/krixis-a/context/output-7.txt";
        block_on(store.put(key, b"0123456789".to_vec())).expect("should write");

        let middle = block_on(store.get_range(key, 3, 4)).expect("should read");
        let tail = block_on(store.get_range(key, 8, 100)).expect("should read");
        let past = block_on(store.get_range(key, 10, 5)).expect("should read");
        let missing = block_on(store.get_range("runs/krixis-a/logs/1-tests.log", 0, 5))
            .expect("should answer");

        assert_eq!(
            middle,
            Some(StoredRange {
                offset: 3,
                bytes: b"3456".to_vec(),
                size: 10,
            })
        );
        assert_eq!(
            tail,
            Some(StoredRange {
                offset: 8,
                bytes: b"89".to_vec(),
                size: 10,
            })
        );
        assert_eq!(
            past,
            Some(StoredRange {
                offset: 10,
                bytes: Vec::new(),
                size: 10,
            })
        );
        assert_eq!(missing, None);
        assert!(
            block_on(store.get_range("../escape", 0, 1)).is_err(),
            "a key that leaves the directory should be refused"
        );
    }

    #[test]
    fn a_missing_key_reads_as_none() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());

        let body = block_on(store.get("runs/krixis-a/patches/1.patch")).expect("should answer");

        assert_eq!(body, None);
    }

    #[test]
    fn keys_that_leave_the_directory_are_refused() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path().join("out"));

        for key in [
            "",
            "/etc/passwd",
            "../escape",
            "runs/../../escape",
            "runs/./intent.json",
            "runs//intent.json",
            "runs/krixis-a/",
            "runs\\krixis-a",
            "runs/krixis a/intent.json",
        ] {
            assert!(
                block_on(store.put(key, b"x".to_vec())).is_err(),
                "should refuse to write {key:?}"
            );
            assert!(
                block_on(store.get(key)).is_err(),
                "should refuse to read {key:?}"
            );
        }
        assert!(
            !root.path().join("escape").exists(),
            "nothing should be written outside the root"
        );
    }

    #[test]
    fn a_record_of_the_trail_is_appended_once_and_listed_back() {
        let root = tempfile::tempdir().expect("should create a directory");
        let store = DirArtifacts::new(root.path());
        let run = RunId::new("krixis-a").expect("should be a valid run id");
        let key = "audit/krixis-a/transitions/1.json";

        let first = block_on(store.append(key, b"{}"));
        let retry = block_on(store.append(key, b"{}"));
        let other = block_on(store.append(key, b"{ }"));
        let listed = block_on(store.list(&run)).expect("should list");

        assert_eq!(first, Ok(()));
        assert_eq!(retry, Ok(()));
        assert_eq!(
            other,
            Err(TrailError::Conflict {
                key: key.to_owned()
            })
        );
        assert_eq!(
            listed,
            vec![StoredRecord {
                key: key.to_owned(),
                body: b"{}".to_vec(),
            }]
        );
    }
}
