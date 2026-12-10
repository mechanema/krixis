// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The hard gate commands of a managed repository (issue #88): section 7 of the specification,
//! "Hard Gates".
//!
//! A managed repository declares the argv of its format, lint and test hard gates in
//! [`HARD_GATES_PATH`], on its default branch. The loop reads the file once per run, through the
//! GitHub port, at the commit that it seeded the workspace from (issue #7): never from the
//! workspace, which the agent changes. [`parse`] checks it, and each command against the command
//! allowlist of `krixis-policy`. The run keeps the result as [`GateCommands`].
//!
//! The format, in JSON:
//!
//! ```json
//! {
//!   "version": 1,
//!   "format": ["cargo", "fmt", "--all", "--", "--check"],
//!   "lint": ["cargo", "clippy", "--locked", "--all-targets"],
//!   "tests": ["cargo", "test", "--locked"]
//! }
//! ```
//!
//! - JSON, because `serde_json` already builds for the Worker: no YAML parser reaches a Wasm crate
//!   (section 11, "Rust as Wasm in a Worker").
//! - Every key is required, and no other key is accepted. There is no key for the secret scan, nor
//!   for the final diff gate: the sandbox agent fixes the argv and the configuration of the secret
//!   scan (issue #9), and the control plane runs the final diff gate (issue #10).
//! - Each command must be allowed by [`check_command`]. A command that the allowlist denies, or
//!   sends to the tool watchdog for review, makes the file invalid: no watchdog runs at a hard
//!   gate.

use alloc::format;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;

use krixis_core::gate::HardGate;
use krixis_policy::{CommandVerdict, check_command};
use serde::{Deserialize, Serialize};

use crate::redact::JsonError;
use crate::settings::HardGateCommands;

/// The gate file of a managed repository, from the root of the repository.
///
/// The `.krixis` directory is named after Krixis, so that no other tool reads it. The file is one
/// of the built-in forbidden paths of `krixis-policy`: a run cannot change it in its pull request.
pub const HARD_GATES_PATH: &str = ".krixis/hard-gates.json";

/// The version of the format of [`HARD_GATES_PATH`] that the loop reads.
pub const HARD_GATES_VERSION: u32 = 1;

/// The largest gate file, in bytes: 16 KiB.
///
/// The file holds three commands. 16 KiB holds them many times over, and bounds what the loop
/// decodes from the reply of GitHub.
pub const MAX_HARD_GATES_BYTES: u64 = 16 * 1024;

/// What the file holds, as JSON.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HardGatesFile {
    version: u32,
    format: Vec<String>,
    lint: Vec<String>,
    tests: Vec<String>,
}

/// Where the commands of the format, lint and test hard gates of a run come from (issue #88).
///
/// The loop decides it once, after the seed of the workspace, and keeps it with the context of the
/// run, so that a retry and every later wake run the same commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum GateCommands {
    /// The gate file of the managed repository at the base commit of the run: its commands, which
    /// the allowlist allowed.
    Repository(HardGateCommands),
    /// The managed repository has no gate file at the base commit: the commands of the settings
    /// apply.
    Settings,
}

impl GateCommands {
    /// The argv of `gate`: from the gate file of the repository, or from `settings`.
    #[must_use]
    pub fn of<'a>(
        &'a self,
        settings: &'a HardGateCommands,
        gate: HardGate,
    ) -> Option<&'a [String]> {
        match self {
            Self::Repository(commands) => commands.of(gate),
            Self::Settings => settings.of(gate),
        }
    }
}

/// Why a gate file is invalid. No variant quotes the file, except the words of a command that the
/// allowlist refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HardGatesError {
    /// The file is larger than [`MAX_HARD_GATES_BYTES`].
    #[error("the file holds {0} bytes, above the {MAX_HARD_GATES_BYTES} bytes of a gate file")]
    TooLarge(u64),
    /// The file is not JSON, or not of the expected shape.
    #[error(
        "{0}: the file holds the keys `version`, `format`, `lint` and `tests`, and no other, each \
         gate an array of strings"
    )]
    Json(JsonError),
    /// The file has another version.
    #[error("version {0} is not supported: the loop reads version {HARD_GATES_VERSION}")]
    Version(u32),
    /// The allowlist refuses the command of a gate.
    #[error("the command of the {gate:?} hard gate is refused: {reason}")]
    Refused {
        /// The gate.
        gate: HardGate,
        /// Why the allowlist refuses the command.
        reason: String,
    },
}

/// The commands of a gate file: `bytes`, the content of [`HARD_GATES_PATH`] at the base commit.
///
/// # Errors
///
/// Returns a [`HardGatesError`] when the file is too large, is not JSON of the format, has another
/// version, or holds a command that [`check_gate_command`] refuses.
pub fn parse(bytes: &[u8]) -> Result<HardGateCommands, HardGatesError> {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > MAX_HARD_GATES_BYTES {
        return Err(HardGatesError::TooLarge(size));
    }
    let file: HardGatesFile = serde_json::from_slice(bytes)
        .map_err(|error| HardGatesError::Json(JsonError::of(&error)))?;
    if file.version != HARD_GATES_VERSION {
        return Err(HardGatesError::Version(file.version));
    }
    let commands = HardGateCommands {
        format: Some(file.format),
        lint: Some(file.lint),
        tests: Some(file.tests),
    };
    for gate in [HardGate::Format, HardGate::Lint, HardGate::Tests] {
        check_gate_command(gate, commands.of(gate).unwrap_or_default())?;
    }
    Ok(commands)
}

/// Checks the command of `gate` from a gate file against the command allowlist of `krixis-policy`
/// (section 7, "Command Allowlist"): only an allowed command passes.
///
/// The loop calls it when it reads the file, and again right before each command runs.
///
/// # Errors
///
/// Returns [`HardGatesError::Refused`] when the allowlist denies the command, or asks the tool
/// watchdog to review it: no watchdog runs at a hard gate.
pub fn check_gate_command(gate: HardGate, argv: &[String]) -> Result<(), HardGatesError> {
    let reason = match check_command(argv) {
        CommandVerdict::Allow(_) => return Ok(()),
        CommandVerdict::Review(rule) => {
            format!("`{rule}` needs the review of the tool watchdog, which no hard gate asks for")
        }
        CommandVerdict::Deny(denial) => denial.to_string(),
    };
    Err(HardGatesError::Refused { gate, reason })
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;

    use krixis_core::gate::HardGate;
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{GateCommands, HardGatesError, MAX_HARD_GATES_BYTES, check_gate_command, parse};
    use crate::settings::HardGateCommands;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    /// A gate file of version 1, with `lint` as the command of the lint gate.
    fn file(lint: &[&str]) -> Vec<u8> {
        json!({
            "version": 1,
            "format": ["cargo", "fmt", "--all", "--", "--check"],
            "lint": lint,
            "tests": ["cargo", "test", "--locked"],
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_valid_file_gives_the_command_of_each_gate() {
        // Arrange
        let bytes = file(&["cargo", "clippy", "--locked", "--all-targets"]);

        // Act
        let commands = parse(&bytes).expect("the file should be valid");

        // Assert
        assert_eq!(
            commands,
            HardGateCommands {
                format: Some(argv(&["cargo", "fmt", "--all", "--", "--check"])),
                lint: Some(argv(&["cargo", "clippy", "--locked", "--all-targets"])),
                tests: Some(argv(&["cargo", "test", "--locked"])),
            }
        );
    }

    #[test]
    fn a_file_that_is_not_json_of_the_format_is_invalid() {
        let cases: [(&str, &[u8]); 6] = [
            ("not JSON", b"format = [\"cargo\"]"),
            ("truncated", br#"{"version": 1, "format": ["#),
            ("an array", br#"[["cargo", "fmt"]]"#),
            (
                "a missing gate",
                br#"{"version": 1, "format": ["cargo", "fmt"], "lint": ["cargo", "clippy"]}"#,
            ),
            (
                "a gate that is a string",
                br#"{"version": 1, "format": "cargo fmt", "lint": ["cargo", "clippy"], "tests": ["cargo", "test"]}"#,
            ),
            (
                "no version",
                br#"{"format": ["cargo", "fmt"], "lint": ["cargo", "clippy"], "tests": ["cargo", "test"]}"#,
            ),
        ];
        for (case, bytes) in cases {
            let error = parse(bytes).expect_err(case);
            assert!(
                matches!(error, HardGatesError::Json(_)),
                "{case}: {error:?}"
            );
            assert!(
                error
                    .to_string()
                    .contains("`version`, `format`, `lint` and `tests`"),
                "{case}: {error}"
            );
        }
    }

    #[test]
    fn the_file_cannot_name_the_secret_scan_or_any_other_key() {
        for key in ["secret_scan", "final_diff", "env"] {
            let mut value: serde_json::Value =
                serde_json::from_slice(&file(&["cargo", "clippy"])).expect("valid JSON");
            value[key] = json!(["gitleaks", "detect", "--no-git"]);
            let bytes = value.to_string().into_bytes();

            let error = parse(&bytes).expect_err(key);

            assert!(matches!(error, HardGatesError::Json(_)), "{key}: {error:?}");
            assert!(
                !error.to_string().contains("gitleaks"),
                "the error does not quote the file: {error}"
            );
        }
    }

    #[test]
    fn another_version_is_invalid() {
        let mut value: serde_json::Value =
            serde_json::from_slice(&file(&["cargo", "clippy"])).expect("valid JSON");
        value["version"] = json!(2);

        let error = parse(value.to_string().as_bytes()).expect_err("version 2");

        assert_eq!(error, HardGatesError::Version(2));
    }

    #[test]
    fn a_file_above_the_cap_is_refused_before_it_is_read() {
        let mut bytes = file(&["cargo", "clippy"]);
        bytes.resize(
            usize::try_from(MAX_HARD_GATES_BYTES).expect("fits") + 1,
            b' ',
        );

        let error = parse(&bytes).expect_err("too large");

        assert_eq!(error, HardGatesError::TooLarge(MAX_HARD_GATES_BYTES + 1));
    }

    #[test]
    fn a_command_that_the_allowlist_denies_makes_the_file_invalid() {
        // `cargo clippy` denies `--`: the arguments after it go to the compiler, and `-C linker`
        // names a program.
        let cases: [(&[&str], &str); 5] = [
            (
                &["cargo", "clippy", "--", "-D", "warnings"],
                "denies argument \"--\"",
            ),
            (
                &["sh", "-c", "cargo test"],
                "no rule of the command allowlist",
            ),
            (&["/usr/bin/cargo", "test"], "not a bare name"),
            (&[], "names no program"),
            (
                &["cargo", "test", "--config", "build.rustc-wrapper='x'"],
                "denies argument \"--config\"",
            ),
        ];
        for (lint, expected) in cases {
            let error = parse(&file(lint)).expect_err(expected);

            let HardGatesError::Refused { gate, reason } = &error else {
                panic!("{lint:?}: {error:?}");
            };
            assert_eq!(*gate, HardGate::Lint, "{lint:?}");
            assert!(reason.contains(expected), "{lint:?}: {reason}");
        }
    }

    #[test]
    fn a_command_that_needs_review_makes_the_file_invalid() {
        let error = check_gate_command(HardGate::Format, &argv(&["sed", "-n", "p", "Cargo.toml"]))
            .expect_err("sed needs review");

        assert!(
            error.to_string().contains("review of the tool watchdog"),
            "{error}"
        );
    }

    #[test]
    fn the_source_serializes_with_its_name() {
        let commands = parse(&file(&["cargo", "clippy"])).expect("valid");
        let repository = GateCommands::Repository(commands);

        let stored = serde_json::to_value(&repository).expect("serializes");
        let settings = serde_json::to_value(GateCommands::Settings).expect("serializes");

        assert_eq!(stored["source"], json!("repository"));
        assert_eq!(stored["lint"], json!(["cargo", "clippy"]));
        assert_eq!(settings, json!({"source": "settings"}));
        assert_eq!(
            serde_json::from_value::<GateCommands>(stored).expect("reads back"),
            repository
        );
    }

    #[test]
    fn each_gate_runs_the_command_of_its_source() {
        let settings = HardGateCommands {
            format: Some(argv(&["cargo", "fmt"])),
            lint: None,
            tests: Some(argv(&["cargo", "test"])),
        };
        let repository =
            GateCommands::Repository(parse(&file(&["cargo", "clippy"])).expect("valid"));

        assert_eq!(
            repository.of(&settings, HardGate::Lint),
            Some(argv(&["cargo", "clippy"]).as_slice())
        );
        assert_eq!(GateCommands::Settings.of(&settings, HardGate::Lint), None);
        assert_eq!(
            GateCommands::Settings.of(&settings, HardGate::Tests),
            Some(argv(&["cargo", "test"]).as_slice())
        );
        assert_eq!(repository.of(&settings, HardGate::SecretScan), None);
    }
}
