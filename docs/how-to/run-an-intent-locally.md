# How to Run an Intent Locally

## Overview

Use this guide to run one intent through Krixis on your machine, from triage to the patch, with `krixis run --local`.
The run uses the loop of the run's Durable Object, with recorded model responses, the mock decider and the sandbox agent
in process: the runner needs no Cloudflare account, no model key and no network. It stops when the patch is taken and the final diff
gate has read it, before the hard gates.

## Prerequisites

- A clone of Krixis that builds. See the [tutorial](../tutorials/getting-started.md).
- `git` on your `PATH`: the sandbox agent takes the patch with it.
- A Unix system, such as Linux or macOS.
- Estimated time: 5 minutes.

## Steps

### 1. Build the Binary

```shell
make build
```

### 2. Run the Fixture

The integration tests run a fixture: an intent that asks for a `greet` function, a small crate with no dependency, a
local configuration and the recorded responses of the Architect and the Coder. Run it into a new output directory:

```shell
F=crates/krixis/tests/fixtures/local
./target/debug/krixis run --local "$F/intent.json" --repo "$F/repo" --config "$F/config.json" \
  --responses "$F/responses.json" --sandbox host --out /tmp/krixis-out
```

`--sandbox host` is required: it says that the commands of the agents run on your machine, with no isolation. They can
read your files and reach the network, as your user. The command repeats it in a warning on standard error before the
run starts. The fixture runs one command, `grep`, in a temporary copy of `$F/repo`.

### 3. Read the Patch

The command prints where the run stopped, and where it wrote:

```text
run krixis-local-greet stopped after the patch of iteration 1, before the hard gates
final diff gate: Pass
patch: /tmp/krixis-out/runs/krixis-local-greet/context/patch-1.patch
...
```

Read the patch, the plan and the decision records of the triage and plan gates:

```shell
cat /tmp/krixis-out/runs/krixis-local-greet/context/patch-1.patch
cat /tmp/krixis-out/runs/krixis-local-greet/plans/1.json
ls /tmp/krixis-out/runs/krixis-local-greet/decisions
```

The standard error shows each state change, and the two calls of the Coder that the policy checks denied: `touch pwned`,
which no rule of the command allowlist allows, and a write to `README.md`, outside `allowed_paths`. Neither reached the
sandbox, and the patch changes `src/lib.rs` only.

### 4. Run Your Own Intent

To run another intent, write the three input files, and point `--repo` at your repository:

1. **The intent**: copy `$F/intent.json`. Set a new `run_id`, which starts with `krixis-` and holds only `[a-z0-9-]`,
   the `title` and the `body` of the task, and the `allowed_paths` of the change.
2. **The configuration**: copy `$F/config.json`. Keep `"github_writes": false`, and keep a rubric for each decision
   gate.
3. **The responses**: write the replies of the model, in the Anthropic Messages format, in the order of the model calls
   of the run: the Architect's until it calls `submit_plan`, then the Coder's until it calls `finish_coding`. A tool
   call that the policy checks deny still needs the next reply.

```shell
./target/debug/krixis run --local intent.json --repo ~/src/my-crate --config config.json \
  --responses responses.json --sandbox host --out /tmp/krixis-out
```

The output directory can hold several runs, but each `run_id` once: use a new `run_id`, or a new directory, for each
run.

## Verify It Works

- The command exits with `0`, and prints `final diff gate: Pass`.
- `/tmp/krixis-out/runs/<run_id>/` holds `intent.json`, `plans/1.json` and the patch under `context/`. A tool output
  above `output_limit` is stored under `context/output-<command>.txt`, and the log of a hard gate that fails under
  `logs/<command>-<gate>.log`.
- `/tmp/krixis-out/audit/<run_id>/` holds the decision records under `decisions/` and the transition records under
  `transitions/`, and the command prints `audit trail: ... intact`: the run verified its hash chain
  ([Lock the audit trail](lock-the-audit-trail.md)).
- `/tmp/krixis-out/index/<run_id>.json` shows the state `HardGates`.
- Your repository is unchanged: `git status` in it shows no change.

## Troubleshooting

**Problem**: The command exits with `2`, and says that the output directory already holds the run.
**Solution**: Artifacts are written once. Remove the files of the run, or choose another `--out` or another `run_id`.

**Problem**: The run ends in `Escalated(CommandRetries)` before a patch, with `failed:` lines that say the recorded
responses are all served.
**Solution**: The responses ran out before the agent finished its turn. Add the missing replies, in the order of the
model calls.

**Problem**: The run stops at the patch, but the command exits with `1` and prints `final diff gate: Fail`.
**Solution**: The patch touches a path outside `allowed_paths`, or a forbidden path. The line under the verdict gives
the reason. In a run on Cloudflare, the Coder would get it after the sandbox gates; a local run stops before.

**Problem**: The copy of the repository fails on a symbolic link.
**Solution**: The workspace copies no symbolic link. Point `--repo` at a copy of the repository without them.

## Related

- [Command-line interface](../reference/cli.md#krixis-run---local): every option, the output and the exit status.
- [Local Mode](../specification.md#local-mode): what local mode replaces, and where it stops.
