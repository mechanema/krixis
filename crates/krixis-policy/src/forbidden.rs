// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The forbidden paths: section 7 of the specification, "Forbidden Paths".

use alloc::string::String;
use alloc::vec::Vec;

use krixis_core::id::Login;
use krixis_core::units::Timestamp;

use crate::glob::{Case, Pattern, PatternError};
use crate::path::{PathError, RepoPath};

/// The built-in forbidden list: files that run code in CI, change the toolchain, or weaken the
/// checks of the repository.
///
/// Each entry is a row of the table of section 7, "Forbidden Paths", in its order. An intent adds
/// patterns with its own `forbidden_paths`, and cannot remove an entry: [`ForbiddenPaths`] always
/// checks every one. Only an [`Override`] lifts an entry, for one path and one run.
pub const BUILT_IN_FORBIDDEN_PATHS: [&str; 23] = [
    ".git/**",
    ".gitmodules",
    "**/.gitattributes",
    ".github/workflows/**",
    "**/.cargo/config.toml",
    "**/.cargo/config",
    "**/rust-toolchain.toml",
    "**/rust-toolchain",
    "**/build.rs",
    "GNUmakefile",
    "makefile",
    "Makefile",
    "makefile.mak",
    "**/.pre-commit-config.yaml",
    "**/.pre-commit-config.yml",
    "**/prek.toml",
    "CODEOWNERS",
    ".github/CODEOWNERS",
    "docs/CODEOWNERS",
    "**/Cargo.lock",
    "**/.gitleaks.toml",
    "**/.gitleaksignore",
    ".krixis/hard-gates.json",
];

/// How the forbidden lists match: they fold case.
///
/// On a case-insensitive file system, a tool that opens `Cargo.lock` reads `CARGO.LOCK`, make reads
/// `MAKEFILE`, and a checkout of `.GIT/config` writes `.git/config`. Folding case denies these paths too: the forbidden lists fail closed.
pub const FORBIDDEN_CASE: Case = Case::Insensitive;

/// A maintainer's override: it lifts one entry of the built-in list for one path, in one run.
///
/// The run's Durable Object passes it in from `overrides` in `intent.json`, with the maintainer and
/// the time: this crate reads no clock, and does not check that the login is a maintainer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    /// The entry of [`BUILT_IN_FORBIDDEN_PATHS`] it lifts, exactly as written there.
    pub entry: String,
    /// The one path it lifts the entry for: a normalized path, with no `*` or `?`, that the entry
    /// matches.
    pub path: String,
    /// The maintainer who set it.
    pub maintainer: Login,
    /// When the maintainer set it.
    pub at: Timestamp,
}

/// Why an [`Override`] is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum OverrideError {
    /// The entry is not one of [`BUILT_IN_FORBIDDEN_PATHS`].
    #[error("{entry:?} is not an entry of the built-in forbidden list")]
    UnknownEntry {
        /// The entry as given.
        entry: String,
    },
    /// The override names no maintainer.
    #[error("the override names no maintainer")]
    NoMaintainer,
    /// The path holds `*` or `?`: an override names one path, not a pattern.
    #[error("path {path:?} holds `*` or `?`: an override names one path, not a pattern")]
    Wildcard {
        /// The path as given.
        path: String,
    },
    /// The path does not normalize.
    #[error("the path of the override is invalid: {0}")]
    Path(#[source] PathError),
    /// The path is not in its normalized form.
    #[error("path {path:?} is not normalized, it normalizes to {normalized:?}")]
    NotNormalized {
        /// The path as given.
        path: String,
        /// Its normalized form.
        normalized: String,
    },
    /// The entry does not match the path, so there is nothing to lift.
    #[error("entry {entry:?} does not match path {path:?}")]
    Unmatched {
        /// The entry.
        entry: String,
        /// The path.
        path: String,
    },
    /// Two overrides lift the same entry for the same path.
    #[error("entry {entry:?} is lifted twice for path {path:?}")]
    Duplicate {
        /// The entry.
        entry: String,
        /// The path.
        path: String,
    },
}

/// An error that makes [`ForbiddenPaths`] deny every path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ForbiddenPathsError {
    /// A pattern of the intent's `forbidden_paths` breaks the glob syntax.
    #[error("pattern {index} of the intent's forbidden_paths is invalid: {source}")]
    IntentPattern {
        /// The position of the pattern in `forbidden_paths`, from 0.
        index: usize,
        /// Why the pattern is invalid.
        source: PatternError,
    },
    /// An override is invalid.
    #[error("override {index} is invalid: {source}")]
    Override {
        /// The position of the override in `overrides`, from 0.
        index: usize,
        /// Why the override is invalid.
        source: OverrideError,
    },
    /// An entry of [`BUILT_IN_FORBIDDEN_PATHS`] breaks the glob syntax. The tests of the crate
    /// parse every entry, so this is a bug, and the check fails closed on it too.
    #[error("built-in entry {entry:?} is invalid: {source}")]
    BuiltIn {
        /// The entry.
        entry: &'static str,
        /// Why the entry is invalid.
        source: PatternError,
    },
}

/// Why a path is denied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial<'a> {
    /// An entry of the built-in list matches the path, and no override lifts it for this path.
    BuiltIn(&'a Pattern),
    /// A pattern of the intent's `forbidden_paths` matches the path. No override lifts it.
    Intent(&'a Pattern),
    /// The intent's `forbidden_paths` or the overrides are invalid, so every path is denied.
    InvalidPolicy(&'a [ForbiddenPathsError]),
    /// The path does not normalize.
    InvalidPath(PathError),
}

/// The verdict of [`ForbiddenPaths`] on one path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum PathVerdict<'a> {
    /// No forbidden pattern matches the path.
    Allowed,
    /// Entries of the built-in list match the path, and an override lifts each one for this path:
    /// the overrides, one per entry, in the order of the built-in list. No pattern of the intent
    /// matches the path. The run's Durable Object logs each override.
    Overridden(Vec<&'a Override>),
    /// The path is forbidden.
    Denied(Denial<'a>),
}

impl PathVerdict<'_> {
    /// Whether the path is denied.
    #[must_use]
    pub const fn is_denied(&self) -> bool {
        matches!(self, Self::Denied(_))
    }
}

/// The forbidden paths of one run: the built-in list, the intent's `forbidden_paths` and the
/// maintainer overrides.
///
/// - Every entry of [`BUILT_IN_FORBIDDEN_PATHS`] applies. An override lifts one entry for one path.
/// - Every pattern of the intent's `forbidden_paths` applies. No override lifts it.
/// - A path that several entries match stays denied unless an override lifts each of them.
/// - Matching folds case: [`FORBIDDEN_CASE`].
///
/// [`ForbiddenPaths::new`] never fails. An invalid pattern or override makes the check deny every
/// path, with [`Denial::InvalidPolicy`], so that no caller can skip it and go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForbiddenPaths {
    built_in: Vec<(&'static str, Pattern)>,
    intent: Vec<Pattern>,
    overrides: Vec<Override>,
    errors: Vec<ForbiddenPathsError>,
}

impl ForbiddenPaths {
    /// The forbidden paths of a run, from the intent's `forbidden_paths` and `overrides`.
    #[must_use]
    pub fn new<P>(forbidden_paths: P, overrides: impl IntoIterator<Item = Override>) -> Self
    where
        P: IntoIterator,
        P::Item: AsRef<str>,
    {
        let mut errors = Vec::new();
        let mut built_in = Vec::with_capacity(BUILT_IN_FORBIDDEN_PATHS.len());
        for entry in BUILT_IN_FORBIDDEN_PATHS {
            match Pattern::new(entry) {
                Ok(pattern) => built_in.push((entry, pattern)),
                Err(source) => errors.push(ForbiddenPathsError::BuiltIn { entry, source }),
            }
        }
        let mut intent = Vec::new();
        for (index, pattern) in forbidden_paths.into_iter().enumerate() {
            match Pattern::new(pattern.as_ref()) {
                Ok(pattern) => intent.push(pattern),
                Err(source) => errors.push(ForbiddenPathsError::IntentPattern { index, source }),
            }
        }
        let mut accepted: Vec<Override> = Vec::new();
        for (index, request) in overrides.into_iter().enumerate() {
            match check_override(&request, &built_in, &accepted) {
                Ok(()) => accepted.push(request),
                Err(source) => errors.push(ForbiddenPathsError::Override { index, source }),
            }
        }
        Self {
            built_in,
            intent,
            overrides: accepted,
            errors,
        }
    }

    /// The errors that make the check deny every path. Empty when the patterns and the overrides
    /// are valid.
    #[must_use]
    pub fn errors(&self) -> &[ForbiddenPathsError] {
        &self.errors
    }

    /// The verdict on `path`.
    pub fn check(&self, path: &RepoPath) -> PathVerdict<'_> {
        if !self.errors.is_empty() {
            return PathVerdict::Denied(Denial::InvalidPolicy(&self.errors));
        }
        let mut lifted = Vec::new();
        for (entry, pattern) in &self.built_in {
            if !pattern.matches(path, FORBIDDEN_CASE) {
                continue;
            }
            let lifting = self
                .overrides
                .iter()
                .find(|lift| lift.entry == *entry && lift.path == path.as_str());
            match lifting {
                Some(lift) => lifted.push(lift),
                None => return PathVerdict::Denied(Denial::BuiltIn(pattern)),
            }
        }
        if let Some(pattern) = self
            .intent
            .iter()
            .find(|pattern| pattern.matches(path, FORBIDDEN_CASE))
        {
            return PathVerdict::Denied(Denial::Intent(pattern));
        }
        if lifted.is_empty() {
            PathVerdict::Allowed
        } else {
            PathVerdict::Overridden(lifted)
        }
    }

    /// The verdict on `path` as git or a tool call gives it. A path that does not normalize is
    /// denied, with [`Denial::InvalidPath`].
    pub fn check_str(&self, path: &str) -> PathVerdict<'_> {
        if !self.errors.is_empty() {
            return PathVerdict::Denied(Denial::InvalidPolicy(&self.errors));
        }
        match RepoPath::new(path) {
            Ok(path) => self.check(&path),
            Err(error) => PathVerdict::Denied(Denial::InvalidPath(error)),
        }
    }
}

/// Checks `request` against the built-in list and the overrides `accepted` so far.
fn check_override(
    request: &Override,
    built_in: &[(&'static str, Pattern)],
    accepted: &[Override],
) -> Result<(), OverrideError> {
    let Some((_, pattern)) = built_in.iter().find(|(entry, _)| *entry == request.entry) else {
        return Err(OverrideError::UnknownEntry {
            entry: request.entry.clone(),
        });
    };
    if request.maintainer.as_str().trim().is_empty() {
        return Err(OverrideError::NoMaintainer);
    }
    if request.path.contains(['*', '?']) {
        return Err(OverrideError::Wildcard {
            path: request.path.clone(),
        });
    }
    let path = RepoPath::new(&request.path).map_err(OverrideError::Path)?;
    if path.as_str() != request.path {
        return Err(OverrideError::NotNormalized {
            path: request.path.clone(),
            normalized: path.as_str().into(),
        });
    }
    if !pattern.matches(&path, FORBIDDEN_CASE) {
        return Err(OverrideError::Unmatched {
            entry: request.entry.clone(),
            path: request.path.clone(),
        });
    }
    if accepted
        .iter()
        .any(|other| other.entry == request.entry && other.path == request.path)
    {
        return Err(OverrideError::Duplicate {
            entry: request.entry.clone(),
            path: request.path.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BUILT_IN_FORBIDDEN_PATHS, ForbiddenPaths};
    use crate::glob::Pattern;

    #[test]
    fn every_built_in_entry_parses() {
        for entry in BUILT_IN_FORBIDDEN_PATHS {
            assert!(Pattern::new(entry).is_ok(), "entry {entry:?} should parse");
        }
        let forbidden = ForbiddenPaths::new::<[&str; 0]>([], []);
        assert!(
            forbidden.errors().is_empty(),
            "the built-in list alone should hold no error"
        );
    }

    #[test]
    fn the_built_in_list_has_no_duplicate() {
        for (index, entry) in BUILT_IN_FORBIDDEN_PATHS.iter().enumerate() {
            assert!(
                !BUILT_IN_FORBIDDEN_PATHS[index + 1..].contains(entry),
                "entry {entry:?} should appear once"
            );
        }
    }
}
