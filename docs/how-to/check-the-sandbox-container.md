# How to Check the Sandbox Container Under wrangler dev

## Overview

Use this guide to check the sandbox of a run on your machine, with `wrangler dev` (issues [#52], [#51] and [#82]). The
run's Durable Object starts the sandbox Container in a local Docker-compatible engine, reaches `krixis-sandbox-agent`
through `get_tcp_port`, and runs fixed probes: the crate prefetch of a fixed lockfile, the crate directory, a file
written and read back, a command, the Rust toolchain and the build of a Rust fixture, two egress probes and the patch.
Nothing is deployed, and the check needs no Cloudflare account and no secret.

The crate prefetch covers the whole path of [#51]: the Worker fetches one crate from `static.crates.io`, streams it to
the agent, and the agent unpacks it in the crate directory of the container. The Rust probes of [#82] then build and
test a small library that depends on that crate, offline, with the toolchain of the image, and check it with rustfmt
and Clippy, which the format and lint hard gates of a Rust repository need. Then the check ends with a request from inside the container to the internet that gets
no answer: the container stays offline. Under `wrangler dev`, a TCP
connection to any address opens: an egress sidecar accepts it. So the check reads the answer to an HTTP request, not
the connection. The specification records what the check found, in [Containers](../specification.md#containers) and
[Sandbox Egress](../specification.md#sandbox-egress).

## Prerequisites

- A clone of Krixis that builds, with the `wasm32-unknown-unknown` target. See the
  [tutorial](../tutorials/getting-started.md). The build command of `crates/krixis-worker/wrangler.jsonc` installs
  `worker-build` 0.9.0 with `cargo install` the first time.
- Node.js and npm, for `npx wrangler@4.170.0`, the version that the Makefile pins (`WRANGLER_VERSION`).
- A running Docker-compatible engine with BuildKit, that runs `linux/amd64` images. On an arm64 host, the engine needs
  an emulation of `linux/amd64`, such as the `binfmt` or `rosetta` setting of colima.
- Network access for the first start: npm for wrangler, Docker Hub for the base images and the egress sidecar,
  crates.io for the crates of the agent, github.com for the gitleaks release of the image, `static.rust-lang.org` for
  the 218 MB of archives of the Rust toolchain, and the Debian mirror `deb.debian.org` for Git, tini, gcc and
  libc6-dev. Each call of the smoke
  route then downloads one crate, `itoa` 1.0.19, from `static.crates.io`, through the Worker, not the container.
- Estimated time: 10 minutes the first time, most of it the Rust build of the agent under emulation. Later starts reuse
  the build cache.

The check was run on 2026-12-09 with the versions below. The crate prefetch was checked the same day, on the same
machine. The Rust probes of [#82] ran on 2026-12-10, on the same machine, with the same versions:

| Component      | Version                                                                      |
| -------------- | ---------------------------------------------------------------------------- |
| wrangler       | 4.170.0, with workerd 1.20261129.1 and miniflare 5.20261129.0-beta           |
| Docker Engine  | 29.5.2 (server), 29.10.1 (client), BuildKit v0.30.0                          |
| colima         | 0.10.3: VM type `vz`, `aarch64`, `binfmt` on, `rosetta` off, 2 CPUs, 2 GiB   |
| Host           | macOS 27.2.1 on arm64 (Apple silicon)                                        |
| Node.js, npm   | 26.14.0, 11.21.3                                                             |
| Rust, in image | 1.100.1: rustc and cargo 1.100.1, rustfmt 1.11.0, Clippy 0.1.100, gcc 14.2.0 |

## Steps

### 1. Check the Engine

```shell
docker info --format '{{.OSType}}/{{.Architecture}}, {{.NCPU}} CPUs'
docker buildx ls
```

The first command must answer, and `docker buildx ls` must list `linux/amd64` among the platforms of the running
builder. wrangler 4.170.0 looks for the engine in `WRANGLER_DOCKER_HOST`, then `DOCKER_HOST`, then the current Docker
context, then `/var/run/docker.sock`. With colima, its `colima` context is enough.

### 2. Prepare the Local State

From `crates/krixis-worker`, put the kill switch key and create the table of the run index, both in the local
simulation, as the comments of `wrangler.jsonc` say:

```shell
cd crates/krixis-worker
npx wrangler@4.170.0 kv key put state off --binding KILL_SWITCH --local
npx wrangler@4.170.0 d1 migrations apply krixis-run-index --local
```

The smoke route reads neither, but the rest of the Worker does. Do not create a `.dev.vars` file: the smoke route
needs no secret.

### 3. Start wrangler dev

```shell
npx wrangler@4.170.0 dev --ip 127.0.0.1 --port 8787
```

wrangler builds the Worker, then the image of the sandbox, `crates/krixis-sandbox-agent/Dockerfile`, from the root of
the repository. It builds with `--platform linux/amd64` and sends the Dockerfile on standard input, so BuildKit reads
the `.dockerignore` at the root. It then pulls the image of the egress sidecar, `cloudflare/proxy-everything`. Wait for
these lines:

```text
▲ [WARNING] Missing required secrets: AI_GATEWAY_TOKEN, GITHUB_APP_PRIVATE_KEY. Add them to .dev.vars, .env, or set as environment variables.
...
#36 naming to docker.io/cloudflare-dev/runobject:<tag> done
...
⎔ Container image(s) ready
...
[wrangler:info] Ready on http://127.0.0.1:8787
```

The warning on secrets is expected: leave them missing. On an arm64 host, the build log says
`(This is the expected behaviour if you are running under QEMU)`: the Rust build of the agent runs under emulation. It
took 4 minutes 17 seconds on the machine above, on 2026-12-09, before the image held a Rust toolchain.

With the toolchain of [#82], on 2026-12-10, the same machine built the image with no cache in 6 minutes 1 second:

```shell
time docker build --platform linux/amd64 --no-cache --progress=plain -f crates/krixis-sandbox-agent/Dockerfile .
```

The build of the agent took 5 minutes 42 seconds of it. The stages of the toolchain ran next to it: the download of the
five archives of Rust, a few seconds; their check and their install, 63 seconds; and the `apt-get` step, which now
installs gcc and libc6-dev, 67 seconds. The image grew from 208 MiB to 1,023 MiB once unpacked (`du -sx /` in the
container), 623 MiB of it the toolchain, and from 74 MB to 380 MB compressed (`docker save | wc -c`). With the image
store of containerd, `docker image ls` shows a larger size, close to the sum of both: 292 MB before, 1.47 GB after. A
start of `wrangler dev` that changes nothing reuses the build cache, and shows `CACHED` for each step.

### 4. Call the Smoke Route

In another terminal:

```shell
curl -sS -X POST http://127.0.0.1:8787/dev/runs/krixis-52-check/sandbox/smoke
```

The route exists because `wrangler.jsonc` sets `KRIXIS_DEV_ROUTES` to `enabled`. It answers `200` with a JSON report,
once the image is built. On a new container, the run of 2026-12-10 answered in 9.7 seconds, most of it the build of the
Rust fixture under emulation, and in 4.5 seconds on the same container. It answered, cut here to the fields that
matter:

```text
{
  "container_started_now": true,
  "boot_id": "18efea6354923494-7",
  "prefetch": { "done": { "locked": 1, "held": 0, "fetched": 1, "bytes": 16014 },
                "fetches": [{ "crate": "itoa", "version": "1.0.19", "outcome": "installed", "bytes": 16014 }],
                "error": null },
  "crates": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, "stdout": { ... } } },
  "written_path": "smoke/hello.txt",
  "read_back_matches": true,
  "command": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 },
               "stdout": { "content": { "encoding": "utf8",
                                        "data": "sandbox\n/workspace\n.gitignore\nCargo.lock\nCargo.toml\nsmoke\nsrc\n" },
                           ... } } },
  "rust": { "passed": true,
            "toolchain": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, ... } },
            "build": { ..., "elapsed_ms": 3170, "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, ... } },
            "test": { ..., "elapsed_ms": 2226, "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, ... } },
            "fmt": { ..., "elapsed_ms": 277, "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, ... } },
            "clippy": { ..., "elapsed_ms": 2152, "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, ... } } },
  "egress_blocked": true,
  "egress_probe": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 },
                    "stdout": { "content": { "encoding": "utf8", "data": "connected to 1.1.1.1:443\n" }, ... } } },
  "egress_http_probe": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 1 },
                         "stdout": { "content": { "encoding": "utf8",
                                                  "data": "1.1.1.1:80 closed the connection without an answer\n" }, ... } } },
  "patch": "diff --git a/smoke/hello.txt b/smoke/hello.txt\nnew file mode 100644\n...+written by the run Durable Object\n"
}
```

- `prefetch` is the crate prefetch of a fixed lockfile, which the probes write to the workspace first, with the Rust
  fixture that it locks: one crate, `itoa` 1.0.19. The Worker fetched it from `static.crates.io`, checked its SHA-256
  against the lockfile while it streamed it, and the agent installed it. Step 5 reads what it left in the container.
- `command` ran `id -un; pwd; ls -A` in the container: the user `sandbox`, in `/workspace`, which holds the fixture and
  the file just written.
- `rust` holds the Rust probes, after the prefetch and before the egress probes. Step 6 reads them.
- `egress_probe` opened a TCP connection to `1.1.1.1:443`. Under `wrangler dev`, the egress sidecar accepts every TCP
  connection, so this probe connects with internet access off.
- `egress_http_probe` sent a fixed HTTP request to `1.1.1.1:80`, and got no byte back. `egress_blocked` reads it: it is
  `true` only when the probe exits with `1`, no answer.
- `patch` is the change of the workspace since its baseline: the file of the probe. The fixture and its lockfile are
  written before the baseline, as the seed writes them in a run, so they are not in the patch. The build output, under
  `target/`, is not in it either: the `.gitignore` of the fixture leaves it out.

### 5. Check the Crate Prefetch

The `stdout` of `crates` is the output of a job in the container. It prints the `config.toml` that the agent wrote in
the Cargo home of the jobs, then lists the directory that it names, and the `.cargo-checksum.json` of the crate. The
run of 2026-12-09 printed, cut here:

```text
# Written by the Krixis sandbox agent (issue #51): Cargo reads the crates of the lockfile
# from the crate directory, and never the network.

[source.crates-io]
replace-with = "krixis-crates"

[source.krixis-crates]
directory = "/var/lib/krixis-sandbox/crates"

[net]
offline = true
/var/lib/krixis-sandbox/crates:
itoa-1.0.19

/var/lib/krixis-sandbox/crates/itoa-1.0.19:
.cargo-checksum.json
.cargo_vcs_info.json
...
src
tests
{"files":{},"package":"3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4"}
```

The `package` value is the checksum of `itoa` 1.0.19 in the `Cargo.lock` of Krixis. The terminal of `wrangler dev`
shows one log line for the download, with the run of the route and never a byte of the body. The run of 2026-12-09
called the route with the run `krixis-51-check`:

```text
{"bytes":16014,"crate":"itoa","host":"static.crates.io","krixis":"crate_fetch","outcome":"installed","run":"krixis-51-check","status":null,"version":"1.0.19"}
```

Call the route again within 10 seconds. The container is the same, and already holds the crate: the answer shows
`"held": 1` and `"fetched": 0`, with no download and no log line, as a retry of a run would. After the containers are
gone, a call starts a new container, which fetches the crate again.

The `egress_http_probe` runs after the prefetch, and must still get no answer: the crate came through the Worker, and
the container stayed offline.

### 6. Check the Rust Toolchain and the Build

The `rust` part of the answer holds five jobs, run in this order in the container, as the user `sandbox` ([#82]):

| Job         | Command                                              | What it checks                                                     |
| ----------- | ---------------------------------------------------- | ------------------------------------------------------------------ |
| `toolchain` | A shell script                                       | `PATH`, the programs it finds, their versions, the owner of Rust   |
| `build`     | `cargo build --offline --locked`                     | The fixture builds against the crate of the prefetch               |
| `test`      | `cargo test --offline --locked`                      | Its test runs                                                      |
| `fmt`       | `cargo fmt --all -- --check`                         | rustfmt runs, for a format hard gate                               |
| `clippy`    | `cargo clippy --offline --locked -- -D warnings`     | Clippy runs, for a lint hard gate                                  |

The fixture is a library at the root of the workspace, `krixis-smoke`, with one test and one dependency, `itoa`
1.0.19, and the lockfile that Cargo 1.100.1 writes for it. `passed` is `true` only when each of the five jobs exited
with `0`. The `stdout` of `toolchain`, in the run of 2026-12-10:

```text
PATH=/usr/local/rust/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/home/sandbox/.cargo/bin
/usr/local/rust/bin/cargo
/usr/local/rust/bin/rustc
/usr/local/rust/bin/cargo-fmt
/usr/local/rust/bin/cargo-clippy
/usr/bin/cc
rustc 1.100.1 (20ddd0171 2026-11-25)
cargo 1.100.1 (3acc79c0c 2026-11-05)
rustfmt 1.11.0-stable (20ddd01716 2026-11-25)
clippy 0.1.100 (20ddd01716 2026-11-25)
cc (Debian 14.2.0-19) 14.2.0
root:root 755 /usr/local/rust
root:root 755 /usr/local/rust/bin
root:root 755 /usr/local/rust/bin/cargo
root:root 755 /usr/local/rust/bin/rustc
entries of /usr/local/rust that are not root's, or that others can write: 0
```

The toolchain is the one of the image, in `/usr/local/rust`, and root owns each of its entries: the user `sandbox` can
change none of them. The `bin` directory of the Cargo home comes last in `PATH`, so that a `cargo-clippy` written there
does not replace the one of the toolchain. The `stderr` of `build` shows where the crate came from, and the `stdout`
of `test` the test of the fixture:

```text
   Compiling itoa v1.0.19
   Compiling krixis-smoke v0.1.0 (/workspace)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.13s
```

```text
running 1 test
test tests::formats_with_the_prefetched_crate ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

Cargo built `itoa` from the crate directory: `--offline` and the `net.offline` of the Cargo home leave it no other
source, and `--locked` fails the build if the lockfile must change. On arm64, the `stderr` of each job also holds lines
of `<jemalloc>` about QEMU: they are expected. A second call on the same container rebuilds only `krixis-smoke`, whose
files the probes write again.

The egress probes run after these jobs, and `egress_http_probe` must still get no answer: the build reached no network.

### 7. Look at the Containers

`wrangler dev` removes the containers of an object about 10 seconds after its last response. Call the route, then list
and inspect them in the same command line:

```shell
curl -sS -o /dev/null -X POST http://127.0.0.1:8787/dev/runs/krixis-52-check/sandbox/smoke &&
  docker ps --format '{{.Image}}  {{.Names}}' --filter name=krixis-worker-RunObject &&
  docker ps --format '{{.Names}}' --filter name=krixis-worker-RunObject | grep -v -- '-proxy$' |
  xargs docker inspect --format '{{.HostConfig.NetworkMode}} {{json .Config.Cmd}} {{json .Config.Entrypoint}}'
```

Two containers run: the sandbox, `workerd-<session>-krixis-worker-RunObject-<id>`, from `cloudflare-dev/runobject:<tag>`,
and its sidecar, the same name with `-proxy`, from `cloudflare/proxy-everything`. The inspect line of the sandbox shows
`container:<id of the sidecar>`: it has no network of its own. Then the command of the agent behind `/usr/bin/tini`,
and `null`: the image has no `ENTRYPOINT`.

A second call within these 10 seconds reuses the container: `container_started_now` is `false`, with the same
`boot_id`, and the patch is empty, because the probes record a new baseline before they write the same file again. A
call after the containers are gone starts a new one: `container_started_now` is `true` again, with a new `boot_id` and
an empty workspace.

### 8. Stop wrangler dev and Clean Up

Press `Ctrl+C` in the terminal of `wrangler dev`. Then check what is left:

```shell
docker ps -a --filter name=krixis-worker-RunObject
docker image ls cloudflare-dev/runobject
docker system df
```

No container should be left. The images stay, so that the next start reuses them: one tag per start of
`wrangler dev`, `cloudflare-dev/runobject:<tag>`, and `cloudflare/proxy-everything`. The build cache grows with each
build: the run of 2026-12-09 added 2.3 GB to it. To remove an image, run `docker image rm cloudflare-dev/runobject:<tag>`.

The local state of `wrangler dev` lives in `crates/krixis-worker/.wrangler/`, and the Worker build in
`crates/krixis-worker/build/`. Git ignores both.

## Verify It Works

- `wrangler dev` prints `Ready on http://127.0.0.1:8787`, after `⎔ Container image(s) ready`.
- The smoke route answers `200`, with `"read_back_matches": true` and a `command` that exited with `0`.
- `prefetch` shows `"fetched": 1` and `"error": null` on a new container, and `"held": 1` on a second call to the same
  container. The `crates` job exited with `0`, and its output names `itoa-1.0.19` and its `.cargo-checksum.json`.
- The terminal of `wrangler dev` shows one `crate_fetch` line with `"outcome":"installed"` per download.
- `rust` shows `"passed": true`: the `toolchain` job finds cargo, rustc, cargo-fmt, cargo-clippy and cc, prints Rust
  1.100.1, and counts `0` entries of `/usr/local/rust` that are not root's or that others can write; `build`, `test`,
  `fmt` and `clippy` exited with `0`, and the `stderr` of `build` shows `Compiling itoa v1.0.19`.
- `egress_http_probe` exited with `1`, its output says that the address gave no answer, and `"egress_blocked": true`.
- After `Ctrl+C`, `docker ps -a --filter name=krixis-worker-RunObject` lists no container.

## Troubleshooting

**Problem**: The smoke route answers `502` with `sandbox smoke check failed: cannot reach the sandbox agent: Error:
Container is not listening to port 8080`, and `docker logs` of the sandbox container says
`unexpected argument "/usr/bin/tini"`.
**Solution**: The image has an `ENTRYPOINT` again. `wrangler dev` gives the entrypoint of the start options to Docker
as the command of the container, after the `ENTRYPOINT` of the image, so the agent gets its own command line twice and
exits with `2`. Keep the command of the agent in `CMD` only: a test of `krixis-sandbox-client` checks it.

**Problem**: The same `502`, and the agent logs nothing wrong.
**Solution**: The agent did not listen within the 20 seconds that the Durable Object waits for it, 100 attempts 200
milliseconds apart. Under emulation, a slow host can miss them: call the route again.

**Problem**: `wrangler dev` stops with `Docker build exited with code: 1`, and the build log shows
`linking with cc failed: signal: 11 (SIGSEGV)` under QEMU.
**Solution**: The emulated linker crashed. This happened once in three builds on the machine above, and the next start
built the image. Start `wrangler dev` again. If it keeps failing, more memory for the VM of the engine, or another
emulation, such as `rosetta` in colima, may help: neither was tried.

**Problem**: In `rust`, `build` or `test` exited with `101`, and its `stderr` says ``error: linker `cc` not found``.
**Solution**: The image has no C compiler. rustc links through `cc`: check that the `apt-get install` line of the
Dockerfile installs `gcc` and `libc6-dev`.

**Problem**: In `rust`, a cargo job exited with `101`, and its `stderr` shows `signal: 11, SIGSEGV` from rustc or from
the linker.
**Solution**: The emulated compiler or linker crashed, as the linker of the image build can (see above). Call the route
again within 10 seconds: the container is the same, and Cargo goes on from what it built. If it keeps failing, try more
memory for the VM of the engine.

**Problem**: In `rust`, a cargo job ended with `"reason": "timed_out"`.
**Solution**: The job ran past the 5 minutes that the smoke probes give a cargo command. Under emulation on a slow host,
call the route again within 10 seconds: the container is the same, and Cargo reuses what it built.

**Problem**: In `rust`, `toolchain` exited with `1`, and its output counts entries of `/usr/local/rust` that are not
root's, or that others can write.
**Solution**: The toolchain of the image is not root's alone: code of a change could replace it. The build of the image
checks the same thing, so the image is not the one of the Dockerfile. Rebuild it.

**Problem**: The build fails with `exec format error`.
**Solution**: The engine cannot run `linux/amd64` binaries. Turn on its emulation of `linux/amd64`.

**Problem**: wrangler cannot reach Docker, or fails with an internal error before the build.
**Solution**: Set `DOCKER_HOST`, or `WRANGLER_DOCKER_HOST`, to the socket of your engine ([Containers local development]).

**Problem**: Each start of `wrangler dev` rebuilds the agent, even with no change to the code.
**Solution**: Check that `.dockerignore` is at the root of the repository and leaves out `crates/*/.wrangler/` and
`crates/*/build/`. With it, a start with no change shows `CACHED` for the `cargo build` step.

**Problem**: `prefetch` holds an `error`, such as `cannot fetch the crate itoa 1.0.19: the registry cannot be reached`.
**Solution**: The Worker could not reach `static.crates.io`: check the network of the host, which runs the Worker. An
`error` that says `the registry answered HTTP` gives the status that crates.io answered. Read the `crate_fetch` line in
the terminal of `wrangler dev`: its `outcome` says where the download stopped.

**Problem**: `prefetch` holds `the sandbox did not take it`, or the `crates` job prints `No such file or directory`.
**Solution**: The agent has no crate directory: the image runs it without `--cargo-home`. Check that the `CMD` of the
Dockerfile passes `--cargo-home /home/sandbox/.cargo`: a test of `krixis-sandbox-client` checks that it matches the
entrypoint of the start options.

**Problem**: `"egress_blocked": false`.
**Solution**: The HTTP probe got an answer, or did not run. Read the `end` and the `stdout` of `egress_http_probe`: an
exit code of `0` means that a byte came back from `1.1.1.1:80`, and the container reached the internet. Do not use this
setup for runs until you know why. Any other exit code, a timeout or a signal means that the probe did not run as
expected.

## Related

- [Containers](../specification.md#containers): what the check found under `wrangler dev`, and what it did not check;
  the Rust toolchain of the image ([#82]), why root owns it, and the size of the image against the instance types of
  Cloudflare.
- [Sandbox](../specification.md#sandbox) and [ADR-0002]: why the sandbox starts with `enable_internet(false)`.
- [Sandbox Egress](../specification.md#sandbox-egress) and issue [#51]: the crate prefetch, how a build in the sandbox
  gets its crates.
- [Containers local development]: the Cloudflare guide to `wrangler dev` with Containers.

[#51]: https://github.com/mechanema/krixis/issues/51
[#52]: https://github.com/mechanema/krixis/issues/52
[#82]: https://github.com/mechanema/krixis/issues/82
[ADR-0002]: ../adr/0002-agent-loop-in-control-plane.md
[Containers local development]: https://developers.cloudflare.com/containers/guides/local-dev/
