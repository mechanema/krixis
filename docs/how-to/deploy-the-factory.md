# How to Deploy the Factory

## Overview

Use this guide to put Krixis on one Cloudflare account and run it end to end on a test repository: a label on an
issue starts a run, and the run ends with its patch and its decision records in R2 and its row in the D1 run index. It
is the deployment of phase 2 of the [roadmap][roadmap: phase 2], tracked by issue [#87].

The guide orders the steps. Each step links the checklist that holds its detail instead of repeating it:

- [Set up the GitHub App and the fork][how-to: GitHub App], for the App of `krixis-worker`.
- [Set up the ingress and the intake queue][how-to: ingress], for `krixis-ingress`, the queues, the kill switch and the
  run index.
- [Lock the audit trail][how-to: audit trail], for the R2 bucket.
- [Check the sandbox Container under wrangler dev][how-to: sandbox container], for the image, run locally first.

In this phase the run writes nothing to GitHub: `github_writes` is `false`, so the run stops once its patch is stored in
R2, in the state `Delivered`. It still reads GitHub: the tarball of the target commit and the gate file, through the App
([Git Flow](../specification.md#git-flow)).

[Results of the Run](#results-of-the-run) holds what the run of this guide checked, and what it could not.

## Prerequisites

- A Cloudflare account on the Workers Paid plan, $5 a month. Containers are not available on the Free plan
  ([Containers: pricing], checked on 2026-12-10), and Wrangler says so (step 1).
- Wrangler 4.170.0, the version that the Makefile pins (`WRANGLER_VERSION`), logged in to that account: every command below runs
  it with `npx wrangler@4.170.0`.
- A running Docker-compatible engine: `wrangler deploy` builds the image of the sandbox for `linux/amd64` and pushes it
  to the registry of the account. On an arm64 host the build runs under emulation, about 5 minutes with no cache
  ([how-to: sandbox container]).
- A Rust toolchain on the host, with the target `wasm32-unknown-unknown` (`rustup target add wasm32-unknown-unknown`),
  for the build of the Worker by `worker-build` 0.9.0, which the `build` command of `crates/krixis-worker/wrangler.jsonc`
  installs.
- A test repository on GitHub, with:
  - a Rust workspace with its `Cargo.lock` at the root, and dependencies from crates.io only: the crate prefetch reads
    no other source ([Sandbox Egress](../specification.md#sandbox-egress));
  - an issue that asks for a small change, to label;
  - the egress test of [step 11](#11-check-the-sandbox-of-the-run).
- An Anthropic API key, with credits, for AI Gateway to store.
- The owner or admin role on the test repository, and an account to own the forks that does not own the test repository.
  The GitHub client refuses a fork owner that owns the managed repository, even when no write is sent.
- OpenSSL, to convert the private keys of the GitHub Apps.

## Steps

Run the commands from the root of the repository unless a step names a crate directory. A command that creates,
changes or deletes something on the account, or on GitHub, costs money or changes what others see: read it before you
run it.

### 1. Check the Plan of the Account

```shell
npx wrangler@4.170.0 whoami
npx wrangler@4.170.0 containers list
```

`whoami` names the account. `containers list` must answer a list, even an empty one. On a plan without Containers, it
answers:

```text
{"error":"Unauthorized: You do not have access to Cloudflare Containers. Deploying containers requires the Workers Paid plan. Upgrade your plan at https://dash.cloudflare.com/?to=/:account/workers/plans"}
```

Upgrade the plan in the dashboard, then run the command again. Only the owner of the account can.

What the sandbox costs on Workers Paid, billed for each 10 ms that a container runs ([Containers: pricing], updated on
2026-11-13, checked on 2026-12-10):

| Resource of the container | Included each month   | Then                                     | Billed on              |
| ------------------------- | --------------------- | ---------------------------------------- | ---------------------- |
| Memory                    | 25 GiB-hours          | $0.0000025 per GiB-second                | The provisioned memory |
| CPU                       | 375 vCPU-minutes      | $0.000020 per vCPU-second                | The active use         |
| Disk                      | 200 GB-hours          | $0.00000007 per GB-second                | The provisioned disk   |

A sandbox of the instance type `basic` (step 2) running one hour uses 1 GiB-hour of memory, 4 GB-hours of disk, and at
most 15 vCPU-minutes. The model calls are billed by Anthropic, through the key that AI Gateway holds: the budget of the
run bounds them (step 6).

### 2. Make the Deployment Copies

The `wrangler.jsonc` of each Worker is the configuration of `wrangler dev`. A deployment copies it to
`wrangler.deploy.jsonc`, in the same directory, and sets its own ids and variables there:

```shell
cp crates/krixis-worker/wrangler.jsonc crates/krixis-worker/wrangler.deploy.jsonc
cp crates/krixis-ingress/wrangler.jsonc crates/krixis-ingress/wrangler.deploy.jsonc
```

- Keep each copy next to its `wrangler.jsonc`. Wrangler reads `main`, `image`, `image_build_context` and
  `migrations_dir` relative to the configuration file ([Wrangler: configuration]).
- `.gitignore` and `.dockerignore` leave out `crates/*/wrangler.deploy.jsonc`: the ids of one account stay out of Git,
  and a change to a copy does not rebuild the image of the sandbox. A test of `krixis-worker` checks both entries.
- Pass `--config wrangler.deploy.jsonc` to every command below that reads the configuration: `deploy`, `secret put`,
  `d1 migrations apply`, `kv key put`. Without it, Wrangler reads `wrangler.jsonc`, which has no id.
- In the copy of `krixis-worker`, remove `KRIXIS_DEV_ROUTES` from `vars`. The routes under `/dev/` start sandboxes
  outside any run: the Worker serves them only when the variable is `enabled`.
- `wrangler deploy` replaces the variables of the Worker with those of the configuration, unless it gets `--keep-vars`
  ([Wrangler: deploy]). Set every variable in the copy, not in the dashboard.

The copy of `krixis-worker` keeps the container of `wrangler.jsonc`: `instance_type` `basic`, 1/4 vCPU, 1 GiB of memory
and 4 GB of disk ([Containers: limits], checked on 2026-12-10). The default, `lite`, gives 256 MiB of memory: rustc was
killed for lack of memory there, in the sandbox image (see [Containers](../specification.md#containers)). Do not change it
in the copy: a test checks that `wrangler.jsonc` sets it.

### 3. Create the Storage and the Queues

Create each resource once, and write its id in the copies.

**The R2 bucket** of the artifacts and of the audit trail. The binding `ARTIFACTS` names it, with no id:

```shell
npx wrangler@4.170.0 r2 bucket create krixis-artifacts
```

Then lock the audit trail and set the lifecycle rules: [Lock the audit trail][how-to: audit trail], steps 1 to 4.

**The intake queue and its dead-letter queue**: [Set up the ingress and the intake queue][how-to: ingress], step 5, the
two `queues create` commands. The bindings name the queues, with no id.

**The kill switch**: the same guide, step 8, the `kv namespace create` command. Write the `id` that it prints on the
`KILL_SWITCH` binding of both copies: both Workers must read the same namespace. Do not turn the switch off yet.

**The run index**: the same guide, step 9. Write the `database_id` that `d1 create` prints on the `RUN_INDEX` binding of
the copy of `krixis-worker`, then create its table, from `crates/krixis-worker`:

```shell
npx wrangler@4.170.0 d1 migrations apply krixis-run-index --remote --config wrangler.deploy.jsonc
```

### 4. Set Up AI Gateway

The run's Durable Object calls the Anthropic Messages API through AI Gateway, and holds only the gateway token. The
Anthropic key stays in the gateway ([Agents and LLM Access](../specification.md#agents-and-llm-access)).

1. In the dashboard, under **AI** > **AI Gateway**, create a gateway. New gateways require authentication, and it cannot
   be turned off once on ([AI Gateway: authentication]).
2. In the gateway, under **Provider Keys**, add the Anthropic key ([AI Gateway: BYOK]). AI Gateway stores it in Secrets
   Store. A request without a stored key then fails instead of falling back to Unified Billing.
3. In the settings of the gateway, create an authentication token with the `Run` permission. The token is
   account-scoped: it can send requests through every gateway of the account, and use their stored keys
   ([AI Gateway: authentication]). Keep it for step 9.
4. In the copy of `krixis-worker`, set the variables `AI_GATEWAY_ACCOUNT_ID`, the id of the account, and
   `AI_GATEWAY_ID`, the name of the gateway.

### 5. Set Up the GitHub Apps

Two GitHub Apps, each with a key of its own:

- The App of `krixis-worker`: [Set up the GitHub App and the fork][how-to: GitHub App], steps 1, 2, 3, 5 and 8. Install
  it on the test repository. Steps 4, 6 and 7, the fork, the ruleset and the workflows of the fork, matter once
  `github_writes` is `true`: in this phase the run pushes nothing and opens no pull request. Set `KRIXIS_FORK_OWNER`
  all the same: the GitHub client needs it to start. Step 2 stores the key with `secret put`: run it in step 9, with
  `--config wrangler.deploy.jsonc`.
- The role lookup App of `krixis-ingress`: [Set up the ingress and the intake queue][how-to: ingress], steps 1 and 2.
  Its key is a required secret of the ingress, so the ingress does not deploy without it, even when the test repository
  belongs to a personal account, where only the allow-list grants a run and no role is read.

### 6. Set the Variables of `krixis-worker`

In the copy of `krixis-worker`, set these variables. Each holds JSON text in a string, as `wrangler.jsonc` sets the
others.

**`GITHUB_APP_CLIENT_ID` and `KRIXIS_FORK_OWNER`**, from step 5.

**`KRIXIS_RUN_SETTINGS`**, the settings of the loop ([how-to: GitHub App], step 8, for `github`). The settings of the
run of this guide:

```json
{
  "model": {"model": "claude-opus-5-5", "max_tokens": 16000},
  "prices": {
    "input": 4000000,
    "output": 20000000,
    "cache_write_5m": 5000000,
    "cache_write_1h": 8000000,
    "cache_read": 200000
  },
  "decider_estimate": 250000,
  "decider": {"model": "claude-opus-5-5", "max_tokens": 8192},
  "prompt_margin_bytes": 10000,
  "context_limit": 65536,
  "sandbox": {"timeout_ms": 600000, "wait_ms": 30000, "poll_interval_ms": 1000, "cost_per_second": 8},
  "hard_gates": {
    "format": ["cargo", "fmt", "--all", "--", "--check"],
    "lint": ["cargo", "clippy", "--offline", "--locked", "--all-targets", "--", "-D", "warnings"],
    "tests": ["cargo", "test", "--offline", "--locked"]
  },
  "max_commands_per_wake": 100,
  "max_wake_ms": 240000,
  "github": {"managed_repositories": ["<owner>/<test-repository>"], "daily_write_cap": 20}
}
```

**`KRIXIS_INTAKE_SETTINGS`**, the limits and the scope of each run ([how-to: ingress], step 5). For the first
deployment, leave the test repository out of `repositories`: [Verify It Works](#verify-it-works) uses that to send a
message to the dead-letter queue, then adds it.

```json
{
  "run": {
    "limits": {"budget": 5000000, "max_duration": 3600000, "plan_attempts": 2, "remediation_rounds": 3},
    "retries": {"max": 2, "delay": 1000},
    "kill_switch_interval": 60000,
    "clarification_deadline": 604800000,
    "github_writes": false
  },
  "repositories": []
}
```

The entry of the test repository, to add later:

```json
{"repository": "<owner>/<test-repository>", "allowed_paths": ["src/**"], "forbidden_paths": []}
```

`tests/**` stays out of `allowed_paths`, so that no change touches the egress test of step 11.

The settings were parsed on 2026-12-10 by the code that reads them in the Worker, with a real repository name in place
of `<owner>/<test-repository>`. Where the values come from:

- **The unit of cost** is the micro-dollar: a budget of 5,000,000 is $5. Every cost of the run is in the unit of its
  budget.
- **`prices`** are the prices of Claude Opus 5.5 per million tokens on the Claude API: $4 input, $20 output, $5 and $8
  for the cache writes of 5 minutes and 1 hour, $0.20 for a cache read ([Anthropic: pricing], checked on 2026-12-10).
- **`cost_per_second`** is the cost of one second of the `basic` sandbox, rounded up: 1 GiB × $0.0000025 + 1/4 vCPU ×
  $0.000020 + 4 GB × $0.00000007 = $0.00000778, 7.78 micro-dollars ([Containers: pricing]). The CPU part is an upper
  bound: Cloudflare bills the CPU on its active use.
- **`decider_estimate`** is charged for each decision, since the decider reports no usage. $0.25 covers a reply of the
  8,192 tokens of `max_tokens`, $0.16 at $20 per million, and about 21,500 tokens of input at $4 per million. Claude Opus
  5.5 thinks on every request, and its thinking counts in `max_tokens`: a reply cut at `max_tokens` fails the decision
  ([Decision Providers](../specification.md#decision-providers)).
- **`hard_gates`** are the commands of a repository with no gate file ([Gate File](../specification.md#gate-file)).
  These commands do not pass the allowlist, which a gate file of the repository would.
- **`timeout_ms`** gives a command 10 minutes: a sandbox of 1/4 vCPU builds slowly.
- **`max_wake_ms`** plus the longest command must stay below the 15 minutes of wall time of an alarm. The longest is a
  model call, which AI Gateway may hold for 10 minutes, `MODEL_TIMEOUT_MS` in `krixis-worker`: 4 + 10 = 14 minutes. A
  sandbox command does not count, since a wake waits `wait_ms` at most for it, then polls it on the next wake.
- **`deciders`** is absent: no gate has a shadow decider, and the run behaves as before issue #95. To run Clef in shadow
  on a gate, add for example `"deciders": {"triage": {"shadow": {"model": "clef-flash", "estimate": 934}}}`. The
  estimate bounds the input tokens of a call by the context window of the model, at its input price, rounded up:
  24,576 × $0.038 per million is 934 micro-dollars for `clef-flash`, and 65,536 × $0.24 per million is 15,729 for `clef`
  ([Decision Providers](../specification.md#decision-providers), prices checked on 2026-12-11). A shadow call adds up to
  30 seconds to a decision: 4 + 10 + 0.5 = 14.5 minutes, still below the 15 minutes of an alarm. `wrangler.jsonc` binds
  Workers AI as `AI`; beyond 10,000 neurons a day, Workers AI needs Workers Paid.

### 7. Set the Variables of `krixis-ingress`

In the copy of `krixis-ingress`, set `ROLE_LOOKUP_APP_CLIENT_ID` and `KRIXIS_INGRESS_SETTINGS`
([how-to: ingress], step 4). For the first deployment, leave your login out of `allow_list`: the first label then checks
that a sender who is not authorized enqueues nothing.

```json
{
  "managed_repositories": ["<owner>/<test-repository>"],
  "allow_list": [],
  "maintainers": [],
  "factory_logins": ["<slug of the App of step 5>[bot]"]
}
```

### 8. Allow SSH into the Sandbox, If You Use It

This step is optional: the egress test of step 11 checks the network of the deployed sandbox without it. SSH lets you
run the probe of the agent in a running sandbox as well.

In the copy of `krixis-worker`, on the container, add your `ssh-ed25519` public key, never a private key:

```jsonc
"ssh": { "enabled": true },
"authorized_keys": [{ "name": "<your name>", "public_key": "ssh-ed25519 <key> <comment>" }]
```

- Cloudflare turned SSH through Wrangler on by default on 2026-05-12, while the configuration schema of wrangler 4.170.0
  still gives `false` as the default of `ssh.enabled` ([Containers: SSH], checked on 2026-12-10). Set it, so that
  either reading gives the same result.
- SSH opens no public port: only `wrangler containers ssh` reaches it, as a user with write access to the containers
  of the account, and only with a key of `authorized_keys`.
- Cloudflare does not say whether the image must run its own SSH server. The sandbox image runs none.
- Once the check is done, remove `authorized_keys`, set `"enabled": false`, and deploy again.

### 9. Store the Secrets

Store each secret before the first deployment of its Worker. Wrangler 4.170.0 refuses to deploy a Worker that does not
exist yet while a secret of `secrets.required` is not set, and then offers only `--secrets-file`, a file of secret
values ([Wrangler: secret put], and `cli.js` of wrangler 4.170.0, read on 2026-12-10). `secret put` on a Worker that
does not exist asks to create it first: answer yes. It creates a placeholder Worker, which the deployment of step 10
replaces.

Type each value at the prompt of `secret put` in your own terminal, or pipe it from the command that produces it, as
the GitHub how-tos do for the keys. Never write a value in a file of the repository or in a command line.

From `crates/krixis-worker`:

```shell
npx wrangler@4.170.0 secret put AI_GATEWAY_TOKEN --config wrangler.deploy.jsonc
openssl pkcs8 -topk8 -nocrypt -in <the key of the App>.pem | npx wrangler@4.170.0 secret put GITHUB_APP_PRIVATE_KEY --config wrangler.deploy.jsonc
```

From `crates/krixis-ingress`: `GITHUB_WEBHOOK_SECRET` and `ROLE_LOOKUP_APP_PRIVATE_KEY`, as [how-to: ingress], steps 2
and 3 store them, with `--config wrangler.deploy.jsonc`.

### 10. Deploy `krixis-worker`, Then `krixis-ingress`

Deploy the consumer of the queue before the ingress that fills it. From `crates/krixis-worker`:

```shell
npx wrangler@4.170.0 deploy --config wrangler.deploy.jsonc
```

Wrangler builds the Worker with `worker-build`, builds the image of the sandbox, pushes it, and deploys the Worker, its
Durable Objects, its container, its crons and its queue consumer. If the build of the image fails with a `SIGSEGV` of
the linker under emulation, run the command once more ([how-to: sandbox container], Troubleshooting).

Then, from `crates/krixis-ingress`:

```shell
npx wrangler@4.170.0 deploy --config wrangler.deploy.jsonc
```

Then give the ingress its public URL, add the webhook and create the label `krixis/run` on the test repository
([how-to: ingress], steps 6 and 7). Last, turn the kill switch off, from either crate directory ([how-to: ingress],
step 8):

```shell
npx wrangler@4.170.0 kv key put state off --binding KILL_SWITCH --remote --config wrangler.deploy.jsonc
```

### 11. Check the Sandbox of the Run

A run seeds its workspace from the tarball of the target commit, runs the crate prefetch, then builds and tests the
change in the sandbox through the hard gates. Put this test in the test repository, as `tests/egress.rs`, before the
run: the `tests` gate then runs it in the deployed sandbox, and fails if the internet answers.

```rust
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// The sandbox runs with internet access off: a request to 1.1.1.1:80 gets no byte back.
#[test]
fn the_internet_does_not_answer() {
    let address: SocketAddr = "1.1.1.1:80".parse().expect("a socket address");
    let timeout = Duration::from_secs(3);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, timeout) else {
        return;
    };
    stream.set_read_timeout(Some(timeout)).expect("a read timeout");
    let _ = stream.write_all(b"HEAD / HTTP/1.1\r\nHost: 1.1.1.1\r\nConnection: close\r\n\r\n");
    let mut byte = [0_u8; 1];
    let answered = matches!(stream.read(&mut byte), Ok(count) if count > 0);
    assert!(!answered, "1.1.1.1:80 answered: the sandbox reaches the internet");
}
```

The test does what the `probe-http` probe of the agent does: under `wrangler dev`, a TCP connection opens with internet
access off, and only the answer to a request tells ([Containers](../specification.md#containers)). On the host, with
internet access, the test fails: run it there once to see that it can. For the same reason, keep it out of any CI
workflow of the test repository that runs `cargo test` with internet access.

With SSH (step 8), list the containers, then the instances of the one of `krixis-worker`, and run the probe of the
agent in a running instance:

```shell
npx wrangler@4.170.0 containers list
npx wrangler@4.170.0 containers instances <the id of the application>
npx wrangler@4.170.0 containers ssh <the id of the instance> -- /usr/local/bin/krixis-sandbox-agent probe-http 1.1.1.1:80 --timeout-ms 3000
```

The probe exits with `1` when the address gives no answer, and with `0` when it answers. A sandbox runs only while its
run calls it: SSH does not start a stopped container, and does not keep one running ([Containers: SSH]).

## Verify It Works

Each check is a criterion of phase 2 ([roadmap: phase 2]). Run them in this order: each check reuses the delivery of
the check before, and after the first deployment each Worker is deployed only once more.

**Check 1: a sender who is not authorized enqueues nothing.** Apply `krixis/run` to the issue. In the
**Recent Deliveries** of the webhook, the delivery got `200`, with the body `denied`, and nothing is posted on the
issue. On a repository of a personal account, this checks the allow-list only: the ingress reads no role there.

**Check 2: a message that keeps failing lands in the dead-letter queue.** Add your login to `allow_list`, deploy
`krixis-ingress` again, then **Redeliver** the delivery of check 1. It gets `202`, with the body
`enqueued krixis-<32 hexadecimal digits>`. The test repository has no entry in `KRIXIS_INTAKE_SETTINGS`, so the consumer
retries the message 8 times, from 15 seconds to 15 minutes apart, about 46 minutes in all, then the message lands in
`krixis-intake-dlq`. The logs of `krixis-worker` have a line with `"dead_letter": true` that names the reason
([how-to: ingress], Troubleshooting).

**Check 3: the label produces a patch and decision records in R2, and a row in D1.** Wait for the `"dead_letter": true`
line of check 2 first: a message that a retry delivers once the entry exists never reaches the dead-letter queue. Then
add the entry of the test repository to `KRIXIS_INTAKE_SETTINGS`, deploy `krixis-worker` again, and redeliver the same
delivery. The run starts.
Once its row reaches `Delivered`, the bucket holds `runs/<run_id>/patches/<iteration>.patch` and
`audit/<run_id>/decisions/<seq>-<gate>.json` ([R2 Layout](../specification.md#r2-layout)). Wrangler 4.170.0 lists no
objects: list the keys in the dashboard, then read one, from `crates/krixis-worker`:

```shell
npx wrangler@4.170.0 d1 execute krixis-run-index --remote --config wrangler.deploy.jsonc --command "SELECT run_id, state, cost, revision FROM run_index"
npx wrangler@4.170.0 r2 object get krixis-artifacts/runs/<run_id>/patches/<iteration>.patch --remote --pipe
```

**Check 4: a redelivery reaches the same run.** Redeliver the delivery once more. It gets `202` with the same run id,
and the run index still holds one row for it.

**Check 5: the prefetch and a cargo build run in the deployed sandbox, and egress gets no answer.** The logs of the run
hold one `crate_fetch` line per crate of the lockfile, with `"outcome":"installed"`, and the run passed its `tests`
gate, which built the crate and ran the egress test of step 11 in the sandbox.

`cost` in the run index is what the run spent in the unit of its budget, from the usage of the model calls, the run time
of the sandbox and the estimate of each decision. Compare it with the analytics of the gateway, which show the
requests and the tokens of the run.

## Troubleshooting

**Problem**: `wrangler containers list` or `wrangler deploy` answers "Deploying containers requires the Workers Paid
plan".
**Solution**: The account is on the Free plan. Upgrade it in the dashboard (step 1).

**Problem**: `wrangler deploy` answers "The following required secrets have not been set", with "This Worker does not
exist yet, so secrets cannot be set in advance".
**Solution**: Store the secrets of that Worker first (step 9), then deploy again.

**Problem**: A Wrangler command finds no database, no namespace or no id.
**Solution**: The command read `wrangler.jsonc`: pass `--config wrangler.deploy.jsonc`, from the directory of the crate.

**Problem**: The deployed Worker answers the routes under `/dev/`.
**Solution**: The copy still sets `KRIXIS_DEV_ROUTES`. Remove it (step 2), then deploy again.

**Problem**: A hard gate fails, and its log says that rustc was killed, or `signal: 9`.
**Solution**: The sandbox ran out of memory. Check that the container of the copy sets `instance_type` `basic` (step 2).
A larger repository may need a larger instance type: change `wrangler.jsonc`, the `SANDBOX_INSTANCE_TYPE` of the tests
of `crates/krixis-worker/src/ports.rs`, and this guide together.

**Problem**: The seed or the prefetch fails with no space left on the device.
**Solution**: The crates of the prefetch, the workspace and the build output share the 4 GB of disk of `basic`, and
the image may count against it too ([Containers](../specification.md#containers)). Use a smaller test repository, or a
larger instance type.

**Problem**: Each model call fails, and its reason names `AI_GATEWAY_ID`, `AI_GATEWAY_ACCOUNT_ID` or the token.
**Solution**: Set the variables in the copy (step 4) and the secret (step 9), then deploy again.

For the deliveries, the queues, the kill switch and the run index, see the Troubleshooting of [how-to: ingress]. For the
GitHub App, see the one of [how-to: GitHub App].

## Results of the Run

The run of 2026-12-10, on the account of the maintainer, with wrangler 4.170.0, `workers-rs` 0.9.0 and `worker-build`
0.9.0, stopped at step 1. `wrangler containers list` answered:

```text
{"error":"Unauthorized: You do not have access to Cloudflare Containers. Deploying containers requires the Workers Paid plan. Upgrade your plan at https://dash.cloudflare.com/?to=/:account/workers/plans"}
```

Nothing was created or deployed on the account, and no label was applied. No run time and no cost to report.

| Criterion of phase 2                                                     | Result      |
| ------------------------------------------------------------------------ | ----------- |
| The label produces a patch and decision records in R2, and a row in D1   | Not checked |
| A sender who is not authorized enqueues nothing                          | Not checked |
| A redelivery reaches the same run                                        | Not checked |
| A message that keeps failing lands in the dead-letter queue              | Not checked |
| The prefetch and a cargo build run in the deployed sandbox, egress fails | Not checked |

What was checked without the account, on 2026-12-10:

- The instance type, measured on the image of the sandbox under Docker, emulated for `linux/amd64` on an arm64 host,
  with a library that depends on `serde` 1.0.228 and `serde_json` 1.0.145, built offline against vendored crates. With
  memory capped at 256 MiB, the memory of `lite`, the kernel killed rustc and the build failed, with 2 jobs and with 1.
  With 1 GiB, the memory of `basic`, the build and its test passed, and the memory of the container peaked at 729 MiB,
  page cache included. The times under emulation say nothing of a deployed sandbox.
- The settings of steps 6 and 7 parse with the code of the Workers.
- The behavior of Wrangler 4.170.0 with `secrets.required` (step 9), in its source.

## Related

- [Roadmap: phase 2][roadmap: phase 2]: the criteria that this guide checks.
- [Specification: Containers](../specification.md#containers): the sandbox, its image and its instance type.
- [Specification: Sandbox Egress](../specification.md#sandbox-egress): the crate prefetch, and why the sandbox stays
  offline.
- [Specification: Git Flow](../specification.md#git-flow): how a run reads the content of the repository.
- [Set up the GitHub App and the fork][how-to: GitHub App].
- [Set up the ingress and the intake queue][how-to: ingress].
- [Lock the audit trail][how-to: audit trail].
- [Check the sandbox Container under wrangler dev][how-to: sandbox container].
- [Shut off the factory](shut-off-the-factory.md): turn the kill switch on, and back off.

[#87]: https://github.com/mechanema/krixis/issues/87
[how-to: audit trail]: lock-the-audit-trail.md
[how-to: GitHub App]: set-up-github-app-and-fork.md
[how-to: ingress]: set-up-the-ingress-and-the-intake-queue.md
[how-to: sandbox container]: check-the-sandbox-container.md
[roadmap: phase 2]: ../roadmap.md#phase-2-on-cloudflare-behind-the-ingress
[AI Gateway: authentication]: https://developers.cloudflare.com/ai-gateway/configuration/authentication/
[AI Gateway: BYOK]: https://developers.cloudflare.com/ai-gateway/configuration/bring-your-own-keys/
[Anthropic: pricing]: https://platform.claude.com/docs/en/about-claude/pricing
[Containers: limits]: https://developers.cloudflare.com/containers/platform/limits/
[Containers: pricing]: https://developers.cloudflare.com/containers/platform/pricing/
[Containers: SSH]: https://developers.cloudflare.com/containers/guides/ssh/
[Wrangler: configuration]: https://developers.cloudflare.com/workers/wrangler/configuration/
[Wrangler: deploy]: https://developers.cloudflare.com/workers/wrangler/commands/workers/#deploy
[Wrangler: secret put]: https://developers.cloudflare.com/workers/wrangler/commands/workers/#secret-put
