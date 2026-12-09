#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

# Fails when a Wasm crate depends, on wasm32-unknown-unknown, on a crate that the specification
# keeps out of the Workers: a regex engine, a YAML parser or a full HTTP client. See
# docs/specification.md, section 11, "Rust as Wasm in a Worker" (issue #21).
#
# Usage: hack/wasm-deps.sh CRATE...
#
# It reads the normal and the build dependencies, which a Worker build compiles, not the dev
# dependencies of the native tests.

set -euo pipefail

readonly target="wasm32-unknown-unknown"

# A crate name as `cargo tree --prefix none` prints it, followed by its version.
# - Regex engines: the Workers match with code of their own (krixis-policy globs, the secret scan
#   in the sandbox).
# - YAML parsers, and krixis-rubrics, which holds one: the build compiles the rubrics to JSON.
# - Full HTTP clients: the Workers call out with the fetch of the runtime only.
readonly forbidden='^(regex|regex-[a-z]+|fancy-regex|onig|pcre2|serde_yaml|serde_yml|serde-saphyr|serde_norway|saphyr|saphyr-parser|granit-parser|yaml-rust|yaml-rust2|unsafe-libyaml|libyml|krixis-rubrics|hyper|hyper-util|reqwest|ureq|isahc|surf|attohttpc) v'

if [[ $# -eq 0 ]]; then
  echo "usage: $0 CRATE..." >&2
  exit 2
fi

status=0
for crate in "$@"; do
  tree="$(cargo tree --locked --quiet --target "${target}" --edges normal,build --prefix none --package "${crate}")"
  found="$(grep -E "${forbidden}" <<<"${tree}" | sort -u || true)"
  if [[ -n "${found}" ]]; then
    echo "error: ${crate} depends on crates that no Worker may hold on ${target}:" >&2
    sed 's/^/  - /' <<<"${found}" >&2
    status=1
  else
    echo "${crate}: no regex engine, YAML parser or full HTTP client"
  fi
done
exit "${status}"
