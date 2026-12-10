# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

# The image of the sandbox Container: krixis-sandbox-agent, Git for the diff, gitleaks for the
# secret scan, the Rust toolchain of the jobs and of the hard gates, and tini as process 1, so that
# SIGTERM reaches the agent and orphaned processes are reaped.
#
# The build context is the root of the repository, as crates/krixis-worker/wrangler.jsonc sets it,
# and its ignore file is the .dockerignore at the root. Cloudflare Containers run linux/amd64
# images:
#
#   docker build --platform linux/amd64 -f crates/krixis-sandbox-agent/Dockerfile .
#
# The image holds no credential. The CMD must match AGENT_ENTRYPOINT in
# crates/krixis-sandbox-client/src/container.rs: a test checks it. The image has no ENTRYPOINT:
# under wrangler dev, the runtime gives the entrypoint of the start options to Docker as the
# command of the container, after the ENTRYPOINT of the image, which then ran twice (issue #52).
# COPY --chown and --chmod need BuildKit, the default builder of Docker since version 23.

FROM docker.io/library/rust:1.99.1-slim-trixie@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7 AS build

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked --package krixis-sandbox-agent --bin krixis-sandbox-agent

# gitleaks v8.30.1 (MIT), the secret scanner of the SecretScan hard gate (issue #9), from its
# release: https://github.com/gitleaks/gitleaks/releases/tag/v8.30.1. The SHA-256 is the one of
# gitleaks_8.30.1_checksums.txt in that release, which the asset digest of GitHub confirms: a
# changed archive fails the build. The scanner needs no network at run time. Keep the version in
# step with GITLEAKS_VERSION in crates/krixis-sandbox-agent/src/scan.rs.
FROM docker.io/library/debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS gitleaks

ADD https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_x64.tar.gz /tmp/gitleaks.tar.gz
RUN echo "551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb  /tmp/gitleaks.tar.gz" \
  | sha256sum --check --strict \
  && tar --extract --gzip --file /tmp/gitleaks.tar.gz --directory /tmp gitleaks LICENSE

# The Rust toolchain of the jobs (issue #82): Rust 1.100.1, the latest stable release on
# 2026-12-10, from its standalone component archives. They are the components of the minimal
# profile of rustup for x86_64 Linux, rustc, cargo and rust-std (its rust-mingw is for Windows
# only), and rustfmt and clippy, which `cargo fmt` and `cargo clippy` of the format and lint hard
# gates run. The SHA-256 of each archive is the one of its .sha256 file on static.rust-lang.org,
# which the hash of the same archive in https://static.rust-lang.org/dist/channel-rust-1.100.1.toml
# confirms: a changed archive fails the build. Every component installs in one prefix, so that
# cargo-clippy finds clippy-driver next to it, and the drivers find librustc_driver in ../lib.
# No rustup: no rust-toolchain.toml of a repository makes it fetch another toolchain offline.
FROM docker.io/library/debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS rust

ADD https://static.rust-lang.org/dist/rustc-1.100.1-x86_64-unknown-linux-gnu.tar.gz /tmp/rust/rustc.tar.gz
ADD https://static.rust-lang.org/dist/cargo-1.100.1-x86_64-unknown-linux-gnu.tar.gz /tmp/rust/cargo.tar.gz
ADD https://static.rust-lang.org/dist/rust-std-1.100.1-x86_64-unknown-linux-gnu.tar.gz /tmp/rust/rust-std.tar.gz
ADD https://static.rust-lang.org/dist/rustfmt-1.100.1-x86_64-unknown-linux-gnu.tar.gz /tmp/rust/rustfmt.tar.gz
ADD https://static.rust-lang.org/dist/clippy-1.100.1-x86_64-unknown-linux-gnu.tar.gz /tmp/rust/clippy.tar.gz
WORKDIR /tmp/rust
RUN printf '%s  %s\n' \
    11c38d8d8e935a7ad871227d51053eb7f8d0a9e3c998b6f500d7ad35eb4120d9 rustc.tar.gz \
    965d154ea193f8f446482b627bf636690923ea05acebc95a54ffc9545065ed96 cargo.tar.gz \
    ceaa1fd4662ec04a1d3008f3d4bfe9f781773ae6e25eedb3419b348a72a9db40 rust-std.tar.gz \
    e73a3fd54bc05f9924f8ba7307409aede3ce58752f70f58582ed6f2e0f44cb16 rustfmt.tar.gz \
    ff6f7b4a63c62382e26d5cf7c85e73d95a53014851086034aa0ed1c0cf815160 clippy.tar.gz \
  | sha256sum --check --strict \
  && for component in rustc cargo rust-std rustfmt clippy; do \
    mkdir "${component}" \
    && tar --extract --gzip --file "${component}.tar.gz" --directory "${component}" --strip-components 1 \
    && "./${component}/install.sh" --prefix=/usr/local/rust --disable-ldconfig \
    || exit 1; \
  done

FROM docker.io/library/debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# rustc links through `cc`, as the official Rust images do: gcc and libc6-dev hold the linker
# driver, the C runtime and the libc to link against.
RUN apt-get update \
  && apt-get install --yes --no-install-recommends git tini gcc libc6-dev \
  && rm -rf /var/lib/apt/lists/*

# An unprivileged user owns the workspace and the state directory of the agent.
RUN useradd --uid 10001 --user-group --create-home --home-dir /home/sandbox --shell /usr/sbin/nologin sandbox \
  && install --directory --owner sandbox --group sandbox /workspace /var/lib/krixis-sandbox

COPY --from=build /src/target/release/krixis-sandbox-agent /usr/local/bin/krixis-sandbox-agent

# The secret scanner and its configuration belong to root, and the sandbox user can change
# neither: the agent checks it before each scan, and passes the configuration with --config.
COPY --from=gitleaks --chown=root:root --chmod=0755 /tmp/gitleaks /usr/local/bin/gitleaks
COPY --from=gitleaks --chown=root:root --chmod=0444 /tmp/LICENSE /usr/share/doc/gitleaks/LICENSE
COPY --chown=root:root --chmod=0444 crates/krixis-sandbox-agent/gitleaks.toml /etc/krixis/gitleaks.toml

# The Rust toolchain belongs to root, and the sandbox user can change none of it: code of a change,
# which runs as that user, cannot replace the cargo or the rustc that a later hard gate runs. The
# COPY keeps the modes of install.sh, and the check fails the build on any entry that root does
# not own or that its group or others can write.
COPY --from=rust --chown=root:root /usr/local/rust /usr/local/rust
RUN unsafe="$(find /usr/local/rust ! -type l \( ! -user root -o ! -group root -o -perm /022 \))" \
  && if [ -n "${unsafe}" ]; then echo "not owned by root, or writable: ${unsafe}" >&2; exit 1; fi

USER sandbox
WORKDIR /workspace
# The jobs inherit all three. The agent writes the config.toml of this Cargo home, which points
# Cargo to the crates that the control plane fetched (--cargo-home, issue #51). PATH puts the
# toolchain first, and the bin directory of the Cargo home last: cargo looks for its external
# subcommands, cargo-fmt and cargo-clippy among them, in that directory before PATH, unless PATH
# lists it (`search_directories` in src/bin/cargo/main.rs of cargo 1.100.1). The sandbox user can
# write there, and must not be able to shadow the cargo-clippy of the lint gate.
ENV HOME=/home/sandbox CARGO_HOME=/home/sandbox/.cargo PATH=/usr/local/rust/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/home/sandbox/.cargo/bin

# wrangler dev reaches only the ports that the image exposes.
EXPOSE 8080

CMD ["/usr/bin/tini", "--", "/usr/local/bin/krixis-sandbox-agent", "--listen", "0.0.0.0:8080", "--workspace", "/workspace", "--state-dir", "/var/lib/krixis-sandbox", "--cargo-home", "/home/sandbox/.cargo"]
