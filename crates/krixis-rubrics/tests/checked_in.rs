// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The rubrics of the repository: each YAML is valid, and each checked-in JSON, which the Workers
//! embed, is the compiled YAML (issue #21).

use std::path::PathBuf;

use krixis_rubrics::{GATES, compile_dir, stale};
use similar_asserts::assert_eq;

/// The `rubrics/` directory at the root of the repository.
fn rubrics_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../rubrics")
}

#[test]
fn every_rubric_of_the_repository_is_valid() {
    let compiled = compile_dir(&rubrics_dir())
        .unwrap_or_else(|error| panic!("the rubrics of the repository should compile: {error}"));

    assert_eq!(
        compiled
            .iter()
            .map(|rubric| rubric.gate)
            .collect::<Vec<_>>(),
        GATES,
        "each gate should have its rubric"
    );
}

#[test]
fn every_checked_in_json_is_the_compiled_yaml() {
    let compiled =
        compile_dir(&rubrics_dir()).expect("the rubrics of the repository should compile");

    let stale = stale(&compiled).expect("the compiled rubrics should be readable");

    assert!(
        stale.is_empty(),
        "these compiled rubrics are not their compiled YAML, run `make rubrics`: {stale:?}"
    );
}
