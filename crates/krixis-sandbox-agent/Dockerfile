# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

# The image of the sandbox Container: krixis-sandbox-agent, Git for the diff, gitleaks for the
# secret scan, and tini as process 1, so that SIGTERM reaches the agent and orphaned processes are
# reaped.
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

FROM docker.io/library/debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

RUN apt-get update \
  && apt-get install --yes --no-install-recommends git tini \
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

USER sandbox
WORKDIR /workspace
# The jobs inherit both. The agent writes the config.toml of this Cargo home, which points Cargo
# to the crates that the control plane fetched (--cargo-home, issue #51).
ENV HOME=/home/sandbox CARGO_HOME=/home/sandbox/.cargo

# wrangler dev reaches only the ports that the image exposes.
EXPOSE 8080

CMD ["/usr/bin/tini", "--", "/usr/local/bin/krixis-sandbox-agent", "--listen", "0.0.0.0:8080", "--workspace", "/workspace", "--state-dir", "/var/lib/krixis-sandbox", "--cargo-home", "/home/sandbox/.cargo"]
