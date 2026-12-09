// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The parser of `Cargo.lock`, for the crate prefetch (issue #51).
//!
//! It reads what Cargo writes in the lockfile versions 3 and 4, and nothing else, with no TOML
//! crate in the Worker: the header comments, `version = 3` or `version = 4`, then the
//! `[[package]]` tables with their `name`, `version`, `source`, `checksum` and `dependencies`, and
//! the `[[patch.unused]]` tables, which list patches that no package uses. Any other line, version
//! or key is refused, a backslash or a carriage return included: the parser never guesses.
//!
//! The lockfile comes from the workspace, through the sandbox agent: it is untrusted. An error
//! names the line, never its text. The only text of the lockfile that an error holds is the
//! source of a package that Krixis does not fetch, without its user name and password, and cut.

use alloc::borrow::ToOwned as _;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use krixis_sandbox_agent::protocol;

/// The source of the packages of crates.io, as Cargo writes it in the lockfile, whatever the
/// protocol of the index.
pub const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// The longest source that an error shows, in characters.
const SHOWN_SOURCE_CHARS: usize = 200;

/// A lockfile, as the parser reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    /// The version of the format: 3 or 4.
    pub version: u8,
    /// The packages of the `[[package]]` tables, in their order. The unused patches are left out.
    pub packages: Vec<Package>,
}

/// One package of the lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// Its name.
    pub name: String,
    /// Its version.
    pub version: String,
    /// Where it comes from.
    pub source: Source,
}

/// Where a package comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// No `source`: a member of the workspace, or a path dependency.
    Local,
    /// crates.io, with the SHA-256 of the `.crate` file.
    CratesIo {
        /// The checksum.
        checksum: String,
    },
    /// Any other source: a Git repository, another registry. The prefetch refuses it.
    Other(String),
}

/// A crate of crates.io that the prefetch fetches: its name, its version and its checksum, each
/// one checked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LockedCrate {
    /// The name.
    pub name: String,
    /// The version.
    pub version: String,
    /// The SHA-256 of the `.crate` file, in lowercase hexadecimal.
    pub checksum: String,
}

impl LockedCrate {
    /// The directory of the crate in the crate directory of the sandbox: `<name>-<version>`.
    #[must_use]
    pub fn directory(&self) -> String {
        protocol::crate_directory(&self.name, &self.version)
    }
}

/// Why a lockfile is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockfileError {
    /// A line that the parser does not read.
    #[error("line {line} of the lockfile is not one that Krixis reads")]
    UnknownLine {
        /// The line, counted from 1.
        line: usize,
    },
    /// No `version` line before the first table: a version 1 or 2 lockfile.
    #[error("the lockfile has no version: Krixis reads the versions 3 and 4 only")]
    NoVersion,
    /// A version other than 3 and 4.
    #[error("the lockfile has the version {version}: Krixis reads the versions 3 and 4 only")]
    UnsupportedVersion {
        /// The version.
        version: u32,
    },
    /// A key twice in one table, or the version twice.
    #[error("line {line} of the lockfile sets a key that its table sets already")]
    DuplicateKey {
        /// The line, counted from 1.
        line: usize,
    },
    /// A table without its `name` or its `version`.
    #[error("the table of line {line} of the lockfile has no {key}")]
    MissingKey {
        /// The line of the table, counted from 1.
        line: usize,
        /// The key.
        key: &'static str,
    },
    /// A package of crates.io whose name, version or checksum Krixis does not take.
    #[error("the package of line {line} of the lockfile {reason}")]
    InvalidPackage {
        /// The line of the table, counted from 1.
        line: usize,
        /// Why.
        reason: &'static str,
    },
    /// The same package twice.
    #[error("the package of line {line} of the lockfile is listed twice")]
    DuplicatePackage {
        /// The line of the table, counted from 1.
        line: usize,
    },
    /// A package from a source that the prefetch does not fetch.
    #[error(
        "the lockfile has a package from {origin}: Krixis fetches the crates of crates.io only"
    )]
    UnsupportedSource {
        /// The source, without its user name and password, and cut.
        origin: String,
    },
}

impl Lockfile {
    /// The crates of crates.io that the lockfile lists, those of every target, in their order.
    ///
    /// # Errors
    ///
    /// Returns [`LockfileError::UnsupportedSource`] for the first package of another source: a
    /// Git repository or another registry. Its build would need a fetch that the prefetch does
    /// not make.
    pub fn crates(&self) -> Result<Vec<LockedCrate>, LockfileError> {
        let mut crates = Vec::new();
        for package in &self.packages {
            match &package.source {
                Source::Local => {}
                Source::CratesIo { checksum } => crates.push(LockedCrate {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    checksum: checksum.clone(),
                }),
                Source::Other(source) => {
                    return Err(LockfileError::UnsupportedSource {
                        origin: shown_source(source),
                    });
                }
            }
        }
        Ok(crates)
    }
}

/// The kind of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Package,
    UnusedPatch,
}

/// A table while it is read.
#[derive(Debug)]
struct Table {
    kind: Kind,
    line: usize,
    name: Option<String>,
    version: Option<String>,
    source: Option<String>,
    checksum: Option<String>,
    dependencies: bool,
}

impl Table {
    const fn new(kind: Kind, line: usize) -> Self {
        Self {
            kind,
            line,
            name: None,
            version: None,
            source: None,
            checksum: None,
            dependencies: false,
        }
    }
}

/// Where the parser is.
#[derive(Debug)]
enum State {
    /// Before the first table: comments, blank lines and the version.
    Header,
    /// In a table.
    Table(Table),
    /// In the `dependencies` array of a table.
    Dependencies(Table),
}

/// Parses `text`, a `Cargo.lock` of version 3 or 4.
///
/// # Errors
///
/// Returns a [`LockfileError`] for any other version, and for any line, key or value that the
/// parser does not read.
pub fn parse(text: &str) -> Result<Lockfile, LockfileError> {
    let mut version = None;
    let mut packages = Vec::new();
    let mut seen = BTreeSet::new();
    let mut state = State::Header;
    for (index, line) in text.split('\n').enumerate() {
        let number = index + 1;
        let unknown = LockfileError::UnknownLine { line: number };
        if line.contains(['\r', '\\']) {
            return Err(unknown);
        }
        state = match state {
            State::Dependencies(table) => {
                if line == "]" {
                    State::Table(table)
                } else if is_dependency(line) {
                    State::Dependencies(table)
                } else {
                    return Err(unknown);
                }
            }
            State::Header if line.is_empty() || line.starts_with('#') => State::Header,
            State::Header if line.starts_with("version = ") => {
                if version.is_some() {
                    return Err(LockfileError::DuplicateKey { line: number });
                }
                let value = line
                    .strip_prefix("version = ")
                    .and_then(|value| value.parse::<u32>().ok())
                    .ok_or(unknown)?;
                if value != 3 && value != 4 {
                    return Err(LockfileError::UnsupportedVersion { version: value });
                }
                version = Some(value);
                State::Header
            }
            State::Header => {
                let kind = table_header(line).ok_or(unknown)?;
                if version.is_none() {
                    return Err(LockfileError::NoVersion);
                }
                State::Table(Table::new(kind, number))
            }
            State::Table(table) if line.is_empty() => {
                finish(table, &mut packages, &mut seen)?;
                State::Header
            }
            State::Table(table) => {
                if let Some(kind) = table_header(line) {
                    finish(table, &mut packages, &mut seen)?;
                    State::Table(Table::new(kind, number))
                } else {
                    read_key(table, line, number)?
                }
            }
        };
    }
    match state {
        State::Table(table) => finish(table, &mut packages, &mut seen)?,
        State::Dependencies(_) => {
            return Err(LockfileError::UnknownLine {
                line: text.split('\n').count(),
            });
        }
        State::Header => {}
    }
    let version = version.ok_or(LockfileError::NoVersion)?;
    Ok(Lockfile {
        version: u8::try_from(version).unwrap_or(u8::MAX),
        packages,
    })
}

/// The kind of the table that `line` opens, if it opens one that the parser reads.
fn table_header(line: &str) -> Option<Kind> {
    match line {
        "[[package]]" => Some(Kind::Package),
        "[[patch.unused]]" => Some(Kind::UnusedPatch),
        _ => None,
    }
}

/// Whether `line` is an item of a `dependencies` array: ` "name",`, ` "name version",` or
/// ` "name version (source)",`.
fn is_dependency(line: &str) -> bool {
    line.strip_prefix(" \"")
        .and_then(|rest| rest.strip_suffix("\","))
        .is_some_and(|item| !item.is_empty() && !item.contains('"'))
}

/// The value of `line` when it is `key = "value"`.
fn string_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?
        .strip_prefix(" = \"")?
        .strip_suffix('"')
        .filter(|value| !value.contains('"'))
}

/// Reads one key of `table`.
fn read_key(mut table: Table, line: &str, number: usize) -> Result<State, LockfileError> {
    let duplicate = LockfileError::DuplicateKey { line: number };
    if line == "dependencies = [" {
        if table.dependencies {
            return Err(duplicate);
        }
        table.dependencies = true;
        return Ok(State::Dependencies(table));
    }
    let (slot, value) = if let Some(value) = string_value(line, "name") {
        (&mut table.name, value)
    } else if let Some(value) = string_value(line, "version") {
        (&mut table.version, value)
    } else if let Some(value) = string_value(line, "source") {
        (&mut table.source, value)
    } else if let Some(value) = string_value(line, "checksum") {
        (&mut table.checksum, value)
    } else {
        return Err(LockfileError::UnknownLine { line: number });
    };
    if slot.is_some() {
        return Err(duplicate);
    }
    *slot = Some(value.to_owned());
    Ok(State::Table(table))
}

/// Checks a table that ends, and keeps it when it is a package.
fn finish(
    table: Table,
    packages: &mut Vec<Package>,
    seen: &mut BTreeSet<(String, String, Option<String>)>,
) -> Result<(), LockfileError> {
    let line = table.line;
    let name = table
        .name
        .ok_or(LockfileError::MissingKey { line, key: "name" })?;
    let version = table.version.ok_or(LockfileError::MissingKey {
        line,
        key: "version",
    })?;
    if table.kind == Kind::UnusedPatch {
        // A patch that no package uses: Cargo builds without it, and the prefetch skips it.
        return Ok(());
    }
    let invalid = |reason| LockfileError::InvalidPackage { line, reason };
    let source = match (table.source, table.checksum) {
        (None, None) => Source::Local,
        (None, Some(_)) => return Err(invalid("has a checksum and no source")),
        (Some(source), checksum) if source == CRATES_IO_SOURCE => {
            let checksum =
                checksum.ok_or_else(|| invalid("comes from crates.io with no checksum"))?;
            if !protocol::is_checksum(&checksum) {
                return Err(invalid(
                    "has a checksum that is not 64 lowercase hexadecimal digits",
                ));
            }
            if !protocol::is_crate_name(&name) {
                return Err(invalid("has a name that Krixis does not take"));
            }
            if !protocol::is_crate_version(&version) {
                return Err(invalid("has a version that Krixis does not take"));
            }
            Source::CratesIo { checksum }
        }
        (Some(source), _) => Source::Other(source),
    };
    let origin = match &source {
        Source::Local => None,
        Source::CratesIo { .. } => Some(CRATES_IO_SOURCE.to_owned()),
        Source::Other(other) => Some(other.clone()),
    };
    if !seen.insert((name.clone(), version.clone(), origin)) {
        return Err(LockfileError::DuplicatePackage { line });
    }
    packages.push(Package {
        name,
        version,
        source,
    });
    Ok(())
}

/// `source` as an error shows it: without the user name and the password of its URL, and cut to
/// [`SHOWN_SOURCE_CHARS`] characters.
fn shown_source(source: &str) -> String {
    let without_user = match source.split_once("://") {
        Some((scheme, rest)) => {
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            match rest[..authority_end].rfind('@') {
                Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
                None => source.to_owned(),
            }
        }
        None => source.to_owned(),
    };
    if without_user.chars().count() > SHOWN_SOURCE_CHARS {
        let cut: String = without_user.chars().take(SHOWN_SOURCE_CHARS).collect();
        format!("{cut}...")
    } else {
        without_user
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned as _;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;

    use similar_asserts::assert_eq;

    use super::{CRATES_IO_SOURCE, LockedCrate, LockfileError, Package, Source, parse};

    const ITOA: &str = "3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4";
    const RYU: &str = "9774ba4a74de5f7b1c1451ed6cd5285a32eddb5cccb8cc655a4e50009e06477f";

    /// A lockfile as Cargo 1.100.1 wrote it, with a path dependency, a dependency of another
    /// target (`ryu`) and an unused patch.
    fn lockfile(version: u32) -> String {
        format!(
            "# This file is automatically @generated by Cargo.\n\
             # It is not intended for manual editing.\n\
             version = {version}\n\
             \n\
             [[package]]\n\
             name = \"app\"\n\
             version = \"0.1.0\"\n\
             dependencies = [\n \"itoa\",\n \"local\",\n \"ryu 1.0.23\",\n \"serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\",\n]\n\
             \n\
             [[package]]\n\
             name = \"itoa\"\n\
             version = \"1.0.19\"\n\
             source = \"{CRATES_IO_SOURCE}\"\n\
             checksum = \"{ITOA}\"\n\
             \n\
             [[package]]\n\
             name = \"local\"\n\
             version = \"0.1.0\"\n\
             \n\
             [[package]]\n\
             name = \"ryu\"\n\
             version = \"1.0.23\"\n\
             source = \"{CRATES_IO_SOURCE}\"\n\
             checksum = \"{RYU}\"\n\
             \n\
             [[patch.unused]]\n\
             name = \"unusedpatch\"\n\
             version = \"0.1.0\"\n"
        )
    }

    fn locked(name: &str, version: &str, checksum: &str) -> LockedCrate {
        LockedCrate {
            name: name.to_owned(),
            version: version.to_owned(),
            checksum: checksum.to_owned(),
        }
    }

    #[test]
    fn a_version_4_lockfile_lists_its_crates_of_crates_io_of_every_target() {
        let parsed = parse(&lockfile(4)).expect("should parse");

        assert_eq!(parsed.version, 4);
        assert_eq!(
            parsed.packages[0],
            Package {
                name: "app".to_owned(),
                version: "0.1.0".to_owned(),
                source: Source::Local,
            }
        );
        assert_eq!(parsed.packages.len(), 4, "the unused patch is left out");
        assert_eq!(
            parsed.crates().expect("should list the crates"),
            Vec::from([locked("itoa", "1.0.19", ITOA), locked("ryu", "1.0.23", RYU)])
        );
    }

    #[test]
    fn a_version_3_lockfile_reads_the_same() {
        let parsed = parse(&lockfile(3)).expect("should parse");

        assert_eq!(parsed.version, 3);
        assert_eq!(
            parsed.crates().expect("should list the crates"),
            parse(&lockfile(4))
                .expect("should parse")
                .crates()
                .expect("should list the crates")
        );
    }

    #[test]
    fn the_lockfile_of_krixis_parses() {
        let parsed = parse(include_str!("../../../Cargo.lock")).expect("should parse");

        let crates = parsed.crates().expect("should list the crates");
        assert!(
            crates.iter().any(|krate| krate.name == "sha2"),
            "should list sha2"
        );
        assert!(
            parsed
                .packages
                .iter()
                .any(|package| package.source == Source::Local),
            "should list the members of the workspace"
        );
    }

    #[test]
    fn any_other_version_is_refused() {
        for version in [1, 2, 5, 40] {
            let error = parse(&lockfile(version)).expect_err("should refuse the version");

            assert_eq!(error, LockfileError::UnsupportedVersion { version });
        }
    }

    #[test]
    fn a_lockfile_without_a_version_is_refused() {
        let text = lockfile(4).replace("version = 4\n", "");

        assert_eq!(parse(&text), Err(LockfileError::NoVersion));
        assert_eq!(parse(""), Err(LockfileError::NoVersion));
    }

    #[test]
    fn an_unknown_line_is_refused_by_its_number_never_by_its_text() {
        let cases = [
            ("[metadata]\n", "a table of version 1"),
            (
                "replace = \"itoa 1.0.19\"\n",
                "a key that Krixis does not read",
            ),
            ("name = 'app'\n", "a literal string"),
            ("name = \"a\\\"b\"\n", "an escape"),
            ("secret-token = 42\n", "any other line"),
            (" \"itoa\"\n", "a dependency out of its array"),
        ];
        for (line, case) in cases {
            let text = lockfile(4).replace(
                "[[package]]\nname = \"local\"\n",
                &format!("[[package]]\nname = \"local\"\n{line}"),
            );

            let error = parse(&text).expect_err(case);

            assert!(
                matches!(error, LockfileError::UnknownLine { .. }),
                "{case}: {error:?}"
            );
            assert!(!error.to_string().contains("secret"), "{case}: {error}");
        }
    }

    #[test]
    fn an_unused_patch_follows_the_rules_of_a_package() {
        let unknown = format!(
            "{}\n[[patch.unused]]\nname = \"unusedpatch\"\nversion = \"0.1.0\"\nsecret-token = 42\n",
            lockfile(4)
        );
        let nameless = format!("{}\n[[patch.unused]]\nversion = \"0.1.0\"\n", lockfile(4));

        let unknown = parse(&unknown).expect_err("should refuse an unknown key in an unused patch");
        let nameless = parse(&nameless).expect_err("should refuse an unused patch with no name");

        assert!(
            matches!(unknown, LockfileError::UnknownLine { .. }),
            "{unknown:?}"
        );
        assert!(!unknown.to_string().contains("secret"), "{unknown}");
        assert!(
            matches!(nameless, LockfileError::MissingKey { key: "name", .. }),
            "{nameless:?}"
        );
    }

    #[test]
    fn a_carriage_return_is_an_unknown_line() {
        let text = lockfile(4).replace('\n', "\r\n");

        assert_eq!(parse(&text), Err(LockfileError::UnknownLine { line: 1 }));
    }

    #[test]
    fn an_unclosed_dependency_array_is_refused() {
        let text = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"itoa\",\n";

        assert!(matches!(
            parse(text),
            Err(LockfileError::UnknownLine { .. })
        ));
    }

    #[test]
    fn a_git_source_is_refused_with_the_source_without_its_credentials() {
        let text = lockfile(4).replace(
            "[[package]]\nname = \"local\"\nversion = \"0.1.0\"\n",
            "[[package]]\nname = \"local\"\nversion = \"0.1.0\"\n\
             source = \"git+https://user:hunter2@github.com/org/local?branch=main#a5377e7d47e8fee2513c9062cb01f155aac4af57\"\n",
        );
        let parsed = parse(&text).expect("should parse: the source is read");

        let error = parsed.crates().expect_err("should refuse a Git source");

        assert_eq!(
            error,
            LockfileError::UnsupportedSource {
                origin: "git+https://github.com/org/local?branch=main#a5377e7d47e8fee2513c9062cb01f155aac4af57".to_owned(),
            }
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }

    #[test]
    fn another_registry_is_refused() {
        for source in [
            "registry+https://example.com/index",
            "sparse+https://index.crates.io/",
            "path+file:///tmp/x",
        ] {
            let text = lockfile(4).replace(
                &format!("version = \"1.0.23\"\nsource = \"{CRATES_IO_SOURCE}\""),
                &format!("version = \"1.0.23\"\nsource = \"{source}\""),
            );

            let error = parse(&text)
                .expect("should parse")
                .crates()
                .expect_err(source);

            assert_eq!(
                error,
                LockfileError::UnsupportedSource {
                    origin: source.to_owned()
                }
            );
        }
    }

    #[test]
    fn a_long_source_is_cut() {
        let source = format!("git+https://example.com/{}", "a".repeat(500));
        let text = lockfile(4).replace(CRATES_IO_SOURCE, &source);

        let error = parse(&text)
            .expect("should parse")
            .crates()
            .expect_err("should refuse the source");

        assert!(error.to_string().len() < 300, "{error}");
    }

    #[test]
    fn packages_of_crates_io_need_a_valid_checksum_name_and_version() {
        let cases = [
            (
                format!("checksum = \"{ITOA}\"\n"),
                String::new(),
                "no checksum",
            ),
            (
                format!("checksum = \"{ITOA}\""),
                "checksum = \"ABC\"".to_owned(),
                "a short checksum",
            ),
            (
                "name = \"itoa\"".to_owned(),
                "name = \"../itoa\"".to_owned(),
                "a name with a path",
            ),
            (
                "version = \"1.0.19\"".to_owned(),
                "version = \"1.0.19/../../x\"".to_owned(),
                "a version with a path",
            ),
        ];
        for (from, to, case) in cases {
            let text = lockfile(4).replacen(&from, &to, 1);

            let error = parse(&text).expect_err(case);

            assert!(
                matches!(error, LockfileError::InvalidPackage { line: 15, .. }),
                "{case}: {error:?}"
            );
        }
    }

    #[test]
    fn a_checksum_without_a_source_is_refused() {
        let text = lockfile(4).replace(
            "name = \"local\"\nversion = \"0.1.0\"\n",
            &format!("name = \"local\"\nversion = \"0.1.0\"\nchecksum = \"{ITOA}\"\n"),
        );

        assert!(matches!(
            parse(&text),
            Err(LockfileError::InvalidPackage { .. })
        ));
    }

    #[test]
    fn a_duplicate_key_or_package_is_refused() {
        let key = lockfile(4).replace("name = \"local\"\n", "name = \"local\"\nname = \"other\"\n");
        let package = format!(
            "{}\n[[package]]\nname = \"itoa\"\nversion = \"1.0.19\"\nsource = \"{CRATES_IO_SOURCE}\"\nchecksum = \"{ITOA}\"\n",
            lockfile(4)
        );
        let version = lockfile(4).replace("version = 4\n", "version = 4\nversion = 4\n");

        assert!(matches!(
            parse(&key),
            Err(LockfileError::DuplicateKey { .. })
        ));
        assert!(matches!(
            parse(&package),
            Err(LockfileError::DuplicatePackage { .. })
        ));
        assert!(matches!(
            parse(&version),
            Err(LockfileError::DuplicateKey { .. })
        ));
    }

    #[test]
    fn a_table_without_a_name_or_a_version_is_refused() {
        let text = lockfile(4).replace("name = \"local\"\n", "");

        assert_eq!(
            parse(&text),
            Err(LockfileError::MissingKey {
                line: 21,
                key: "name"
            })
        );
    }
}
