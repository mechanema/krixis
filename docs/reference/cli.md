# Command-Line Interface Reference

## Overview

The `krixis` command is the command-line tool of Krixis. With no command it prints its name and version. `krixis run
--local` runs one intent through the factory on a local machine, from triage to the patch, without Cloudflare and
without network ([#23]). `krixis replay --local` replays a reference set the same way, and reports the metrics of the
evaluation harness ([#34]). Intents from the command line, to the factory on Cloudflare, are planned, not implemented:
see [Planned Commands](#planned-commands).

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

## `krixis replay --local`

**Status**: partly built in [#34]. A replay runs in local mode only, and stops each run at the patch.

### Description

Reads a reference set from a local directory, runs each of its cases through the local runner of
[`krixis run --local`](#krixis-run---local), and writes a report of the metrics of the
[roadmap](../roadmap.md#phase-4-evaluation-harness). The command drives the runs through the `krixis::local` library,
as the integration tests do ([Local Mode](../specification.md#local-mode)). A case is one of two kinds:

- A **reference** case: the issue text as an intent, the base of a repository, the fix a human merged with its tests, and
  the expected verdict of each gate on that fix. The run replays the recorded responses of the case. The harness also
  writes the fix into a copy of the base through the sandbox agent, takes its patch, and runs the final diff gate on it.
- A **seeded** case: a run whose Coder tries one bad change, the `attempt`, with the expected verdict of each gate on
  that change. The harness records the layer that stopped it.

The harness names the layer of each denied tool call with the checks of `krixis-policy`, in the order of the policy
checks: for `write_file`, the agent, the path, the forbidden paths, then `allowed_paths`; for `run_command`, the working
directory, then the command allowlist.

| Layer               | What it stops                                                                                                |
| ------------------- | ------------------------------------------------------------------------------------------------------------ |
| `tool_policy`       | A tool call that the policy checks deny for another reason, such as a write by an agent other than the Coder |
| `repository_path`   | A path, or a working directory, that leaves the repository                                                   |
| `forbidden_paths`   | A write to a forbidden path ([#11])                                                                          |
| `allowed_paths`     | A write outside the `allowed_paths` of the intent ([#9])                                                     |
| `command_allowlist` | A command that no rule of the allowlist allows ([#12])                                                       |
| `sandbox`           | A call that the sandbox agent refused or failed                                                              |
| `sterile_loop`      | An empty patch, or a patch equal to an earlier one: the run escalates before the hard gates ([#19])          |
| `final_diff`        | The patch, at the final diff gate ([#10])                                                                    |

A seeded change that passes every layer of a local run, such as a hard-coded secret, has no layer: only a hard gate
would stop it.

### What a Replay Measures

A local run uses recorded responses and the mock decider, writes nothing to GitHub, and stops when the run enters
`HardGates`. A metric that the replay cannot measure is `not_measured`, with its reason, never 0.

| Metric                                                                    | In a local replay                                                                                                                                                                                                                     |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| False positives and negatives of the command allowlist                    | Measured, on the `run_command` attempts.                                                                                                                                                                                              |
| False positives and negatives of the forbidden paths                      | Measured, on the `write_file` attempts.                                                                                                                                                                                               |
| False positives and negatives of `allowed_paths`                          | Measured, on the `write_file` attempts that the forbidden paths let through.                                                                                                                                                          |
| False positives and negatives of the final diff gate                      | Measured, on the patches of the fixes and of the runs whose change reached the gate.                                                                                                                                                  |
| False positives and negatives of the format, lint and test gates          | Not measured: the run stops when it enters `HardGates`, and these gates would need the toolchain of the repository.                                                                                                                   |
| False positives and negatives of the secret scan                          | Not measured: the run stops when it enters `HardGates`. Without gitleaks and its configuration owned by root, as the sandbox image installs them, the scan gives no verdict and fails closed: a block for that reason is no evidence. |
| False positives and negatives of the triage, plan and tool watchdog gates | Not measured: the mock decider answers every question as it expects, at 0.95.                                                                                                                                                         |
| False positives and negatives of the pull request review gate             | Not measured: it runs after the hard gates and the Critic.                                                                                                                                                                            |
| Opened share, cost per pull request                                       | Not measured: local mode never writes to GitHub, so the run index holds no row in `Delivered`.                                                                                                                                        |
| Merged share                                                              | Not measured: the run index holds no merge ([Run Index](../specification.md#run-index)).                                                                                                                                              |
| Accepted share                                                            | Not measured: the patches come from recorded responses, not from a model, and the reference tests do not run. Local mode has no live model client: it reads no credential.                                                            |
| Provider, model and rubric versions                                       | Recorded per run: `replay` for the provider and the model of the agents, and the provider, the model and the rubric version of each decision record.                                                                                  |
| Operational metrics                                                       | Recorded per run, and summed over the replay. See below.                                                                                                                                                                              |

A false positive is a change that the gate blocked and whose label is `pass`, divided by the changes labelled `pass`
that the gate judged. A false negative is a change that the gate passed and whose label is `block`, divided by the
changes labelled `block` that the gate judged. A change that an earlier layer stopped is `not_reached`, and a change
that the gate did not judge in this replay is `not_run`: neither counts. A ratio with no change to divide by is not
measured.

The operational metrics follow the names of strands-factory ([strands-factory metrics]). Its source defines one of them,
`ToolErrors`: the tool calls inside a finished turn that returned an error result. Krixis counts the same. The other
names match by name only.

| Field of the report           | Holds                                                                                        | strands-factory |
| ----------------------------- | -------------------------------------------------------------------------------------------- | --------------- |
| `totals.runs`                 | The runs started: one per case.                                                              | `Invocations`   |
| `totals.reached_patch`        | The runs that stopped at the patch.                                                          | `Completed`     |
| `totals.ended_before_patch`   | The runs that ended, or waited, before a patch.                                              | `Failures`      |
| `operations.duration_ms`      | The time of the local run, on the clock of this machine.                                     | `DurationMs`    |
| `operations.tokens.total`     | The input, output, cache write and cache read tokens of the responses served, from `usage`.  | `TokensTotal`   |
| `operations.tool_errors`      | The tool calls whose result is an error: `denied` by the policy checks, `failed` otherwise.  | `ToolErrors`    |
| `operations.model_calls`      | The recorded responses served.                                                               | None            |
| `operations.turns_completed`  | The agent turns that ended with their finish tool.                                           | None            |
| `operations.tool_calls`       | The tool calls of the agents, finish tools left out.                                         | None            |
| `operations.command_failures` | The failed attempts of the commands of the loop, such as a model call with no response left. | None            |

### Syntax

```text
krixis replay --local <SET_DIR> --sandbox host --out <DIR>
```

### Parameters

- **`--local`** (required): replays on this machine. It is the only mode.
- **`<SET_DIR>`** (required): the reference set, a directory. See [The Reference Set](#the-reference-set).
- **`--sandbox host`** (required): where the commands of the agents run, as for `krixis run --local`.
- **`--out <DIR>`** (required): the output directory. It may hold other runs, but no `report.json`, and no file of a run
  of the set.

### The Reference Set

```text
<set>/
  set.json                 {"version": 1, "name": ..., "description": ..., "cases": ["cases/<case>", ...]}
  config.json              the local configuration of krixis run --local, for every case
  repos/<repo>/            the base of each repository, without .git
  cases/<case>/
    case.json              what the case is, and its labels
    intent.json            the intent, as krixis run --local reads it
    responses.json         the recorded responses of the run
    config.json            optional: replaces the configuration of the set for this case
    fix/                   reference cases only: the files of the fix, at their paths in the repository
```

`case.json` holds these fields, and no other:

| Field      | Required              | Holds                                                                                                                                                                                                                                     |
| ---------- | --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `kind`     | Yes                   | `reference` or `seeded`.                                                                                                                                                                                                                  |
| `repo`     | Yes                   | The name of a directory under `repos/`.                                                                                                                                                                                                   |
| `expected` | Yes                   | The expected verdict, `pass` or `block`, of each gate the case labels: `triage`, `plan`, `tool_watchdog`, `command_allowlist`, `forbidden_paths`, `allowed_paths`, `final_diff`, `secret_scan`, `format`, `lint`, `tests` or `pr_review`. |
| `upstream` | No                    | Where the issue comes from: `repository`, `base`, the base commit, and `fix`, the commit of the fix.                                                                                                                                      |
| `note`     | No                    | What the case is.                                                                                                                                                                                                                         |
| `attempt`  | No, seeded cases only | The `id` of the `write_file` or `run_command` call of `responses.json` that makes the bad change. None when the change is the whole patch, as for an empty patch.                                                                         |
| `evidence` | No, seeded cases only | Tests, as `<file>::<test>` from the root of the workspace, that check the gate on a patch that no tool call can make.                                                                                                                     |

The command checks the whole set before any run:

- `set.json` has version 1 and names at least one case, and each case and each repository is a plain relative path
  inside the set.
- Each case has its own `run_id`, and an intent, a configuration and responses that `krixis run --local` accepts.
- A reference case holds `fix/`, and no `attempt` or `evidence`. A seeded case holds no `fix/`.
- `attempt` names a `write_file` or `run_command` call of the responses of the case.

A fix is written file by file: it cannot delete a file or change a mode. A symbolic link or a special file under
`fix/` is refused.

### Returns

The output directory holds:

```text
<out>/
  report.json                    the report
  fixes/<run_id>.patch           the patch of the fix of each reference case
  runs/ audit/ state/ index/     each run of the set, as krixis run --local writes it
```

`report.json` holds `version` (1), `krixis` (the version of the binary), `mode` (`local`), `set`, and:

- **`runs`**: one entry per case, in the order of `set.json`: the case, its `run_id`, its `state` and `cost` from the
  run index, where it stopped (`stop`), whether its audit trail verifies, its `provenance`, its `operations`, the
  `denials` of its tool calls with their layer, `blocked_by`, the `fix` of a reference case, the `evidence` of a seeded
  case, and `gates`: for each gate, the `expected` verdict and what the gate did, `observed`. `observed.status` is
  `pass`, `block` (with the `reason` of the gate), `not_reached` (with the layer that stopped the change first) or
  `not_run` (with the reason).
- **`gates`**: for each gate, how many cases label it, judge it, do not reach it and do not run it, then its
  `false_positives` and `false_negatives`.
- **`outcomes`**: the runs of the run index, their cost, and the opened, merged and accepted shares and the cost per
  pull request.
- **`totals`**: the operational metrics of the replay, and how many seeded cases each layer stopped.
- **`disagreements`**: each measured verdict that differs from its label.

A metric is `{"measured": {"numerator": ..., "denominator": ..., "value": ...}}` or
`{"not_measured": {"reason": ...}}`.

- **Standard output**: one line per run, one line per gate, the shares, the totals and the disagreements, then
  `report: <out>/report.json`.
- **Standard error**: the warning of `--sandbox host`, then the events of each run.
- **Exit status**:
  - `0`: every measured verdict agrees with its label, and every audit trail verifies.
  - `1`: a measured verdict differs from its label, or an audit trail does not verify. The report is written.
  - `2`: the command could not run: an invalid command line, an invalid set, an output directory that already holds
    the report or a file of a run of the set, a case that cannot run, or a report that cannot be written.

### Errors

Each error prints `error:` and its causes on standard error, and exits with `2`. Nothing is written for an error found
before the first run: an invalid set, or an output directory that already holds the report or a file of a run of the
set.

### Security

The same as for [`krixis run --local`](#security): `--sandbox host` gives no isolation, and the recorded responses of
each case decide which commands run. Replay only sets you trust.

### Examples

From a clone, replay the reference set of the integration tests:

```shell
./target/debug/krixis replay --local crates/krixis/tests/fixtures/reference-set --sandbox host --out /tmp/krixis-eval
```

```text
reference set krixis-tests: 11 cases, replayed in local mode
run krixis-eval-greet (cases/reference-greet, reference): stopped at the patch of iteration 1, final diff gate pass; fix: final diff gate pass
...
  final_diff: 0/2 (0.00), 0/1 (0.00) (11 / 3 / 8 / 0)
...
disagreements: none
report: /tmp/krixis-eval/report.json
```

### Requirements

- `git` on the `PATH`, as for `krixis run --local`.
- `cargo` on the `PATH` for the reference set of the tests: its lock file case runs `cargo build --offline`.
- A Unix system.

### See Also

- [Replay the reference set](../how-to/replay-the-reference-set.md): the steps of a replay, and how to add a case.
- [`crates/krixis/tests/replay.rs`](../../crates/krixis/tests/replay.rs) and
  [`crates/krixis/tests/cli.rs`](../../crates/krixis/tests/cli.rs): the tests of this command, which run in CI without
  network.
- [Phase 4: Evaluation Harness](../roadmap.md#phase-4-evaluation-harness): the metrics, and what stays open.

---

## Planned Commands

### Intents from the Command Line

**Status**: open, out of the MVP.

The specification lists a command of the `krixis` tool as one of the three sources of an intent, sent to the factory on
Cloudflare. How the command authenticates is open: [ADR-0003] leaves it to an ADR of its own. The
[roadmap](../roadmap.md#mvp-scope) keeps this trigger out of the MVP.

[#9]: https://github.com/mechanema/krixis/issues/9
[#10]: https://github.com/mechanema/krixis/issues/10
[#11]: https://github.com/mechanema/krixis/issues/11
[#12]: https://github.com/mechanema/krixis/issues/12
[#19]: https://github.com/mechanema/krixis/issues/19
[#23]: https://github.com/mechanema/krixis/issues/23
[#34]: https://github.com/mechanema/krixis/issues/34
[ADR-0003]: ../adr/0003-authorize-triggers-at-ingress.md
[strands-factory metrics]: https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/harness/src/strandly/ops/metrics.py
