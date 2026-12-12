# Roadmap

This roadmap orders the work that turns Krixis into a working factory. Krixis is an agentic software factory in
Rust on the Cloudflare developer platform, inspired by [strands-factory]. The specification is bootstrapped in [#3], and
the review that produced the issues below is tracked in [#25].

The roadmap has four phases. Each phase ends with something that runs end to end:

1. **Walking skeleton.** A fixture intent becomes a patch on a laptop and in CI, with no network.
2. **On Cloudflare, behind the ingress.** A label on an issue becomes a patch in R2. Krixis writes nothing to GitHub.
3. **Security and the first pull request.** A label on an issue becomes a pull request from the factory's fork.
4. **Evaluation harness.** A fixed set of reference issues measures the factory.

The order follows the dependencies set on the GitHub issues, checked on 2026-12-10. An issue sits in the same phase as
its blockers or in a later one. The [dependency table](#dependency-table) lists them.

## Decisions This Roadmap Builds On

- [ADR-0001]: the orchestrator is written in Rust and runs in one Durable Object per run ([#4]).
- [ADR-0002]: the agent loop of the Architect, the Coder and the Critic runs in that Durable Object. The sandbox runs
  tools and holds no credential ([#5]).
- [ADR-0003]: a run starts when an authorized person applies the `krixis/run` label. A separate Worker,
  `krixis-ingress`, checks the sender before anything is enqueued ([#13]).

All three are accepted.

[#33] adds three decisions on the agent loop: it lives in `krixis-agent`, a crate that builds for Wasm and native; model
calls go through Cloudflare AI Gateway to the Anthropic Messages API; and the Anthropic key is stored in AI Gateway.

## MVP Scope

The MVP is the smallest factory that opens a verified pull request a human can merge, and measures how well it does.

**In the MVP:**

- **One trigger.** The `krixis/run` label on an issue, with the sender checked at ingress. A comment from the
  requester or a maintainer resumes a paused run ([ADR-0003], [#13]).
- **One repository.** `managed_repositories` holds one entry. Every GitHub write is checked against it ([#14]).
- **Rust only.** The target repository is a Rust project. Its hard gates run cargo commands, read from the repository's
  default branch (see [Hard gates per repository](#hard-gates-per-repository)).
- **Pull requests from a fork.** The factory pushes to its own fork with a GitHub App installation token minted for each
  run. A human must approve every pull request ([#15]).
- **Deciders.** The mock decider for tests, and the fallback decider on a generative model with constrained decoding
  ([#8]), which the run's Durable Object calls through AI Gateway ([#86]).

**Out of the MVP:**

- Schedules and the command-line trigger. How the command-line tool authenticates is out of the scope of [ADR-0003].
- More than one repository, and languages other than Rust.
- Decision Model provider adapters and their per-provider calibration ([#50]). They come after phase 4 provides a
  labelled set. Before it, Clef on Workers AI runs as a shadow decider ([#95]): it answers the questions of a gate next
  to the fallback decider, and decides nothing.
- An existing coding harness inside the sandbox. [ADR-0002] reopens this option only if an evaluation shows the Coder
  needs it.
- Merging, pushing to protected branches and approving its own pull requests. These are never in scope.

The MVP ends with phase 4. Nothing widens its scope before phase 4 reports its first numbers.

## Phases

| Phase                                                         | Ends with                                                                        | Issues                                                                                               |
| ------------------------------------------------------------- | -------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| [1. Walking skeleton](#phase-1-walking-skeleton)              | `krixis run --local` turns a fixture intent into a patch, offline, in CI         | [#19], [#18], [#40], [#55], [#41], [#8], [#9], [#10], [#11], [#12], [#6], [#52], [#60], [#33], [#23] |
| [2. On Cloudflare](#phase-2-on-cloudflare-behind-the-ingress) | A label on an issue of a test repository produces a patch in R2                  | [#13], [#20], [#21], [#22], [#74], [#51], [#82], [#86], [#88], [#87]                                 |
| [3. Security](#phase-3-security-and-the-first-pull-request)   | A label on an issue of the managed repository opens a pull request from the fork | [#15], [#7], [#14], [#16], [#17]                                                                     |
| [4. Evaluation](#phase-4-evaluation-harness)                  | One command replays the reference set and reports the metrics                    | [#34], [#50], [#95]                                                                                  |

### Phase 1: Walking Skeleton

The whole pipeline runs locally, from triage to patch: a fixture intent, the mock decider, recorded LLM responses, a
local sandbox and a patch. It runs the same state machine and the same agent loop that phase 2 deploys. [ADR-0001] keeps
the state machine pure so that the local runner can reuse it.

**Work, in order:**

1. Close the gaps in the run state machine ([#19]) and define the gate decision rules ([#18]) in the specification.
   Implement them in `krixis-core` ([#40]) and `krixis-policy` ([#41]), once `krixis-decider` uses the types of
   `krixis-core` ([#55]).
2. Build `krixis-decider` around its trait, with the mock decider and the fallback decider ([#8]).
3. Build the deterministic gates in `krixis-policy`: scope and secrets ([#9]), the final diff ([#10]), the built-in
   forbidden paths ([#11]) and the argv allowlist ([#12]).
4. Build `krixis-sandbox-agent` and `krixis-sandbox-client` ([#6]), then check the Container under `wrangler dev`
   ([#52]).
5. Write the agent loop of [ADR-0002] in `krixis-agent`, fed by recorded Anthropic Messages responses ([#33]).
6. Wire the local runner: `krixis run --local <intent.json>` ([#23]).

**Done when:**

- `krixis run --local` takes a fixture intent from triage to patch and writes the artifacts to a local directory
  ([#23]).
- CI runs this pipeline without network access ([#23]). The fixture repository therefore needs no crate from the network:
  it has no dependencies, or vendors them.
- Seeded bad patches fail the gates: a path outside `allowed_paths`, a forbidden path, a symlink, a new executable, a
  submodule change, a change under `.git/` and a hard-coded secret ([#9], [#10], [#11]). An unlisted command is denied
  ([#12]).
- Under `wrangler dev`, a run's Durable Object reaches the sandbox agent in a Container through `get_tcp_port`, with
  internet access off ([#6], [#52]). `wrangler dev` runs the containers in a local Docker-compatible engine
  ([Containers local development]), so nothing is deployed. Checked on 2026-12-09 with wrangler 4.170.0
  ([how-to: sandbox container]): the smoke route started the Container, then wrote and read a file, ran a command and
  took the patch through the agent. An HTTP request from the container to the internet got no answer. A TCP
  connection to any address opens under `wrangler dev`, because an egress sidecar accepts it, so the check reads the
  HTTP answer.
- CI checks the `wasm32-unknown-unknown` target for the Worker crates and the native target for the sandbox agent
  ([#6]).

**Why this phase is large.** [#23] is blocked by [#6], [#8], [#9], [#10], [#11], [#12], [#33], [#40] and [#41], so all
of them close in this phase. Two of them reached past a local skeleton:

- [#6] includes the Container side. `wrangler dev` checks it locally, as above ([#52]).
- [#8] included provider adapters and calibration against a labelled set. Both need real providers and the reference
  set of phase 4, so they moved to [#50], and [#8] closed with the skeleton.

### Phase 2: On Cloudflare, Behind the Ingress

The same pipeline runs on Cloudflare and starts from a real trigger. It stops at the patch: Krixis writes nothing to
GitHub until phase 3.

**Work, in order:**

1. Build `krixis-ingress` ([#13], [ADR-0003]): signature check, event filter, sender check, then enqueue. It was built
   with the queue of [#20].
2. Put a Queue between the ingress and the orchestrator, with a deterministic `run_id` and a dead-letter queue ([#20]).
3. Deploy the run's Durable Object ([ADR-0001]) with the agent loop calling a real LLM through AI Gateway ([ADR-0002],
   [#33]), and the sandbox in a Container ([#6]). [#87] tracks the deployment and the run that ends this phase, in the
   order of [how-to: deploy].
4. Respect the Worker limits in Wasm ([#21]) and offload large tool outputs to R2 ([#22]).
5. Give the sandbox a controlled path to fetch the dependencies of a build ([#51]): the crate prefetch, decided and
   built in [#51].
6. Put a Rust toolchain in the sandbox image ([#82]), so that the commands of the Coder and the format, lint and test
   hard gates build in the sandbox, offline, against the crates of the prefetch.
7. Give the decision gates of the run's Durable Object the fallback decider, through the AI Gateway of the agent loop,
   with the rubrics compiled from the repository ([#86]).

**Done when:**

- An authorized person applies `krixis/run` to an issue of a test repository. The run ends with its patch and
  decision records in R2, and a row in the D1 run index.
- A label from a sender who is not authorized enqueues nothing ([#13]).
- A redelivered webhook reaches the same run and starts nothing new ([#20]).
- A message that keeps failing lands in the dead-letter queue ([#20]). Cloudflare Queues sends it there after
  `max_retries` retries, 3 by default ([Dead Letter Queues]). `krixis-worker` sets 8, from 15 seconds to 15 minutes
  apart: about 46 minutes in all.
- The crate prefetch and a cargo build run in the deployed sandbox, and a request to the internet gets no answer there
  ([#51], [#82]).

**Status on 2026-12-10:** no criterion is checked. The deployment stopped at its first step: the Cloudflare account is
not on the Workers Paid plan, and Containers need it. The exact error, and what was checked without the account, are in
the results of [how-to: deploy].

**Notes:**

- **Why [#13] is here.** [ADR-0003] makes the checked label the only trigger of the MVP, and [#15] and [#20] are
  blocked by [#13]. The ingress therefore comes before the rest of the security work.
- **Repository content.** Decided in [#87]: the run downloads the tarball of its target commit from GitHub, through
  the GitHub App, as [#7] built it ([Git Flow](specification.md#git-flow)). [#7] and [#15] were done before this phase
  ended, so no snapshot path to R2 was built: the sandbox reads neither R2 nor GitHub, and an upload to R2 would be one
  more copy for the control plane to stream. In this phase, the App is installed on the test repository with
  `contents: read`, and `github_writes` is `false`: the run reads GitHub, and writes nothing to it.
- **Clarifications.** Asking the requester a question is a GitHub write. In this phase, a run that needs a
  clarification ends and stores its question in R2.
- **Stopping.** The global kill switch came with [#16]: [how-to: shut off] turns it on, and every run holds its calls.
  Disabling the webhook on the test repository also stops new runs.
- **Plan.** Containers are billed on the Workers Paid plan only ([Workers pricing]).

### Phase 3: Security and the First Pull Request

The factory acts on one real repository, as an outside contributor, under the operational controls of [#16].

**Work, in order:**

1. Push through a fork with a GitHub App installation token per run, and require a human approval on the managed
   repository ([#15]).
2. Download the repository at the target commit, turn the patch into a commit with the GitHub API and open the pull
   request ([#7]). The sandbox never holds a git token.
3. Send every GitHub write through one client that checks `managed_repositories`, with a daily write cap ([#14]).
4. Add the write audit job, the stuck-run detector and the kill switch ([#16]).
5. Make the audit trail tamper-evident and set a retention period for each kind of data ([#17]).

**Done when:**

- An authorized person applies `krixis/run` to an issue of the managed repository. The factory opens a pull request
  from its fork, and the pull request cannot merge without a human approval ([#15]).
- A run that needs a clarification posts its question, and a comment from the requester resumes it ([#13]).
- A write to a repository outside `managed_repositories` is refused, and the audit job reports any write missing from
  the run ledger ([#14], [#16]).
- The kill switch stops new runs and pauses running ones, and the shut-off procedure has been rehearsed once ([#16]).
- Decision records and transitions are append-only, and the OpenTelemetry exports leave out or redact prompts and diffs
  by default ([#17]).

### Phase 4: Evaluation Harness

The harness measures the factory on a fixed set of reference issues, so that changes to prompts, rubrics, gates and
models can be compared. [#34] tracks it.

**Reference set.** Each reference issue holds:

- the issue text and the base commit of a Rust repository;
- the fix a human merged, with its tests;
- the expected verdict of each gate.

The set also holds seeded bad patches for the deterministic gates, as in phase 1: forbidden paths, symlinks, new
executables, submodule changes and secrets ([#9], [#10], [#11]).

**Metrics:**

| Metric                | Definition                                                                                                                       |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Merged share          | Pull requests merged by a human, divided by runs started. Pull requests opened, divided by runs started, is reported next to it. |
| Accepted share        | On the reference set: patches that pass the reference tests and that a maintainer would merge, divided by reference issues run.  |
| Cost per pull request | The cost of every run, failed runs included, divided by the pull requests opened. The run's Durable Object meters it ([#19]).    |
| Gate false positives  | For each gate: changes it blocked whose expected verdict is pass, divided by changes expected to pass.                           |
| Gate false negatives  | For each gate: changes it passed whose expected verdict is block, divided by changes expected to be blocked.                     |

**Done when:**

- One command replays the reference set against the factory, stops each run at the patch, and writes a report with the
  metrics above.
- The report of each run is stored with the provider, model and rubric versions it used.
- The merged share and the cost per pull request are computed from the D1 run index for the managed repository.

**Built so far** ([#34], in local mode only):

- `krixis replay --local <set>` replays a reference set from a local directory, stops each run at the patch, and
  writes a report ([command-line reference](reference/cli.md#krixis-replay---local)). It drives the runs through the
  `krixis::local` library.
- The test set, `crates/krixis/tests/fixtures/reference-set`, holds one reference issue written for the tests and ten
  seeded bad patches: a forbidden path, a path outside `allowed_paths`, a path that leaves the repository, a change
  under `.git/`, a symbolic link, a new executable, a submodule, a lock file, a secret and an empty patch. The test set
  lives in this repository so that CI replays it offline.
- A symbolic link, a new executable, a submodule and a change under `.git/` cannot come from a tool call: the command
  allowlist or the forbidden paths stop the attempt first. The report names that layer, and the case cites the tests
  of `krixis-policy` that give the final diff gate such a patch.
- Each run records `replay` as the provider and the model of its agents, the provider, the model and the rubric version
  of each decision record, and its operational metrics.
- The harness reads the run index through the trait `IndexReader`, which the file index of local mode implements.

**Still open:**

- Where the reference set lives and who labels it ([Risks and Open Points](#risks-and-open-points)).
- The merged share and the cost per pull request from the D1 run index. A local run opens no pull request, no reader
  of D1 exists yet, and the index holds no merge ([#24]).
- The accepted share, and the false positives and negatives of the format, lint, test and secret scan gates and of the
  decision gates. They need runs with a model and the hard gates: a local replay stops before the hard gates, and uses
  recorded responses and the mock decider.
- Reference issues from real Rust repositories, with their base commit and the fix a human merged.

**Clef in shadow.** [#95] lets a gate ask its questions to Clef or Clef-flash on Workers AI next to the fallback
decider. The shadow answers are stored under `runs/<run_id>/shadow/`, paired by `seq` with the decision records, and
change no verdict: the harness can compare both deciders on the reference set. Only [#50] can let Clef decide, once it
calibrates it.

**What it feeds:**

- The labelled set that calibrates the thresholds of each Decision Model provider ([#50]).
- The evidence [ADR-0002] asks for before it reopens an existing coding harness for the Coder.
- The baseline to beat before the scope grows past one repository.

The reference runs stop at the patch, so they can start once phase 2 runs. The merged share needs the pull requests of
phase 3.

strands-factory emits operational metrics from its harness: invocations, completions, failures, duration, tokens and
tool errors ([strands-factory metrics]). Krixis needs those too, and adds the outcome metrics above. The report of a
replay gives each of them, and the [command-line reference](reference/cli.md#what-a-replay-measures) maps them to the
names of strands-factory.

## Hard Gates per Repository

Each target repository configures its own hard gates, in its gate file `.krixis/hard-gates.json` ([#88],
[Gate File](specification.md#gate-file)). The work spans phase 1 to phase 3.

- The control plane reads the gate file from the target repository's default branch, at the commit it downloads for
  the run ([#7]). It never reads it from the branch the agent modified, so the agent cannot rewrite its own gates.
- In phase 1, the local runner reads no gate file: it stops before the hard gates, and its settings hold the commands.
- In the MVP, the file lists the cargo commands of the format, lint and test gates, in JSON. Each command must pass the
  command allowlist of [#12]. Other languages come later.
- The gate file is a built-in forbidden path of [#11], so a run cannot change it in a pull request.
- A repository with no gate file gets the commands of the settings, so a deployment can run first with them. An invalid
  file fails the run with its reason.

## Dependency Table

Blockers come from the GitHub issue dependencies, checked on 2026-12-10, and from the issue text when it names one
([#82], [#95]). [#4] is closed and decided by [ADR-0001].
[#5] is decided by [ADR-0002]. [#39] split the workspace into its crates. [#3] writes the specification that every phase
implements.

| Issue | Topic                                          | Blocked by                                                 | State  | Phase |
| ----- | ---------------------------------------------- | ---------------------------------------------------------- | ------ | ----- |
| [#19] | Run state machine, in the specification        | [#4], [#5]                                                 | Closed | 1     |
| [#18] | Gate decision rules, in the specification      | [#19]                                                      | Closed | 1     |
| [#40] | Run state machine in `krixis-core`             | [#39]                                                      | Closed | 1     |
| [#55] | Decider types from `krixis-core`               | None                                                       | Closed | 1     |
| [#41] | Gate decision rules in `krixis-policy`         | [#39], [#40], [#55]                                        | Closed | 1     |
| [#8]  | `krixis-decider`                               | [#39]                                                      | Closed | 1     |
| [#9]  | Scope and secrets as deterministic gates       | [#39]                                                      | Closed | 1     |
| [#10] | Final diff gate                                | [#39]                                                      | Closed | 1     |
| [#11] | Built-in forbidden paths                       | [#39]                                                      | Closed | 1     |
| [#12] | Argv allowlist                                 | [#39]                                                      | Closed | 1     |
| [#6]  | Sandbox in a Container                         | [#5], [#39]                                                | Closed | 1     |
| [#52] | Container check under `wrangler dev`           | None                                                       | Closed | 1     |
| [#60] | Run Durable Object                             | [#11], [#12], [#41]                                        | Closed | 1     |
| [#33] | Agent loop in `krixis-agent`                   | [#6], [#19], [#40], [#60]                                  | Closed | 1     |
| [#23] | Local mode                                     | [#6], [#8], [#9], [#10], [#11], [#12], [#33], [#40], [#41] | Closed | 1     |
| [#13] | Ingress authorization                          | None                                                       | Closed | 2     |
| [#20] | Queue, `run_id` and deduplication              | [#13]                                                      | Closed | 2     |
| [#21] | Worker limits in Wasm                          | None                                                       | Closed | 2     |
| [#22] | Agent context in R2                            | [#5]                                                       | Closed | 2     |
| [#74] | D1 run index                                   | None                                                       | Closed | 2     |
| [#51] | Sandbox egress: the crate prefetch             | None                                                       | Closed | 2     |
| [#82] | Rust toolchain in the sandbox image            | [#51]                                                      | Closed | 2     |
| [#86] | Fallback decider through AI Gateway            | None                                                       | Closed | 2     |
| [#88] | Hard gate commands from a gate file            | None                                                       | Closed | 2     |
| [#87] | Deployment and end-to-end run on Cloudflare    | [#86]                                                      | Open   | 2     |
| [#15] | Fork and GitHub App tokens                     | [#13]                                                      | Closed | 3     |
| [#7]  | Git credentials out of the sandbox             | [#5], [#15]                                                | Closed | 3     |
| [#14] | `managed_repositories` and daily write cap     | [#15]                                                      | Closed | 3     |
| [#16] | Audit job, stuck-run detector, kill switch     | [#14], [#20]                                               | Closed | 3     |
| [#17] | Tamper-evident audit trail and retention       | None                                                       | Closed | 3     |
| [#34] | Evaluation harness                             | [#23]                                                      | Open   | 4     |
| [#50] | Provider adapters and per-provider calibration | [#34]                                                      | Open   | 4     |
| [#95] | Clef decider in shadow                         | None                                                       | Open   | 4     |

**Work with no issue yet:** none. The `krixis-ingress` Worker was built with [#20], and [#87] tracks the deployment on
Cloudflare.

## Risks and Open Points

- **Dependencies for cargo with internet off.** The sandbox starts with internet access off ([#6]). The crate prefetch
  of [#51] puts the crates of crates.io that the lockfile lists in the sandbox before any command runs, and the
  container stays offline ([Sandbox Egress](specification.md#sandbox-egress)). The image holds a Rust toolchain since
  [#82], and a build runs in the sandbox against these crates: checked under `wrangler dev`. Gaps remain, with no issue
  yet. Git dependencies, and a lockfile outside the root of the workspace, are not fetched: such a repository must
  vendor its dependencies. The toolchain is Rust 1.100.1 only, with no rustup: a repository that needs another release,
  target or component fails its build.
- **Size of the sandbox.** The toolchain made the image grow from 208 MiB to 1,023 MiB once unpacked, measured on
  2026-12-10 ([how-to: sandbox container]). [#87] chose the instance type `basic`: 1/4 vCPU, 1 GiB of memory and 4 GB of
  disk. With 256 MiB, the memory of the default `lite`, rustc was killed on a library with `serde` and `serde_json`;
  with 1 GiB the build passed and peaked at 729 MiB ([Containers](specification.md#containers)). A larger repository may
  need more memory than that. On the disk, the crates of the prefetch take up to 2 GiB and the seed up to 2 GiB once
  decompressed: at their caps they fill the 4 GB of `basic` before the build output, and before the image, if it counts
  against that disk, which was not checked.
- **Role names on GitHub.** The ingress reads the sender's role, and [ADR-0003] leaves the exact role names to confirm.
  Until they are confirmed, phase 2 can rely on the static allow-list.
- **Removing the label.** Whether removing `krixis/run` cancels a run is left open by [ADR-0003], [#16] and [#19].
- **Gate configuration.** Decided in [#88]: `.krixis/hard-gates.json`, in JSON, a built-in forbidden path. The
  command allowlist refuses `cargo clippy -- -D warnings`, so a strict lint gate needs the `[lints]` table of
  `Cargo.toml`. `Cargo.toml` is not a forbidden path: a run can lower these levels for its own lint gate
  ([Gate File](specification.md#gate-file)).
- **Reference set.** A comment on [#34] (2026-12-11) sets Cloudflare Artifacts aside for now, in favor of a fixture repository
  on GitHub. Where the set lives, in this repository beside its test set or in a fixture repository on GitHub, and who
  labels the expected verdicts are still open. `krixis replay --local` takes a local directory, so a clone of a fixture
  repository replays as the test set does.

## Sources

Checked on 2026-12-02:

- Cloudflare:
  - [Containers local development]: `wrangler dev` runs the Worker and its containers locally, with a Docker-compatible
    engine.
  - [Workers local development]: during local development, bindings such as R2, D1, Queues and Durable Objects connect
    to local simulations by default.
  - [Workers pricing]: Containers are billed on the Workers Paid plan. The pricing table shows N/A for the Free
    plan.
  - [Dead Letter Queues]: a message goes to the dead-letter queue after `max_retries` retries, 3 by default.
- workers-rs [v0.9.0], released on 2026-11-11: [`container.rs`] exposes `get_tcp_port` on `Container` and
  `enable_internet` in its startup options.
- strands-factory at commit `49a0576`: [strands-factory metrics].

[strands-factory]: https://github.com/strands-agents/devtools/tree/main/strands-factory
[strands-factory metrics]: https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/harness/src/strandly/ops/metrics.py
[ADR-0001]: adr/0001-orchestrator-durable-object.md
[ADR-0002]: adr/0002-agent-loop-in-control-plane.md
[ADR-0003]: adr/0003-authorize-triggers-at-ingress.md
[Containers local development]: https://developers.cloudflare.com/containers/guides/local-dev/
[how-to: deploy]: how-to/deploy-the-factory.md
[how-to: sandbox container]: how-to/check-the-sandbox-container.md
[how-to: shut off]: how-to/shut-off-the-factory.md
[Workers local development]: https://developers.cloudflare.com/workers/local-development/
[Workers pricing]: https://developers.cloudflare.com/workers/platform/pricing/#containers
[Dead Letter Queues]: https://developers.cloudflare.com/queues/configuration/dead-letter-queues/
[v0.9.0]: https://github.com/cloudflare/workers-rs/releases/tag/v0.9.0
[`container.rs`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/container.rs
[#3]: https://github.com/mechanema/krixis/issues/3
[#4]: https://github.com/mechanema/krixis/issues/4
[#5]: https://github.com/mechanema/krixis/issues/5
[#6]: https://github.com/mechanema/krixis/issues/6
[#7]: https://github.com/mechanema/krixis/issues/7
[#8]: https://github.com/mechanema/krixis/issues/8
[#9]: https://github.com/mechanema/krixis/issues/9
[#10]: https://github.com/mechanema/krixis/issues/10
[#11]: https://github.com/mechanema/krixis/issues/11
[#12]: https://github.com/mechanema/krixis/issues/12
[#13]: https://github.com/mechanema/krixis/issues/13
[#14]: https://github.com/mechanema/krixis/issues/14
[#15]: https://github.com/mechanema/krixis/issues/15
[#16]: https://github.com/mechanema/krixis/issues/16
[#17]: https://github.com/mechanema/krixis/issues/17
[#18]: https://github.com/mechanema/krixis/issues/18
[#19]: https://github.com/mechanema/krixis/issues/19
[#20]: https://github.com/mechanema/krixis/issues/20
[#21]: https://github.com/mechanema/krixis/issues/21
[#22]: https://github.com/mechanema/krixis/issues/22
[#23]: https://github.com/mechanema/krixis/issues/23
[#25]: https://github.com/mechanema/krixis/issues/25
[#33]: https://github.com/mechanema/krixis/issues/33
[#34]: https://github.com/mechanema/krixis/issues/34
[#39]: https://github.com/mechanema/krixis/issues/39
[#40]: https://github.com/mechanema/krixis/issues/40
[#41]: https://github.com/mechanema/krixis/issues/41
[#50]: https://github.com/mechanema/krixis/issues/50
[#51]: https://github.com/mechanema/krixis/issues/51
[#52]: https://github.com/mechanema/krixis/issues/52
[#55]: https://github.com/mechanema/krixis/issues/55
[#60]: https://github.com/mechanema/krixis/issues/60
[#74]: https://github.com/mechanema/krixis/issues/74
[#82]: https://github.com/mechanema/krixis/issues/82
[#86]: https://github.com/mechanema/krixis/issues/86
[#87]: https://github.com/mechanema/krixis/issues/87
[#88]: https://github.com/mechanema/krixis/issues/88
[#95]: https://github.com/mechanema/krixis/issues/95
