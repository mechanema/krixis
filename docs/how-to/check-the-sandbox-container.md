# How to Check the Sandbox Container Under wrangler dev

## Overview

Use this guide to check the sandbox of a run on your machine, with `wrangler dev` (issues [#52] and [#51]). The run's
Durable Object starts the sandbox Container in a local Docker-compatible engine, reaches `krixis-sandbox-agent` through
`get_tcp_port`, and runs fixed probes: the crate prefetch of a fixed lockfile, the crate directory, a file written and
read back, a command, two egress probes and the patch. Nothing is deployed, and the check needs no Cloudflare account
and no secret.

The crate prefetch covers the whole path of [#51]: the Worker fetches one crate from `static.crates.io`, streams it to
the agent, and the agent unpacks it in the crate directory of the container. Then the check ends with a request from
inside the container to the internet that gets no answer: the container stays offline. Under `wrangler dev`, a TCP
connection to any address opens: an egress sidecar accepts it. So the check reads the answer to an HTTP request, not
the connection. The specification records what the check found, in [Containers](../specification.md#containers) and
[Sandbox Egress](../specification.md#sandbox-egress).

## Prerequisites

- A clone of Krixis that builds, with the `wasm32-unknown-unknown` target. See the
  [tutorial](../tutorials/getting-started.md). The build command of `crates/krixis-worker/wrangler.jsonc` installs
  `worker-build` 0.9.0 with `cargo install` the first time.
- Node.js and npm, for `npx wrangler@4.170.0`, the version that `website/package.json` pins.
- A running Docker-compatible engine with BuildKit, that runs `linux/amd64` images. On an arm64 host, the engine needs
  an emulation of `linux/amd64`, such as the `binfmt` or `rosetta` setting of colima.
- Network access for the first start: npm for wrangler, Docker Hub for the base images and the egress sidecar,
  crates.io for the crates of the agent, and github.com for the gitleaks release of the image. Each call of the smoke
  route then downloads one crate, `itoa` 1.0.19, from `static.crates.io`, through the Worker, not the container.
- Estimated time: 10 minutes the first time, most of it the Rust build of the agent under emulation. Later starts reuse
  the build cache.

The check was run on 2026-12-09 with the versions below. The crate prefetch was checked the same day, on the same
machine:

| Component      | Version                                                                     |
| -------------- | --------------------------------------------------------------------------- |
| wrangler       | 4.170.0, with workerd 1.20261129.1 and miniflare 5.20261129.0-beta          |
| Docker Engine  | 29.5.2 (server), 29.10.1 (client), BuildKit v0.30.0                         |
| colima         | 0.10.3: VM type `vz`, `aarch64`, `binfmt` on, `rosetta` off, 2 CPUs, 2 GiB  |
| Host           | macOS 27.2.1 on arm64 (Apple silicon)                                       |
| Node.js, npm   | 26.14.0, 11.21.3                                                            |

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
#22 naming to docker.io/cloudflare-dev/runobject:<tag> done
...
⎔ Container image(s) ready
...
[wrangler-ProxyWorker:info] Ready on http://127.0.0.1:8787
```

The warning on secrets is expected: leave them missing. On an arm64 host, the build log says
`(This is the expected behaviour if you are running under QEMU)`: the Rust build of the agent runs under emulation. It
took 4 minutes 17 seconds on the machine above.

### 4. Call the Smoke Route

In another terminal:

```shell
curl -sS -X POST http://127.0.0.1:8787/dev/runs/krixis-52-check/sandbox/smoke
```

The route exists because `wrangler.jsonc` sets `KRIXIS_DEV_ROUTES` to `enabled`. It answers `200` with a JSON report,
in about a second once the image is built. The run of 2026-12-09 answered, cut here to the fields that matter:

```text
{
  "container_started_now": true,
  "boot_id": "18efa0cf5a0e73a3-8",
  "prefetch": { "done": { "locked": 1, "held": 0, "fetched": 1, "bytes": 16014 },
                "fetches": [{ "crate": "itoa", "version": "1.0.19", "outcome": "installed", "bytes": 16014 }],
                "error": null },
  "crates": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 }, "stdout": { ... } } },
  "written_path": "smoke/hello.txt",
  "read_back_matches": true,
  "command": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 },
               "stdout": { "content": { "encoding": "utf8", "data": "sandbox\n/workspace\nsmoke\n" }, ... } } },
  "egress_blocked": true,
  "egress_probe": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 0 },
                    "stdout": { "content": { "encoding": "utf8", "data": "connected to 1.1.1.1:443\n" }, ... } } },
  "egress_http_probe": { ..., "state": { "kind": "finished", "end": { "reason": "exited", "code": 1 },
                         "stdout": { "content": { "encoding": "utf8",
                                                  "data": "1.1.1.1:80 closed the connection without an answer\n" }, ... } } },
  "patch": "diff --git a/smoke/hello.txt b/smoke/hello.txt\nnew file mode 100644\n...+written by the run Durable Object\n"
}
```

- `prefetch` is the crate prefetch of a fixed lockfile, which the probes write to the workspace first: one crate,
  `itoa` 1.0.19. The Worker fetched it from `static.crates.io`, checked its SHA-256 against the lockfile while it
  streamed it, and the agent installed it. Step 5 reads what it left in the container.
- `command` ran `id -un; pwd; ls -A` in the container: the user `sandbox`, in `/workspace`, which holds the file just
  written.
- `egress_probe` opened a TCP connection to `1.1.1.1:443`. Under `wrangler dev`, the egress sidecar accepts every TCP
  connection, so this probe connects with internet access off.
- `egress_http_probe` sent a fixed HTTP request to `1.1.1.1:80`, and got no byte back. `egress_blocked` reads it: it is
  `true` only when the probe exits with `1`, no answer.
- `patch` is the change of the workspace since its baseline: the file of the probe. The lockfile is written before the
  baseline, as the seed writes it in a run, so it is not in the patch.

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

### 6. Look at the Containers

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

### 7. Stop wrangler dev and Clean Up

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

- [Containers](../specification.md#containers): what the check found under `wrangler dev`, and what it did not check.
- [Sandbox](../specification.md#sandbox) and [ADR-0002]: why the sandbox starts with `enable_internet(false)`.
- [Sandbox Egress](../specification.md#sandbox-egress) and issue [#51]: the crate prefetch, how a build in the sandbox
  gets its crates.
- [Containers local development]: the Cloudflare guide to `wrangler dev` with Containers.

[#51]: https://github.com/mechanema/krixis/issues/51
[#52]: https://github.com/mechanema/krixis/issues/52
[ADR-0002]: ../adr/0002-agent-loop-in-control-plane.md
[Containers local development]: https://developers.cloudflare.com/containers/guides/local-dev/
