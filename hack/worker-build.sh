#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

# Builds the Worker of the website: the `build.command` of crates/krixis-website/wrangler.jsonc.
#
# Workers Builds runs `wrangler deploy` in an image with no Rust toolchain, and wrangler runs this
# command before it deploys, in its own shell. So the script brings its own toolchain: it loads the
# cargo environment when there is one, and installs rustup with the stable toolchain and the wasm32
# target when `cargo` is still missing, the toolchain that .github/workflows/rust.yml installs. On a
# host that already has a toolchain, it only adds the wasm32 target when it is missing.
#
# worker-build reads the Cargo.toml of the directory it runs in, which must be a package and not
# the virtual manifest of the root, and writes build/ there: wrangler.jsonc names build/index.js.
# So the script moves to the crate, wherever it is called from.

set -euo pipefail

CARGO_ENV="${CARGO_HOME:-${HOME}/.cargo}/env"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="${SCRIPT_DIR}/../crates/krixis-website"
WASM_TARGET="wasm32-unknown-unknown"

# Puts cargo on the PATH when rustup is installed but this shell has not loaded it.
load_cargo_env() {
  if [[ -f "${CARGO_ENV}" ]]; then
    # shellcheck source=/dev/null
    . "${CARGO_ENV}"
  fi
}

load_cargo_env
if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo not found: installing rustup and the stable toolchain"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
    sh -s -- -y --profile minimal --default-toolchain stable --target "${WASM_TARGET}"
  load_cargo_env
fi

# A toolchain that does not come from rustup (a distribution package) has no rustup, and manages
# its own targets. rustup does nothing when the target is already installed.
if command -v rustup >/dev/null 2>&1; then
  rustup target add "${WASM_TARGET}"
fi

cd "${CRATE_DIR}"

# The version that the wrangler.jsonc of the other Workers installs.
cargo install --quiet --locked worker-build@0.9.0
worker-build --release
