// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Validates the rubrics of the decision gates and compiles them from YAML to JSON (issue #21).
//!
//! ```text
//! krixis-rubrics [DIR]           writes DIR/<gate>.json from DIR/<gate>.yaml
//! krixis-rubrics --check [DIR]   fails when a DIR/<gate>.json is not the compiled YAML
//! ```
//!
//! `DIR` is `rubrics` by default. `make rubrics` runs the first form from the root of the
//! repository. Exit status: 0 on success, 1 when a JSON is stale (`--check`), 2 when a rubric is
//! invalid or a file cannot be read or written.

use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use krixis_rubrics::{compile_dir, stale};

/// The directory of the rubrics, from the root of the repository.
const DEFAULT_DIR: &str = "rubrics";

fn main() -> ExitCode {
    let mut check = false;
    let mut dir = None;
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--check" => check = true,
            "-h" | "--help" => {
                return report(
                    "usage: krixis-rubrics [--check] [DIR]\n\nCompiles DIR/<gate>.yaml to \
                     DIR/<gate>.json (DIR is `rubrics` by default). With --check, writes nothing \
                     and fails when a JSON is stale.",
                    ExitCode::SUCCESS,
                );
            }
            flag if flag.starts_with('-') => {
                return report(&format!("unknown option {flag}"), ExitCode::from(2));
            }
            path if dir.is_none() => dir = Some(PathBuf::from(path)),
            path => return report(&format!("unexpected argument {path}"), ExitCode::from(2)),
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from(DEFAULT_DIR));

    let compiled = match compile_dir(&dir) {
        Ok(compiled) => compiled,
        Err(error) => return report(&format!("error: {error}"), ExitCode::from(2)),
    };
    if check {
        return match stale(&compiled) {
            Ok(stale) if stale.is_empty() => ExitCode::SUCCESS,
            Ok(stale) => {
                let files = stale
                    .iter()
                    .map(|path| format!("\n  - {}", path.display()))
                    .collect::<String>();
                report(
                    &format!("error: the compiled rubrics are stale, run `make rubrics`:{files}"),
                    ExitCode::from(1),
                )
            }
            Err(error) => report(&format!("error: {error}"), ExitCode::from(2)),
        };
    }
    for rubric in &compiled {
        if let Err(error) = fs::write(&rubric.target, &rubric.json) {
            return report(
                &format!("error: cannot write {}: {error}", rubric.target.display()),
                ExitCode::from(2),
            );
        }
    }
    ExitCode::SUCCESS
}

/// Writes `message` on standard error and returns `code`.
fn report(message: &str, code: ExitCode) -> ExitCode {
    // Nothing is left to report to when standard error is closed.
    let _ignored = writeln!(io::stderr(), "{message}");
    code
}
