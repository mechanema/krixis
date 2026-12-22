#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

# Builds each Worker with the build command of its wrangler.jsonc, measures its Wasm module and its
# JavaScript shim, raw and gzip, and fails when a Wasm module is above its budget. See
# docs/specification.md, section 11, "Rust as Wasm in a Worker", "Bundle size" (issue #21).
#
# Usage: hack/wasm-size.sh
#
# Writes a Markdown table on standard output, and appends it to the job summary of GitHub Actions
# when GITHUB_STEP_SUMMARY is set. Runs no wrangler command and calls no Cloudflare API.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly root
readonly workers=(krixis-worker krixis-ingress krixis-website)

# The budget of the Wasm module of a Worker, in bytes, as the specification sets it.
budget() {
  case "$1" in
  # 3 MiB.
  krixis-worker) echo 3145728 ;;
  # 1 MiB.
  krixis-ingress) echo 1048576 ;;
  # 1 MiB.
  krixis-website) echo 1048576 ;;
  *)
    echo "error: $1 has no budget" >&2
    return 1
    ;;
  esac
}

# The build command of a wrangler.jsonc: the one "command" key of the file, under "build".
build_command() {
  local config="$1" commands
  commands="$(sed -n 's/^[[:space:]]*"command":[[:space:]]*"\(.*\)"[[:space:]]*,\{0,1\}[[:space:]]*$/\1/p' "${config}")"
  if [[ -z "${commands}" || "$(wc -l <<<"${commands}")" -ne 1 ]]; then
    echo "error: ${config} should hold one build command" >&2
    return 1
  fi
  printf '%s\n' "${commands}"
}

status=0
rows=()
for worker in "${workers[@]}"; do
  dir="${root}/crates/${worker}"
  command="$(build_command "${dir}/wrangler.jsonc")"
  limit="$(budget "${worker}")"
  echo "[${worker}] ${command}" >&2
  # As wrangler does: the command of build.command, run by a shell in the directory of the config.
  (cd "${dir}" && sh -c "${command}") >&2
  for file in index_bg.wasm index.js; do
    path="${dir}/build/${file}"
    if [[ ! -f "${path}" ]]; then
      echo "error: the build of ${worker} wrote no build/${file}" >&2
      exit 1
    fi
    bytes="$(wc -c <"${path}" | tr -d '[:space:]')"
    gzip_bytes="$(gzip -9 -c "${path}" | wc -c | tr -d '[:space:]')"
    shown_limit="-"
    if [[ "${file}" == index_bg.wasm ]]; then
      shown_limit="${limit}"
      if ((bytes > limit)); then
        echo "error: the Wasm module of ${worker} is ${bytes} bytes, above its budget of ${limit} bytes" >&2
        status=1
      fi
    fi
    rows+=("| ${worker} | \`${file}\` | ${bytes} | ${gzip_bytes} | ${shown_limit} |")
  done
done

table="$(
  echo "### Worker bundle size"
  echo
  echo "| Worker | File | Bytes | Gzip bytes | Budget |"
  echo "| --- | --- | ---: | ---: | ---: |"
  printf '%s\n' "${rows[@]}"
)"
echo "${table}"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  echo "${table}" >>"${GITHUB_STEP_SUMMARY}"
fi
exit "${status}"
