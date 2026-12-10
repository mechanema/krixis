// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Tests of the crate directory: the installer, the endpoint, and a build of Cargo against what
//! the agent wrote. No test reaches the network: each crate is built here.

use std::collections::VecDeque;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt as _;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use similar_asserts::assert_eq;
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::{CrateConfig, CrateError, CrateLimits, Crates};
use crate::protocol::{self, HeldCrate};
use crate::seed::{BodyChunks, SeedError};
use crate::server::{AgentConfig, AppState, router};

const BOOT_ID: &str = "boot-1";

/// One entry of a test `.crate` file.
enum Item<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
    Link(&'a str, &'a str),
    Raw(tar::EntryType, &'a str),
    Mode(&'a str, u32),
}

/// Writes `name` into the header, byte for byte: the tar crate refuses `..` and absolute paths in
/// `set_path`, and the tests need them.
fn set_name(header: &mut tar::Header, name: &str) {
    let field = &mut header.as_old_mut().name;
    field.fill(0);
    field[..name.len()].copy_from_slice(name.as_bytes());
}

/// A `.crate` file of `items`, as `cargo package` writes one: a gzip tarball of regular files.
fn crate_file(items: &[Item<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for item in items {
        let mut header = tar::Header::new_gnu();
        let (name, data): (&str, &[u8]) = match item {
            Item::File(name, data) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(0o644);
                (name, data)
            }
            Item::Mode(name, mode) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(*mode);
                (name, b"x")
            }
            Item::Dir(name) => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                (name, b"")
            }
            Item::Link(name, target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header
                    .set_link_name(target)
                    .expect("should set the link target");
                (name, b"")
            }
            Item::Raw(kind, name) => {
                header.set_entry_type(*kind);
                header.set_mode(0o644);
                (name, b"")
            }
        };
        set_name(&mut header, name);
        header.set_size(u64::try_from(data.len()).expect("should fit"));
        header.set_cksum();
        builder
            .append(&header, data)
            .expect("should append the entry");
    }
    let tar = builder.into_inner().expect("should finish the tarball");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar).expect("should compress");
    encoder.finish().expect("should finish the gzip stream")
}

/// The `.crate` file of a library `name` at `version`, whose `lib.rs` is `source`.
fn library(name: &str, version: &str, source: &str) -> Vec<u8> {
    let top = format!("{name}-{version}");
    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n"
    );
    crate_file(&[
        Item::File(&format!("{top}/Cargo.toml"), manifest.as_bytes()),
        Item::File(&format!("{top}/src/lib.rs"), source.as_bytes()),
    ])
}

fn checksum(body: &[u8]) -> String {
    protocol::lower_hex(Sha256::digest(body).as_slice())
}

/// A body in chunks of 7 bytes, so that a crate spans several chunks.
struct Chunks(VecDeque<Result<Vec<u8>, String>>);

impl Chunks {
    fn of(body: &[u8]) -> Self {
        Self(body.chunks(7).map(|chunk| Ok(chunk.to_vec())).collect())
    }

    fn cut(body: &[u8]) -> Self {
        let mut chunks = Self::of(&body[..body.len() / 2]);
        chunks
            .0
            .push_back(Err("the connection was reset".to_owned()));
        chunks
    }
}

impl BodyChunks for Chunks {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>> {
        self.0.pop_front()
    }
}

/// A crate directory and a Cargo home in temporary directories.
struct Fixture {
    _dirs: TempDir,
    state_dir: PathBuf,
    config: CrateConfig,
}

impl Fixture {
    fn new() -> Self {
        Self::with(CrateLimits::default())
    }

    fn with(limits: CrateLimits) -> Self {
        let dirs = tempfile::tempdir().expect("should create a directory");
        let state_dir = dirs.path().join("state");
        fs::create_dir_all(&state_dir).expect("should create the state directory");
        let config = CrateConfig {
            directory: state_dir.join("crates"),
            cargo_home: dirs.path().join("cargo-home"),
            limits,
        };
        Self {
            _dirs: dirs,
            state_dir,
            config,
        }
    }

    fn crates(&self) -> Crates {
        Crates::new(
            &self.state_dir,
            Some(self.config.clone()),
            Arc::from(BOOT_ID),
        )
        .expect("should create the crate directory")
    }

    fn entries(&self) -> Vec<String> {
        let mut names: Vec<String> = match fs::read_dir(&self.config.directory) {
            Ok(entries) => entries
                .map(|entry| {
                    entry
                        .expect("should list")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        names
    }
}

async fn install(
    crates: &Crates,
    name: &str,
    version: &str,
    body: &[u8],
) -> Result<protocol::CrateResponse, CrateError> {
    crates
        .install(name, version, &checksum(body), &mut Chunks::of(body))
        .await
}

#[tokio::test]
async fn a_crate_is_unpacked_with_its_checksum_and_the_cargo_home_points_to_it() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let body = library("demo", "1.2.3", "pub fn answer() -> u32 { 42 }\n");
    let sum = checksum(&body);

    let response = install(&crates, "demo", "1.2.3", &body)
        .await
        .expect("should install the crate");

    assert_eq!(response.boot_id, BOOT_ID);
    assert_eq!(response.directory, "demo-1.2.3");
    assert_eq!(response.checksum, sum);
    assert_eq!(
        response.bytes,
        u64::try_from(body.len()).expect("should fit")
    );
    assert!(!response.held, "the first copy is not held yet");
    let directory = fixture.config.directory.join("demo-1.2.3");
    assert_eq!(
        fs::read_to_string(directory.join("src/lib.rs")).expect("should read the source"),
        "pub fn answer() -> u32 { 42 }\n"
    );
    assert_eq!(
        fs::read_to_string(directory.join(".cargo-checksum.json")).expect("should read it"),
        format!(r#"{{"files":{{}},"package":"{sum}"}}"#)
    );
    let config = fs::read_to_string(fixture.config.cargo_home.join("config.toml"))
        .expect("should write the config of the Cargo home");
    assert!(config.contains("[source.crates-io]\nreplace-with = \"krixis-crates\"\n"));
    assert!(config.contains(&format!(
        "[source.krixis-crates]\ndirectory = \"{}\"\n",
        fixture.config.directory.display()
    )));
    assert!(config.contains("[net]\noffline = true\n"));
    assert!(
        !fixture.state_dir.join("crates-staging").exists(),
        "the staging is removed"
    );
}

#[tokio::test]
async fn the_listing_names_each_crate_held_with_its_checksum() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let first = library("zeta", "0.1.0", "");
    let second = library("alpha", "2.0.0-rc.1", "");
    install(&crates, "zeta", "0.1.0", &first)
        .await
        .expect("should install");
    install(&crates, "alpha", "2.0.0-rc.1", &second)
        .await
        .expect("should install");

    let listing = crates.list().await.expect("should list");

    assert_eq!(listing.boot_id, BOOT_ID);
    assert_eq!(
        listing.crates,
        Vec::from([
            HeldCrate {
                directory: "alpha-2.0.0-rc.1".to_owned(),
                checksum: checksum(&second),
            },
            HeldCrate {
                directory: "zeta-0.1.0".to_owned(),
                checksum: checksum(&first),
            },
        ])
    );
}

#[tokio::test]
async fn an_empty_crate_directory_lists_nothing() {
    let fixture = Fixture::new();

    let listing = fixture.crates().list().await.expect("should list");

    assert_eq!(listing.crates, Vec::new());
}

#[tokio::test]
async fn the_same_crate_again_is_held_and_left_as_it_is() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let body = library("demo", "1.0.0", "");
    install(&crates, "demo", "1.0.0", &body)
        .await
        .expect("should install");

    let again = install(&crates, "demo", "1.0.0", &body)
        .await
        .expect("should answer the crate again");

    assert!(again.held, "the crate directory holds it already");
    assert_eq!(fixture.entries(), Vec::from(["demo-1.0.0".to_owned()]));
}

#[tokio::test]
async fn another_crate_of_the_same_name_and_version_is_a_conflict() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    install(&crates, "demo", "1.0.0", &library("demo", "1.0.0", ""))
        .await
        .expect("should install");

    let error = install(
        &crates,
        "demo",
        "1.0.0",
        &library("demo", "1.0.0", "// other\n"),
    )
    .await
    .expect_err("should refuse a second copy with another checksum");

    assert!(matches!(error, CrateError::Conflict { .. }), "{error:?}");
}

#[tokio::test]
async fn a_body_that_does_not_hash_to_the_checksum_is_refused_before_any_unpacking() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let body = library("demo", "1.0.0", "");
    let wrong = checksum(b"another crate");

    let error = crates
        .install("demo", "1.0.0", &wrong, &mut Chunks::of(&body))
        .await
        .expect_err("should refuse the crate");

    let CrateError::ChecksumMismatch { expected, actual } = &error else {
        panic!("should be a checksum mismatch: {error:?}");
    };
    assert_eq!(expected, &wrong);
    assert_eq!(actual, &checksum(&body));
    assert_eq!(fixture.entries(), Vec::<String>::new());
    assert!(!fixture.state_dir.join("crates-staging").exists());
}

#[tokio::test]
async fn a_cut_body_is_refused() {
    let fixture = Fixture::new();
    let body = library("demo", "1.0.0", "");

    let error = fixture
        .crates()
        .install("demo", "1.0.0", &checksum(&body), &mut Chunks::cut(&body))
        .await
        .expect_err("should refuse a cut body");

    assert!(
        matches!(error, CrateError::Archive(SeedError::Body(_))),
        "{error:?}"
    );
    assert_eq!(fixture.entries(), Vec::<String>::new());
}

#[tokio::test]
async fn unsafe_entries_are_refused_and_leave_the_crate_directory_empty() {
    let cases: Vec<(&str, Vec<u8>)> = Vec::from([
        (
            "absolute path",
            crate_file(&[Item::File("/etc/passwd", b"x")]),
        ),
        (
            "dot-dot",
            crate_file(&[Item::File("demo-1.0.0/../../escape.rs", b"x")]),
        ),
        (
            "another top-level directory",
            crate_file(&[Item::File("other-1.0.0/src/lib.rs", b"x")]),
        ),
        (
            "a second top-level directory",
            crate_file(&[
                Item::File("demo-1.0.0/src/lib.rs", b"x"),
                Item::File("other-1.0.0/src/lib.rs", b"x"),
            ]),
        ),
        (
            "symbolic link",
            crate_file(&[
                Item::File("demo-1.0.0/src/lib.rs", b"x"),
                Item::Link("demo-1.0.0/src/link.rs", "lib.rs"),
            ]),
        ),
        (
            "hard link",
            crate_file(&[
                Item::File("demo-1.0.0/src/lib.rs", b"x"),
                Item::Raw(tar::EntryType::Link, "demo-1.0.0/src/hard.rs"),
            ]),
        ),
        (
            "device file",
            crate_file(&[Item::Raw(tar::EntryType::Char, "demo-1.0.0/dev")]),
        ),
        (
            "git directory",
            crate_file(&[Item::File("demo-1.0.0/.git/config", b"x")]),
        ),
        (
            "setuid mode",
            crate_file(&[Item::Mode("demo-1.0.0/run.sh", 0o4755)]),
        ),
        (
            "checksum file of its own",
            crate_file(&[
                Item::File("demo-1.0.0/src/lib.rs", b"x"),
                Item::File("demo-1.0.0/.cargo-checksum.json", b"{}"),
            ]),
        ),
        (
            "no file",
            crate_file(&[Item::Dir("demo-1.0.0/"), Item::Dir("demo-1.0.0/src/")]),
        ),
        ("not a gzip tarball", b"not a crate".to_vec()),
    ]);
    for (case, body) in cases {
        let fixture = Fixture::new();

        let error = install(&fixture.crates(), "demo", "1.0.0", &body)
            .await
            .expect_err(case);

        assert!(
            matches!(error, CrateError::Archive(SeedError::InvalidArchive(_))),
            "{case}: {error:?}"
        );
        assert_eq!(fixture.entries(), Vec::<String>::new(), "{case}");
    }
}

#[tokio::test]
async fn each_cap_of_a_crate_refuses_it() {
    let body = library("demo", "1.0.0", &"// filler\n".repeat(2_000));
    let size = u64::try_from(body.len()).expect("should fit");
    let caps = [
        (
            "archive bytes",
            CrateLimits {
                max_archive_bytes: size - 1,
                ..CrateLimits::default()
            },
        ),
        (
            "unpacked bytes",
            CrateLimits {
                max_unpacked_bytes: 4_096,
                ..CrateLimits::default()
            },
        ),
        (
            "entries",
            CrateLimits {
                max_entries: 1,
                ..CrateLimits::default()
            },
        ),
        (
            "unpacked bytes of every crate",
            CrateLimits {
                max_total_unpacked_bytes: 4_096,
                ..CrateLimits::default()
            },
        ),
    ];
    for (case, limits) in caps {
        let fixture = Fixture::with(limits);

        let error = install(&fixture.crates(), "demo", "1.0.0", &body)
            .await
            .expect_err(case);

        assert!(
            matches!(error, CrateError::Archive(SeedError::TooLarge(_))),
            "{case}: {error:?}"
        );
        assert_eq!(fixture.entries(), Vec::<String>::new(), "{case}");
    }
}

#[tokio::test]
async fn the_unpacked_bytes_add_up_across_crates() {
    let source = "// filler\n".repeat(150);
    let fixture = Fixture::with(CrateLimits {
        max_total_unpacked_bytes: 5_000,
        ..CrateLimits::default()
    });
    let crates = fixture.crates();
    install(
        &crates,
        "first",
        "1.0.0",
        &library("first", "1.0.0", &source),
    )
    .await
    .expect("should take the first crate");

    let error = install(
        &crates,
        "second",
        "1.0.0",
        &library("second", "1.0.0", &source),
    )
    .await
    .expect_err("should refuse the second crate");

    assert!(
        error
            .to_string()
            .contains("the crates of this boot unpack to more than 5000 bytes"),
        "{error}"
    );
}

#[tokio::test]
async fn names_versions_and_checksums_that_krixis_does_not_take_are_refused() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let body = library("demo", "1.0.0", "");
    let sum = checksum(&body);

    for (name, version, checksum) in [
        ("../demo", "1.0.0", sum.as_str()),
        ("demo", "1.0.0/..", sum.as_str()),
        ("demo", "1.0.0", "ABC"),
    ] {
        let error = crates
            .install(name, version, checksum, &mut Chunks::of(&body))
            .await
            .expect_err("should refuse the request");

        assert!(
            matches!(error, CrateError::InvalidRequest(_)),
            "{name} {version}: {error:?}"
        );
    }
    assert_eq!(fixture.entries(), Vec::<String>::new());
}

#[tokio::test]
async fn a_config_of_the_cargo_home_with_other_content_is_never_overwritten() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.config.cargo_home).expect("should create the Cargo home");
    let path = fixture.config.cargo_home.join("config.toml");
    fs::write(&path, "[net]\ngit-fetch-with-cli = true\n").expect("should write");

    let error = install(
        &fixture.crates(),
        "demo",
        "1.0.0",
        &library("demo", "1.0.0", ""),
    )
    .await
    .expect_err("should refuse to overwrite the config");

    assert!(matches!(error, CrateError::ForeignConfig(_)), "{error:?}");
    assert_eq!(
        fs::read_to_string(&path).expect("should read"),
        "[net]\ngit-fetch-with-cli = true\n"
    );
    assert_eq!(fixture.entries(), Vec::<String>::new());
}

#[tokio::test]
async fn an_agent_without_a_crate_directory_takes_no_crate() {
    let dirs = tempfile::tempdir().expect("should create a directory");
    let crates =
        Crates::new(dirs.path(), None, Arc::from(BOOT_ID)).expect("should create the crates");
    let body = library("demo", "1.0.0", "");

    let installed = install(&crates, "demo", "1.0.0", &body).await;
    let listed = crates.list().await;

    assert!(
        matches!(installed, Err(CrateError::Disabled)),
        "{installed:?}"
    );
    assert!(matches!(listed, Err(CrateError::Disabled)), "{listed:?}");
}

/// The router of an agent whose crate directory is that of `fixture`.
fn agent(fixture: &Fixture, workspace: &Path) -> axum::Router {
    let state = AppState::new(AgentConfig {
        workspace: workspace.to_path_buf(),
        state_dir: fixture.state_dir.clone(),
        crates: Some(fixture.config.clone()),
        ..AgentConfig::default()
    })
    .expect("should build the state");
    router(state)
}

async fn post_crate(router: &axum::Router, path: &str, body: Vec<u8>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", protocol::ARCHIVE_CONTENT_TYPE)
        .body(Body::from(body))
        .expect("should build the request");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("should answer");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("should read the body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).expect("should be JSON"),
    )
}

#[tokio::test]
async fn the_endpoint_refuses_a_body_with_another_checksum() {
    let fixture = Fixture::new();
    let workspace = tempfile::tempdir().expect("should create the workspace");
    let router = agent(&fixture, workspace.path());
    let body = library("demo", "1.0.0", "");
    let path = protocol::crate_path("demo", "1.0.0", &checksum(b"another crate"));

    let (status, answer) = post_crate(&router, &path, body).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["code"], "checksum_mismatch");
    assert_eq!(fixture.entries(), Vec::<String>::new());
}

#[tokio::test]
async fn the_endpoint_refuses_an_unsafe_archive_path() {
    let fixture = Fixture::new();
    let workspace = tempfile::tempdir().expect("should create the workspace");
    let router = agent(&fixture, workspace.path());
    let body = crate_file(&[Item::File("demo-1.0.0/../../../escape.rs", b"x")]);
    let path = protocol::crate_path("demo", "1.0.0", &checksum(&body));

    let (status, answer) = post_crate(&router, &path, body).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["code"], "invalid_archive");
    assert_eq!(fixture.entries(), Vec::<String>::new());
    assert!(
        fs::read_dir(workspace.path())
            .expect("should list the workspace")
            .next()
            .is_none(),
        "nothing reaches the workspace"
    );
}

#[tokio::test]
async fn the_endpoint_installs_then_lists_a_crate_with_a_build_version() {
    let fixture = Fixture::new();
    let workspace = tempfile::tempdir().expect("should create the workspace");
    let router = agent(&fixture, workspace.path());
    let body = library("demo", "1.0.0+build.5", "");
    let sum = checksum(&body);

    let (status, answer) = post_crate(
        &router,
        &protocol::crate_path("demo", "1.0.0+build.5", &sum),
        body,
    )
    .await;
    let listing = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(protocol::CRATES)
                .body(Body::empty())
                .expect("should build the request"),
        )
        .await
        .expect("should answer");

    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["directory"], "demo-1.0.0+build.5");
    assert_eq!(listing.status(), StatusCode::OK);
    let bytes = listing
        .into_body()
        .collect()
        .await
        .expect("should read the body")
        .to_bytes();
    let listing: Value = serde_json::from_slice(&bytes).expect("should be JSON");
    assert_eq!(listing["crates"][0]["directory"], "demo-1.0.0+build.5");
    assert_eq!(listing["crates"][0]["checksum"], sum.as_str());
}

/// Runs Cargo as `cargo test` runs it, isolated from the environment of the developer: its own
/// Cargo home and target directory, no flag that the outer build set, and plain output that the
/// test can match even when the outer build forces colors, as CI does.
fn cargo(
    directory: &Path,
    cargo_home: &Path,
    target: &Path,
    args: &[&str],
) -> std::process::Output {
    let program = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    Command::new(program)
        .args(args)
        .current_dir(directory)
        .env("CARGO_HOME", cargo_home)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_NET_OFFLINE")
        .env_remove("CARGO_REGISTRIES_CRATES_IO_PROTOCOL")
        .output()
        .expect("should run cargo")
}

#[tokio::test]
async fn cargo_builds_offline_and_locked_against_the_crate_directory_that_the_agent_wrote() {
    let fixture = Fixture::new();
    let crates = fixture.crates();
    let leaf = library(
        "krixis-fixture-leaf",
        "0.1.0",
        "pub fn answer() -> u32 { 42 }\n",
    );
    // A dependency of another target: Cargo needs it in the directory source all the same.
    let other = library("krixis-fixture-other", "1.0.0", "pub fn unused() {}\n");
    for (name, version, body) in [
        ("krixis-fixture-leaf", "0.1.0", &leaf),
        ("krixis-fixture-other", "1.0.0", &other),
    ] {
        install(&crates, name, version, body)
            .await
            .expect("should install the fixture crate");
    }
    let project = tempfile::tempdir().expect("should create the project");
    fs::create_dir_all(project.path().join("src")).expect("should create src");
    fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nkrixis-fixture-leaf = \"0.1.0\"\n\n\
         [target.'cfg(target_os = \"none\")'.dependencies]\nkrixis-fixture-other = \"1.0.0\"\n",
    )
    .expect("should write the manifest");
    fs::write(
        project.path().join("src/main.rs"),
        "fn main() {\n    assert_eq!(krixis_fixture_leaf::answer(), 42);\n}\n",
    )
    .expect("should write the source");
    let source = "registry+https://github.com/rust-lang/crates.io-index";
    fs::write(
        project.path().join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\n\
             # It is not intended for manual editing.\nversion = 4\n\n\
             [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"krixis-fixture-leaf\",\n \"krixis-fixture-other\",\n]\n\n\
             [[package]]\nname = \"krixis-fixture-leaf\"\nversion = \"0.1.0\"\nsource = \"{source}\"\nchecksum = \"{}\"\n\n\
             [[package]]\nname = \"krixis-fixture-other\"\nversion = \"1.0.0\"\nsource = \"{source}\"\nchecksum = \"{}\"\n",
            checksum(&leaf),
            checksum(&other),
        ),
    )
    .expect("should write the lockfile");
    let target = tempfile::tempdir().expect("should create the target directory");

    let build = cargo(
        project.path(),
        &fixture.config.cargo_home,
        target.path(),
        &["build", "--offline", "--locked"],
    );

    let log = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "cargo build failed: {log}");
    assert!(
        log.contains("Compiling krixis-fixture-leaf v0.1.0"),
        "the crate should come from the crate directory: {log}"
    );
}
