// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Examples of the forbidden paths: one per entry of the built-in list, the intent's patterns, the
//! overrides, and the case-insensitive file systems.

use krixis_policy::{
    BUILT_IN_FORBIDDEN_PATHS, Case, Denial, ForbiddenPaths, Override, PathVerdict,
};
use similar_asserts::assert_eq;

use super::harness::{lift, matching_entries, path, pattern};

/// The built-in list alone: no pattern of the intent, no override.
fn built_in_only() -> ForbiddenPaths {
    ForbiddenPaths::new::<[&str; 0]>([], [])
}

/// The entry that denies `value`, or `None` when the check does not deny it with the built-in list.
fn denying_entry<'a>(forbidden: &'a ForbiddenPaths, value: &str) -> Option<&'a str> {
    match forbidden.check(&path(value)) {
        PathVerdict::Denied(Denial::BuiltIn(pattern)) => Some(pattern.as_str()),
        PathVerdict::Allowed
        | PathVerdict::Overridden(_)
        | PathVerdict::Denied(
            Denial::Intent(_) | Denial::InvalidPolicy(_) | Denial::InvalidPath(_),
        ) => None,
    }
}

/// The entry of the intent that denies `value`, or `None`.
fn denying_intent<'a>(forbidden: &'a ForbiddenPaths, value: &str) -> Option<&'a str> {
    match forbidden.check(&path(value)) {
        PathVerdict::Denied(Denial::Intent(pattern)) => Some(pattern.as_str()),
        PathVerdict::Allowed
        | PathVerdict::Overridden(_)
        | PathVerdict::Denied(
            Denial::BuiltIn(_) | Denial::InvalidPolicy(_) | Denial::InvalidPath(_),
        ) => None,
    }
}

/// One path per entry of the built-in list, and every entry that matches it, in the order of the
/// list. Matching folds case, so `makefile` and `Makefile` match the same paths.
const EXAMPLES: [(&str, &[&str]); 23] = [
    (".git/config", &[".git/**"]),
    (".gitmodules", &[".gitmodules"]),
    ("src/a/b/.gitattributes", &["**/.gitattributes"]),
    (".github/workflows/ci.yml", &[".github/workflows/**"]),
    ("crates/a/.cargo/config.toml", &["**/.cargo/config.toml"]),
    (".cargo/config", &["**/.cargo/config"]),
    ("rust-toolchain.toml", &["**/rust-toolchain.toml"]),
    ("crates/a/rust-toolchain", &["**/rust-toolchain"]),
    ("crates/a/build.rs", &["**/build.rs"]),
    ("GNUmakefile", &["GNUmakefile"]),
    ("makefile", &["makefile", "Makefile"]),
    ("Makefile", &["makefile", "Makefile"]),
    ("makefile.mak", &["makefile.mak"]),
    (
        "crates/a/.pre-commit-config.yaml",
        &["**/.pre-commit-config.yaml"],
    ),
    (".pre-commit-config.yml", &["**/.pre-commit-config.yml"]),
    ("tools/prek.toml", &["**/prek.toml"]),
    ("CODEOWNERS", &["CODEOWNERS"]),
    (".github/CODEOWNERS", &[".github/CODEOWNERS"]),
    ("docs/CODEOWNERS", &["docs/CODEOWNERS"]),
    ("crates/a/b/Cargo.lock", &["**/Cargo.lock"]),
    ("crates/a/.gitleaks.toml", &["**/.gitleaks.toml"]),
    (".gitleaksignore", &["**/.gitleaksignore"]),
    (".krixis/hard-gates.json", &[".krixis/hard-gates.json"]),
];

#[test]
fn every_built_in_entry_has_an_example() {
    let covered: Vec<&str> = EXAMPLES
        .iter()
        .flat_map(|(_, entries)| entries.iter().copied())
        .collect();
    for entry in BUILT_IN_FORBIDDEN_PATHS {
        assert!(
            covered.contains(&entry),
            "entry {entry:?} should have an example"
        );
    }
}

#[test]
fn each_example_is_denied_by_its_entries() {
    let forbidden = built_in_only();
    for (value, entries) in EXAMPLES {
        assert_eq!(matching_entries(value), entries, "path {value:?}");
        assert_eq!(
            denying_entry(&forbidden, value),
            Some(entries[0]),
            "path {value:?} should be denied by its first entry"
        );
    }
}

#[test]
fn nested_lockfiles_are_denied() {
    let forbidden = built_in_only();
    for value in ["Cargo.lock", "crates/a/Cargo.lock", "a/b/c/d/Cargo.lock"] {
        assert_eq!(
            denying_entry(&forbidden, value),
            Some("**/Cargo.lock"),
            "path {value:?}"
        );
    }
}

#[test]
fn gitattributes_are_denied_at_every_depth() {
    let forbidden = built_in_only();
    for value in [
        ".gitattributes",
        "src/.gitattributes",
        "a/b/c/d/.gitattributes",
    ] {
        assert_eq!(
            denying_entry(&forbidden, value),
            Some("**/.gitattributes"),
            "path {value:?}"
        );
    }
}

#[test]
fn a_git_file_at_the_root_is_denied() {
    // `**` matches zero segments, so `.git/**` matches a `.git` file too: a gitfile points git at
    // another directory.
    assert_eq!(denying_entry(&built_in_only(), ".git"), Some(".git/**"));
}

#[test]
fn prek_configurations_are_denied_at_every_depth() {
    let forbidden = built_in_only();
    for value in [
        ".pre-commit-config.yaml",
        "a/b/.pre-commit-config.yaml",
        "a/.pre-commit-config.yml",
        "prek.toml",
        "a/b/prek.toml",
    ] {
        assert!(
            forbidden.check(&path(value)).is_denied(),
            "path {value:?} should be denied"
        );
    }
}

#[test]
fn other_paths_are_allowed() {
    let forbidden = built_in_only();
    for value in [
        "src/lib.rs",
        "Cargo.toml",
        "crates/a/Makefile",
        "sub/.gitmodules",
        "src/CODEOWNERS",
        ".github/dependabot.yml",
        ".github/actions/setup/action.yml",
        "build.rs.orig",
        "src/build.rs/notes.md",
        ".gitignore",
        ".git-blame-ignore-revs",
        "docs/specification.md",
    ] {
        assert_eq!(
            forbidden.check(&path(value)),
            PathVerdict::Allowed,
            "path {value:?} should be allowed"
        );
    }
}

#[test]
fn case_insensitive_checkouts_are_denied() {
    // On a case-insensitive file system, these paths are `.git/config`, a git hook, a workflow, a
    // lockfile and the root makefile.
    let forbidden = built_in_only();
    let cases = [
        (".GIT/config", ".git/**"),
        (".Git/hooks/pre-commit", ".git/**"),
        (".Github/Workflows/x.yml", ".github/workflows/**"),
        ("crates/a/CARGO.LOCK", "**/Cargo.lock"),
        ("MAKEFILE", "makefile"),
    ];
    for (value, entry) in cases {
        assert_eq!(
            denying_entry(&forbidden, value),
            Some(entry),
            "path {value:?}"
        );
    }
}

#[test]
fn a_pattern_matches_exactly_when_asked() {
    // Case is an argument of matching: the allowed paths of the final diff gate can match exactly.
    let workflows = pattern(".github/workflows/**");
    assert!(!workflows.matches(&path(".Github/workflows/x.yml"), Case::Sensitive));
    assert!(workflows.matches(&path(".Github/workflows/x.yml"), Case::Insensitive));
}

#[test]
fn the_example_intent_adds_to_the_built_in_list() {
    // The example intent of the specification.
    let forbidden = ForbiddenPaths::new(["infra/**", ".github/workflows/**", "Cargo.lock"], []);
    assert!(forbidden.errors().is_empty(), "the intent should be valid");

    assert_eq!(
        denying_intent(&forbidden, "infra/main.tf"),
        Some("infra/**")
    );
    assert_eq!(
        denying_intent(&forbidden, "infra"),
        Some("infra/**"),
        "`infra/**` matches `infra` itself"
    );
    // The built-in list denies them first.
    assert_eq!(
        denying_entry(&forbidden, "Cargo.lock"),
        Some("**/Cargo.lock")
    );
    assert_eq!(
        denying_entry(&forbidden, "crates/a/Cargo.lock"),
        Some("**/Cargo.lock")
    );
    assert_eq!(
        forbidden.check(&path("src/infra/main.tf")),
        PathVerdict::Allowed
    );
}

#[test]
fn intent_patterns_use_every_wildcard() {
    let forbidden = ForbiddenPaths::new(["docs/*.md", "release/v?.txt", "**/secrets/**"], []);
    assert!(forbidden.errors().is_empty(), "the intent should be valid");

    assert_eq!(denying_intent(&forbidden, "docs/a.md"), Some("docs/*.md"));
    assert_eq!(
        forbidden.check(&path("docs/a/b.md")),
        PathVerdict::Allowed,
        "`*` stays inside one segment"
    );
    assert_eq!(
        denying_intent(&forbidden, "release/v1.txt"),
        Some("release/v?.txt")
    );
    assert_eq!(
        forbidden.check(&path("release/v10.txt")),
        PathVerdict::Allowed,
        "`?` matches one character"
    );
    assert_eq!(
        denying_intent(&forbidden, "a/b/secrets/key.pem"),
        Some("**/secrets/**")
    );
    assert_eq!(
        denying_intent(&forbidden, "DOCS/A.MD"),
        Some("docs/*.md"),
        "the intent's list folds case too"
    );
}

#[test]
fn a_path_is_normalized_before_the_check() {
    // The example of section 7, "Final Diff Gate".
    let forbidden = ForbiddenPaths::new(["infra/**"], []);
    assert_eq!(
        forbidden.check_str("src/api/../../infra/x"),
        forbidden.check(&path("infra/x"))
    );
    assert!(forbidden.check_str("src/api/../../infra/x").is_denied());
    assert_eq!(forbidden.check_str("./src/./lib.rs"), PathVerdict::Allowed);
}

#[test]
fn an_override_lifts_its_entry_for_its_path_only() {
    let root = lift("**/Cargo.lock", "Cargo.lock");
    let forbidden = ForbiddenPaths::new::<[&str; 0]>([], [root.clone()]);
    assert!(
        forbidden.errors().is_empty(),
        "the override should be valid"
    );

    assert_eq!(
        forbidden.check(&path("Cargo.lock")),
        PathVerdict::Overridden(vec![&root])
    );
    assert_eq!(
        denying_entry(&forbidden, "crates/a/Cargo.lock"),
        Some("**/Cargo.lock"),
        "a nested lockfile stays denied"
    );
    assert_eq!(
        denying_entry(&forbidden, "CARGO.LOCK"),
        Some("**/Cargo.lock"),
        "the override lifts its exact path only"
    );
}

#[test]
fn an_override_returns_who_and_when() {
    let workflow = lift(".github/workflows/**", ".github/workflows/ci.yml");
    let forbidden = ForbiddenPaths::new::<[&str; 0]>([], [workflow]);

    let PathVerdict::Overridden(overrides) = forbidden.check(&path(".github/workflows/ci.yml"))
    else {
        panic!("the workflow should be overridden");
    };
    let [by] = overrides.as_slice() else {
        panic!("one override should lift the workflow");
    };
    assert_eq!(by.maintainer.as_str(), "maintainer");
    assert_eq!(by.at.0, 1_000);
    assert_eq!(
        denying_entry(&forbidden, ".github/workflows/release.yml"),
        Some(".github/workflows/**"),
        "another workflow stays denied"
    );
}

#[test]
fn an_override_never_lifts_an_intent_pattern() {
    let forbidden = ForbiddenPaths::new(["Cargo.lock"], [lift("**/Cargo.lock", "Cargo.lock")]);
    assert!(forbidden.errors().is_empty(), "the policy should be valid");

    assert_eq!(denying_intent(&forbidden, "Cargo.lock"), Some("Cargo.lock"));
}

/// Paths that several entries match: one override per entry lifts the path, and one override alone
/// leaves it denied by the other entry.
const SHARED: [(&str, &str, &str); 3] = [
    ("Makefile", "makefile", "Makefile"),
    (
        ".github/workflows/build.rs",
        ".github/workflows/**",
        "**/build.rs",
    ),
    (".git/Cargo.lock", ".git/**", "**/Cargo.lock"),
];

#[test]
fn one_override_does_not_lift_a_path_that_another_entry_denies() {
    for (value, first, second) in SHARED {
        assert_eq!(matching_entries(value), [first, second], "path {value:?}");

        let forbidden = ForbiddenPaths::new::<[&str; 0]>([], [lift(second, value)]);
        assert_eq!(
            denying_entry(&forbidden, value),
            Some(first),
            "path {value:?} should stay denied by {first:?}"
        );
        let forbidden = ForbiddenPaths::new::<[&str; 0]>([], [lift(first, value)]);
        assert_eq!(
            denying_entry(&forbidden, value),
            Some(second),
            "path {value:?} should stay denied by {second:?}"
        );
    }
}

#[test]
fn one_override_per_entry_lifts_a_shared_path() {
    for (value, first, second) in SHARED {
        // The overrides come in any order, and the verdict lists them in the order of the list.
        let overrides: [Override; 2] = [lift(second, value), lift(first, value)];
        let forbidden = ForbiddenPaths::new::<[&str; 0]>([], overrides.clone());
        assert!(
            forbidden.errors().is_empty(),
            "the overrides should be valid"
        );

        assert_eq!(
            forbidden.check(&path(value)),
            PathVerdict::Overridden(vec![&overrides[1], &overrides[0]]),
            "path {value:?}"
        );
    }
}
