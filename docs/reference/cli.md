# Command-Line Interface Reference

## Overview

The `krixis` command is the command-line tool of Krixis. With no command it prints its name and version. `krixis run
--local` runs one intent through the factory on a local machine, from triage to the patch, without Cloudflare and
without network ([#23]). Intents from the command line, to the factory on Cloudflare, are planned, not implemented: see
[Planned Commands](#planned-commands).

## `krixis`

### Description

Prints the package name and its version on one line, then exits.

### Syntax

```text
krixis
krixis --version
krixis --help
```

### Parameters

- **`--version`**, **`-V`**: prints the same line.
- **`--help`**, **`-h`**: prints the usage.

### Returns

- **Standard output**: one line, `krixis <version>`. `<version>` is the `version` field of `Cargo.toml`.
- **Exit status**: `0`.

### Errors

An unknown argument prints the usage on standard error, and exits with `2`.

### Examples

From a clone, after `make build`:

```shell
./target/debug/krixis
```

```text
krixis 0.3.0
```

---

## `krixis run --local`

**Status**: implemented in [#23]. The run stops at the patch, before the hard gates.

### Description

Runs one intent through the loop of the run's Durable Object, `krixis-orchestrator`, on local implementations of its
ports, and writes the artifacts to a local directory. The [Local Mode](../specification.md#local-mode) section of the
specification describes it.

| Port        | On Cloudflare                      | In local mode                                                       |
| ----------- | ---------------------------------- | ------------------------------------------------------------------- |
| Run storage | SQLite storage of the run's object | One JSON file, `<out>/state/<run_id>.json`, replaced on each commit |
| Artifacts   | R2                                 | Files under `<out>/`, in the R2 layout, each written once           |
| Run index   | D1                                 | One JSON file per run, `<out>/index/<run_id>.json`: the row of D1   |
| Model       | AI Gateway, Anthropic Messages API | The recorded responses of `--responses`, in order                   |
| Decider     | A Decision Model provider          | The mock decider: every answer meets its question, at 0.95          |
| Sandbox     | The Container of the run           | `krixis-sandbox-agent` in the `krixis` process: no isolation        |
| Clock       | `Date::now`                        | The system clock                                                    |

The run goes through `Triage`, `Planning`, `PlanGate` and `Coding`. When the Coder ends its turn, the loop takes the
patch of the iteration, stores it under `runs/<run_id>/context/patch-<iteration>.patch` and runs the final diff gate on
it. The run then enters `HardGates`, and the command stops there: no hard gate runs.

- The format, lint and test gates would need the toolchain of the repository in the sandbox.
- The secret scan needs gitleaks v8.30.1 and its configuration, installed as the sandbox image installs them: owned by
  root, at `/usr/local/bin/gitleaks` and `/etc/krixis/gitleaks.toml`. The sandbox agent of local mode keeps these
  paths and the ownership check. Where they are not installed that way, the scan gives no verdict, and the gate fails
  closed.
- `runs/<run_id>/patches/` stays empty: only `Publishing` stores the final patch there, after every gate.

Local mode never writes to GitHub. The configuration must set `github_writes` to `false`, so the state machine never
sends `WriteGitHub`. The command itself reads no credential and makes no network call: the model replies come from a
file. The commands of the agents are another matter: see [Security](#security).

### Syntax

```text
krixis run --local <INTENT_JSON> --repo <DIR> --config <CONFIG_JSON> --responses <RESPONSES_JSON> --sandbox host --out <DIR>
```

### Parameters

- **`--local`** (required): runs on this machine. It is the only mode.
- **`<INTENT_JSON>`** (required): the intent, as the loop reads it: `run_id`, `title`, `body`, and optionally
  `allowed_paths`, `forbidden_paths` and `overrides`. The [`intent.json`](../specification.md#intentjson) section of
  the specification lists the fields of the production contract. Local mode adds none: the loop ignores the fields it
  does not read.
- **`--repo <DIR>`** (required): the repository to work on. The command copies it into a temporary workspace, which it
  removes at the end: the repository itself is never changed. The copy leaves out every entry named `.git`, as a
  repository tarball does. A symbolic link or a special file in the repository fails the copy.
- **`--config <CONFIG_JSON>`** (required): the local configuration, with three fields, and no other:
  - `requester`: the login recorded as the requester of the run.
  - `run`: the limits and the settings of the run (`RunConfig` of `krixis-core`): `limits` (`budget`,
    `max_duration` in milliseconds, `plan_attempts`, `remediation_rounds`), `retries` (`max`, `delay` in
    milliseconds), `kill_switch_interval`, `clarification_deadline` and `github_writes`, which must be `false`.
  - `settings`: the settings of the loop (`Settings` of `krixis-orchestrator`), the JSON that the Worker reads from
    `KRIXIS_RUN_SETTINGS`. The rubrics are required: a decision gate with no rubric fails its call. The command runs one
    command per wake, whatever `max_commands_per_wake` says, so that it stops right after the patch.
- **`--responses <RESPONSES_JSON>`** (required): a JSON array of Anthropic Messages API responses, served in the order of
  the model calls of the run, whatever the agent. When none is left, the model call fails, and the retries of the run
  apply.
- **`--sandbox host`** (required): where the commands of the agents run. `host` is the only value: the sandbox agent runs
  in the `krixis` process, on the temporary workspace, with no isolation. See [Security](#security).
- **`--out <DIR>`** (required): the output directory. It may hold other runs, but no file of this `run_id`.

### Returns

The output directory holds:

```text
<out>/
  runs/<run_id>/                 the artifacts, in the R2 layout of the specification
    intent.json
    plans/<attempt>.json
    questions/<seq>.json         only when triage returns clarify
    context/patch-<iteration>.patch
    context/output-<command>.txt a tool output above output_limit: the conversation holds its preview
    logs/<command>-<gate>.log    the whole log of a hard gate that fails
  audit/<run_id>/                the audit trail, in the R2 layout of the specification: one hash chain
    decisions/<seq>-<gate>.json  the decision records
    transitions/<revision>.json  one transition record per state change
  state/<run_id>.json            the run storage: state, context, conversations, outbox, schedule, applied events
  index/<run_id>.json            the run index: the row of D1, the state of the run and when it entered it
```

- **Standard output**: what the run did, as below. A run that ends before a patch prints `run <run_id> ended in <state>
  before a patch` instead. Each failed attempt of a command adds a `failed:` line.
- **Standard error**: the warning of `--sandbox host`, then the events of the loop and of the sandbox agent, such as
  each state change and each policy verdict.
- **Exit status**:
  - `0`: the run stopped at a patch that passes the final diff gate, and its audit trail verifies.
  - `1`: the run stopped otherwise: escalated, closed, at a patch that fails the final diff gate, or with an audit trail
    that does not verify.
  - `2`: the command could not run: an invalid command line, an input that does not read or parse, a configuration with
    `github_writes`, an output directory that already holds the run, a repository that does not copy, or a store that
    cannot write.

When the run reaches the patch, the standard output is:

```text
run <run_id> stopped after the patch of iteration <n>, before the hard gates
final diff gate: Pass
patch: <out>/runs/<run_id>/context/patch-<n>.patch
artifacts: <out>/runs/<run_id>
audit trail: <out>/audit/<run_id> (<n> records, intact)
run storage: <out>/state/<run_id>.json
run index: <out>/index/<run_id>.json
```

### Errors

Each error prints `error:` and its causes on standard error, and exits with `2`. Nothing is written for an error found
before the run starts.

- A configuration with `"github_writes": true`: `local mode never writes to GitHub`.
- An output directory that holds `runs/<run_id>/`, `audit/<run_id>/` or `state/<run_id>.json`: artifacts are written
  once, so a second run would keep the first run's files. Choose another directory, or another `run_id`.
- A repository with a symbolic link: the workspace copies no symbolic link.

### Security

`--sandbox host` gives no isolation, and the command says so on standard error before each run:

- The commands that the policy checks allow run on your machine, as your user, with the `PATH`, `HOME`, `LANG`,
  `LC_ALL`, `TZ`, `CARGO_HOME` and `RUSTUP_HOME` of the `krixis` process. They start in the workspace, but can read and
  write anything your user can: the command allowlist checks no path in the arguments, so `cat /etc/hosts` runs.
- They reach the network of your machine. `cargo build`, `cargo test` and `cargo run` are on the allowlist: on a
  repository with dependencies they download crates, and they run the code of the repository, its build scripts and
  its tests. In the Container, the same commands see only the container, with no internet.
- What a command prints goes to the conversation of its agent, kept in `state/<run_id>.json`.
- The file operations of the agents (read, write, diff) stay in the workspace: the sandbox agent resolves each path and
  refuses the paths that leave it, as in the Container.
- The policy checks are those of production: the forbidden paths, `allowed_paths` and the command allowlist. A denied
  call never reaches the sandbox agent.
- The recorded responses decide which commands run. Run only responses you trust.
- No port listens: the command calls the router of the sandbox agent in process, so no other process of the machine
  reaches the agent, which has no authentication.

A Docker container of the sandbox image is not supported yet. See [Local Mode](../specification.md#local-mode).

### Examples

From a clone, run the fixture of the integration tests:

```shell
F=crates/krixis/tests/fixtures/local
./target/debug/krixis run --local "$F/intent.json" --repo "$F/repo" --config "$F/config.json" \
  --responses "$F/responses.json" --sandbox host --out /tmp/krixis-out
```

```text
run krixis-local-greet stopped after the patch of iteration 1, before the hard gates
final diff gate: Pass
patch: /tmp/krixis-out/runs/krixis-local-greet/context/patch-1.patch
artifacts: /tmp/krixis-out/runs/krixis-local-greet
run storage: /tmp/krixis-out/state/krixis-local-greet.json
run index: /tmp/krixis-out/index/krixis-local-greet.json
```

### Requirements

- `git` on the `PATH`: the sandbox agent takes the patch with it.
- A Unix system: the sandbox agent runs each command in its own process group.

### See Also

- [Run an intent locally](../how-to/run-an-intent-locally.md): the steps of one local run.
- [`crates/krixis/tests/cli.rs`](../../crates/krixis/tests/cli.rs) and
  [`crates/krixis/tests/local_run.rs`](../../crates/krixis/tests/local_run.rs): the tests of this command, which run in
  CI without network.

---

## Planned Commands

### Intents from the Command Line

**Status**: open, out of the MVP.

The specification lists a command of the `krixis` tool as one of the three sources of an intent, sent to the factory on
Cloudflare. How the command authenticates is open: [ADR-0003] leaves it to an ADR of its own. The
[roadmap](../roadmap.md#mvp-scope) keeps this trigger out of the MVP.

[#23]: https://github.com/mechanema/krixis/issues/23
[ADR-0003]: ../adr/0003-authorize-triggers-at-ingress.md
