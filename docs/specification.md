# Krixis Specification

Krixis is an agentic software factory in Rust on Cloudflare that turns an intent into a verified pull request. A
human reviews every pull request and decides to merge it.

Status: work in progress, last updated on 2026-12-11. The tracking issue is [#25].

## How to Read This Specification

- Each section starts with the records and issues that decide it.
- **Decided** means an accepted Architecture Decision Record (ADR) in [`docs/adr`](adr/README.md): [ADR-0001] for
  [#4], [ADR-0002] for [#5] and [ADR-0003] for [#13].
- **Proposed** means an open issue. The text states what the issue proposes. It can change before the issue is closed.
- **Proposed here** means this specification proposes the point, and no issue or ADR covers it yet. These points wait
  for the maintainer's review.
- Every point that is still undecided is listed in [Open Questions](#13-open-questions).
- Facts about Cloudflare, `workers-rs` and GitHub were checked on 2026-12-02, and each one links its source.
  `workers-rs` means release v0.9.0 (2026-11-11), the latest release on that date.

## Contents

1. [Purpose and Scope](#1-purpose-and-scope)
2. [Principles](#2-principles)
3. [Glossary](#3-glossary)
4. [Architecture](#4-architecture)
5. [Trust Boundaries and Credentials](#5-trust-boundaries-and-credentials)
6. [Run Lifecycle](#6-run-lifecycle)
7. [Gates](#7-gates)
8. [Artifact Contracts](#8-artifact-contracts)
9. [GitHub Integration](#9-github-integration)
10. [Operations](#10-operations)
11. [Platform Constraints](#11-platform-constraints)
12. [Roadmap and Evaluation](#12-roadmap-and-evaluation)
13. [Open Questions](#13-open-questions)

## 1. Purpose and Scope

Decided by [ADR-0001] and [ADR-0003]. Proposed in [#15] and [#24].

### What Krixis Does

Krixis takes an intent and returns a pull request that passed every gate. An intent comes from one of three sources:

- a GitHub issue that an authorized person labels `krixis/run` ([ADR-0003]);
- a schedule that the operator defines in the Worker configuration ([ADR-0003]);
- a command from the `krixis` command-line tool. How the command authenticates is open ([ADR-0003]).

Each intent becomes a run. The run plans the change, writes it in a sandbox, checks it and opens a pull request. A human
reviews the pull request and decides whether to merge it.

### Non-Goals

Krixis never:

- merges a pull request;
- pushes to a protected branch. It pushes to a fork that it owns, never to a managed repository ([#15]);
- approves its own pull requests, or bypasses branch protection. GitHub does not let a pull request author approve their
  own pull request ([GitHub: required reviews]). Rulesets on each managed repository require a human approval ([#15]);
- changes repository roles or collaborators. Its GitHub App has no permission to do so ([ADR-0003]).

### MVP Scope

[#24] proposes a narrow first version:

- one trigger: the `krixis/run` label on an issue;
- one managed repository;
- Rust projects only.

The roadmap ([`docs/roadmap.md`][roadmap]) orders the work. See [Roadmap and Evaluation](#12-roadmap-and-evaluation).

## 2. Principles

Decided by [ADR-0001], [ADR-0002] and [ADR-0003]. Proposed in [#9], [#17] and [#19].

1. **Verify, then Decide, then Generate.** Deterministic checks run first. A Decision Model only answers what no
   deterministic check can answer. A generative model writes plans and code, and each of its outputs goes through the
   checks. No blocking predicate depends on a Decision Model alone ([#9]).
2. **No code change without a validated plan.** The Coder starts only after the plan passed the plan gate. A short track
   still writes a light plan, and that plan goes through the same gate ([#19]).
3. **Every input is untrusted.** Issue text, comments, repository content, tool output and model output are data, never
   instructions. Decision Models read the same untrusted text, so injected text can sway them ([#9]). The agents can
   neither read nor change who is authorized ([ADR-0003]).
4. **Least privilege at each hop.** Each component holds only the credentials its job needs. The sandbox holds none
   ([ADR-0002]). Only the ingress holds the allow-lists ([ADR-0003]). GitHub tokens are minted per write, for one
   repository, with the minimum permissions ([#15]).
5. **Every transition is auditable.** The run's Durable Object is the single source of truth for a run ([ADR-0001]).
   Transitions and decision records are append-only and tamper-evident ([#17]).

## 3. Glossary

| Term               | Meaning                                                                                                                                                    |
| ------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Intent             | A request to change one repository, normalized by the ingress: its source, repository, issue, requester and constraints. Stored as `intent.json`.          |
| Run                | One attempt to turn one intent into a pull request. One Durable Object holds its state ([ADR-0001]).                                                       |
| `run_id`           | The identifier of a run. It is derived from the trigger and names the run's Durable Object ([#20]).                                                        |
| Requester          | The person whose label started the run. It is not the issue author ([ADR-0003]).                                                                           |
| Phase              | The named state of a run, such as planning or waiting for a human. [#19] fixes the names.                                                                  |
| Event              | An input to the state machine: a webhook, the result of a command, or a timer that fired ([ADR-0001]).                                                     |
| Command            | An action that the state machine asks for: a model call, a sandbox call, a GitHub write. The Durable Object runs it and feeds the result back as an event. |
| Control plane      | The Workers and Durable Objects of Krixis. They hold every credential.                                                                                     |
| Sandbox            | The Cloudflare Container that runs builds, tests and file operations for one run. It holds no credential ([#6], [ADR-0002]).                               |
| Agent              | A generative model in a tool-use loop. The Architect plans, the Coder writes code and the Critic reviews it ([ADR-0002]).                                  |
| Hard gate          | A deterministic check with a pass or fail result, and no model: format, lint, tests, secret scan, final diff ([#9], [#10]).                                |
| Decision Model     | A model that answers closed questions (yes or no, a choice, a score) with a confidence ([#8]).                                                             |
| Decision gate      | A gate that asks a Decision Model the questions of a rubric and turns the answers into a verdict ([#18]).                                                  |
| Rubric             | A versioned list of questions for one decision gate: each question's kind, expected answer or minimum score, and whether it blocks ([#18], [#21]).         |
| Decision record    | The stored result of a decision gate: rubric, provider, model, answers with their confidence, and verdict ([#8], [#17]).                                   |
| Verdict            | The outcome of a gate. Each gate has its own set of outcomes ([#19]).                                                                                      |
| Managed repository | A repository listed in `managed_repositories`. Krixis writes to no other repository, except its own fork ([#14], [#15]).                                   |

## 4. Architecture

Decided by [ADR-0001], [ADR-0002] and [ADR-0003]. Proposed in [#6], [#8] and [#20]. The limits of Wasm in a Worker are
decided in [#21].

```mermaid
flowchart LR
    gh["GitHub webhooks"] --> ingress["krixis-ingress Worker"]
    ingress --> queue[("Intake queue")]
    queue --> consumer["krixis-worker: queue consumer"]
    consumer --> run["Run Durable Object, one per run_id"]
    run --> sandbox["Sandbox Container: krixis-sandbox-agent"]
    run --> llm["LLM provider or AI Gateway"]
    run --> decider["Decision Model provider"]
    run --> api["GitHub API, one client"]
    run --> r2[("R2: run artifacts")]
    run --> d1[("D1: run index")]
    cron["Cron jobs: audit, stuck runs"] -.-> api
    cron -.-> d1
```

The same components, grouped by the credentials they hold ([Trust Boundaries and Credentials](#5-trust-boundaries-and-credentials)).
Components tagged SPEC are not built yet.

![Krixis architecture: GitHub, the ingress Worker and the intake queue, the run Durable Object that holds the keys, the sandbox that holds nothing, run storage and the model providers](images/architecture.svg)

Where they run on Cloudflare, and which Worker binds what:

![Krixis on Cloudflare: the krixis-ingress Worker with its own D1 and secrets, the intake queue, the krixis-worker Worker with the run Durable Object, the sandbox Container with no internet, R2, D1 and AI Gateway](images/cloudflare-deployment.svg)

### Ingress Worker and Queue

Decided by [ADR-0003]. Proposed in [#20].

- `krixis-ingress` is a Worker of its own. It checks the webhook signature, the kill switch, the event, the
  repository and the sender, then enqueues the intent. [GitHub Integration](#9-github-integration) gives the order.
- It answers GitHub at once. GitHub expects a `2XX` answer within 10 seconds ([ADR-0003]).
- A Cloudflare Queue sits between the ingress and the orchestrator ([#20]). The queue consumer, in `krixis-worker`,
  delivers each message to the run's Durable Object.
- A queue consumer retries a failed message 3 times by default (`max_retries`), with an optional delay (`retry_delay`).
  After the last retry, the message goes to a dead-letter queue if one is configured, and is deleted otherwise. When one
  message of a batch fails, the whole batch is retried, unless messages were acknowledged one by one
  ([Queues: batching and retries], [Queues: dead letter queues]).
- `workers-rs` supports queue consumers behind its `queue` feature (`#[event(queue)]`), and retries with a delay
  (`QueueRetryOptions`) ([workers-rs `worker-macros`], [workers-rs `queue.rs`]).
- [#20] proposes retries with backoff and a dead-letter queue. A delivery that arrives twice does no harm: the `run_id`
  names the Durable Object, and the Durable Object drops an event it already applied ([ADR-0001]).

### Run Orchestrator

Decided by [ADR-0001].

- One Durable Object per `run_id` is the single source of truth for the run: phase, counters, budget and diff hashes.
- The state machine is a pure function in `krixis-core`: `(state, event) -> (state, commands)`. It does no I/O and
  reads no clock. The Durable Object passes the time and new identifiers in as inputs.
- Each event goes through the same loop: load the state, drop the event if it was already applied, run the transition,
  store the new state with the pending commands in one transaction, run the commands, and feed each result back as an
  event. Each command carries an idempotency key.
- Every deadline is a row of a schedule table in SQLite storage. The single alarm of the object is set to the earliest
  row.
- Long work never runs inside a handler. The Durable Object starts it, records it as in flight, and resumes when its
  result arrives as an event.
- Only the alarm runs commands, one wake at a time. Before it runs an attempt of a command, the Durable Object stores a
  started marker for it. An attempt that started and has no stored result was cut by an eviction, and never runs again
  blindly: a sandbox job is looked up by its job id; a file operation or an artifact write runs again, since both are
  idempotent; a model, Decision Model or GitHub call is fed back as `CommandFailed`, and the command retries decide
  ([#60]).
- The transaction that stores a new state also stores the records of the audit trail that the event produced: its
  decision record and its transition record. The Durable Object appends them to R2 after the transaction, never before
  ([Audit Trail and Retention](#audit-trail-and-retention)).
- The Durable Object is not a public endpoint. Events reach it from the queue consumer, after the ingress checks.

### Agents and LLM Access

Decided by [ADR-0002]. The crate, the provider and the credentials are decided in [#33].

- The Architect, the Coder and the Critic run their tool-use loop in the run's Durable Object. The sandbox runs tools.
  It does not run an agent harness.
- One step is one model call and the tool calls it asks for. Each step is stored before the next one starts, and the
  loop continues on an alarm.
- The run state machine of `krixis-core` sequences the steps: a model call, then each tool call with its policy
  verdict, then the next model call ([#40]). `krixis-agent` sits between the state machine and the model, and builds
  for Wasm and native, so the run's Durable Object and the local runner ([#23]) share it. It builds each Anthropic
  Messages request from the agent's conversation, turns the reply into the step the state machine reads (tool calls, or
  the end of the agent's turn) and its usage into a cost, and turns tool outputs into tool results. It does no I/O
  itself: the model client sits behind a trait, with an implementation that replays recorded responses.
- Each file or shell tool call goes through the policy checks ([#11], [#12]), then to `krixis-sandbox-agent`.
- Model calls go through Cloudflare AI Gateway, to the Anthropic Messages API (`/anthropic/v1/messages`). Another
  provider needs only another implementation of the model client trait.
- The Anthropic key is stored in AI Gateway (bring your own key, backed by Secrets Store). The Worker holds only the
  gateway token, and the sandbox holds neither. The gateway requires authentication and provider credentials, so a
  request without a stored key fails instead of falling back to Unified Billing. Payload logging is off, so the gateway
  keeps no prompt and no diff ([#17]).
- The Durable Object reads the usage of each model call from the `usage` field of its response, and stops the run when
  the budget is spent.
- The conversation of each agent lives in the SQLite storage of the run's Durable Object. It is stored in the same
  transaction as the state that its step produces ([#60]). A tool output above the size threshold is stored in R2, and
  the conversation holds its preview ([Agent Context](#agent-context), [#22]).
- `retrieve_context` is the one tool that does not reach the sandbox: it reads a range of a stored output of its run from
  R2. It goes through the policy checks like the other tools.

### Sandbox

Proposed in [#6] and built in [#49]. Credentials decided by [ADR-0002].

- The sandbox is a Cloudflare Container owned by the run's Durable Object. Krixis drives it from Rust.
- The `workers-rs` `Container` exposes `running`, `start`, `wait_for_exit`, `destroy`, `signal` and `get_tcp_port`. Its
  startup options are `entrypoint`, `enable_internet` and `env`. It has no `exec` ([ADR-0002],
  [workers-rs `container.rs`]).
- The container image runs `krixis-sandbox-agent`, a native Rust HTTP server. It exposes exec (argv, working
  directory, timeout, output limits), read, write and diff ([#6]). It also takes the crates of the lockfile, and
  unpacks them outside the workspace ([#51]).
- `krixis-sandbox-client` reaches the agent through `get_tcp_port`, from the run's Durable Object.
- The agent resolves real paths, symlinks included, before any read or write. It refuses paths outside the workspace.
- Containers start with `enable_internet(false)`. A build gets the crates of crates.io that its lockfile lists through
  the crate prefetch: the control plane fetches them before any command runs, and the agent unpacks them in the crate
  directory ([Sandbox Egress](#sandbox-egress), [#51]). Under `wrangler dev`, a request from the container to the
  internet gets no answer ([Containers](#containers), [#52]).
- A long command cannot be one blocking call, because each step must fit in one alarm. The agent runs each command as a
  job: the Durable Object starts it, then polls its status. Each status carries the agent's boot id, so a restarted
  container shows ([#49]).

### Storage

Decided by [ADR-0001] and [ADR-0003]. Proposed in [#7], [#8], [#14] and [#22]. How a Worker holds an artifact body is
decided in [#21].

| Store                              | Holds                                                                                                                                                                                                    |
| ---------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Durable Object SQLite storage      | Run state, applied event ids, pending commands, schedule table ([ADR-0001]). The head of the run's hash chain, and the records of the audit trail not yet in R2 ([#17]).                                 |
| R2                                 | Run artifacts under `runs/<run_id>/`: intent, plans, patches, large tool outputs, full hard gate logs ([#22]). The audit trail under `audit/<run_id>/`: decision records and transition records ([#17]). |
| D1, bound to `krixis-worker`       | Run index, one row per run, written on each state change ([ADR-0001], [Run Index](#run-index)). Calibration scores ([#8]).                                                                               |
| D1, bound only to `krixis-ingress` | Requester records ([ADR-0003]).                                                                                                                                                                          |
| A Durable Object for GitHub writes | Daily write count per repository ([#14]).                                                                                                                                                                |
| Workers KV, bound to both Workers  | The global kill switch, under the key `state` ([#16]).                                                                                                                                                   |

The run index is a derived view. When it disagrees with the run's Durable Object, the Durable Object wins
([ADR-0001]). A Worker never holds a whole repository: the tarball streams from GitHub to the sandbox. It holds a patch
whole only under a cap, and R2 copies it from one key to another as a stream
([Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker), [#21]).

### Run Index

Decided by [ADR-0001]. Built in [#74].

The run index is one row per run, in the D1 database `krixis-run-index`. Only `krixis-worker` binds it, as
`RUN_INDEX`. The run's Durable Object writes the row on each state change. The stuck-run detector reads it
([Stuck-Run Detector](#stuck-run-detector)), and the evaluation harness of the [roadmap] computes the merged share and
the cost per pull request from it.

- **One row, one definition.** The row is `IndexRow` in `krixis-orchestrator`, which builds for Wasm and native
  ([Workspace](#workspace)). The Worker writes it to D1, and the local runner to a file ([Local Mode](#local-mode)),
  both through the port `RunIndex`.
- **Schema.** The SQL migrations under `crates/krixis-worker/migrations` create the table `run_index`. Wrangler applies
  them in order, and records each one it applied ([D1: migrations]). A change of the schema is a new migration.
- **Numbers.** The Worker binds each number as a JavaScript number. D1 writes it as `REAL`, and the table is `STRICT`,
  so its `INTEGER` columns store an integer, or refuse a number with a fraction ([D1: type conversion]). A JavaScript
  number holds every integer up to 2^53 - 1. The Worker refuses a larger one, rather than round it.

| Field        | D1 type             | Holds                                                                                            | Why                                                                                     |
| ------------ | ------------------- | ------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------- |
| `run_id`     | `TEXT`, the key     | The [`run_id`](#run_id).                                                                         | One row per run: the key of the upsert.                                                 |
| `repository` | `TEXT` or `NULL`    | The managed repository, `owner/name` in lowercase. `NULL` when the intent names none.            | The metrics of the roadmap are per managed repository. A local run may name none.       |
| `issue`      | `INTEGER` or `NULL` | The number of the issue of the run. `NULL` when the intent names none.                           | Leads from the row to the issue, and from the issue to its pull request.                |
| `state`      | `TEXT`              | The name of the state, such as `HardGates` ([States](#states)).                                  | A person or a query reads it without decoding.                                          |
| `phase`      | `TEXT`              | The state as JSON, with the reason of an escalation or a close, such as `{"escalated":"stuck"}`. | `Escalated` and `Closed` are recorded in the run index with their reason.               |
| `terminal`   | `INTEGER`, 0 or 1   | 1 when the state is terminal.                                                                    | The detector reads only the runs that are not terminal, through an index.               |
| `changed_at` | `INTEGER`           | When the run entered the state, in milliseconds since the Unix epoch.                            | The detector reads the runs whose state has not changed since a time.                   |
| `cost`       | `INTEGER`           | The cost that the run had spent then, in the unit of its budget ([Limits](#limits)).             | The cost per pull request adds it up over the runs. The run's Durable Object meters it. |
| `revision`   | `INTEGER`           | The number of state changes of the run then, 1 in `Triage`.                                      | Orders the writes of one run.                                                           |

**Writing the row.**

- `UpdateRunIndex` carries the new state, its revision and the time of the change. The run state machine raises the
  revision by one on each state change. The revision and the time are part of the run state, and are stored with it
  ([Run Orchestrator](#run-orchestrator)).
- After each event and each wake, the run's Durable Object stores its state, sets its alarm, then writes the row of the
  last `UpdateRunIndex` of the call. A call that changes the state twice writes one row: the last row holds every field.
- The write is an upsert keyed by `run_id`, which replaces the row only with a higher revision:
  `ON CONFLICT (run_id) DO UPDATE ... WHERE excluded.revision > run_index.revision`. The same row written twice changes
  nothing, and an older row never replaces a newer one.
- The revision orders the writes, and the time does not. While an object waits for D1, another event or a wake of the
  same object can run: input gates protect only storage operations ([Rules of Durable Objects]). And a Worker's clock
  advances only after I/O, so two changes can carry the same time ([Workers: performance]).
- A write that fails logs one JSON line at error level, with the run, the state and the revision. It does not fail the
  event or the wake, and raises no alert: the index is a derived view, and the run's Durable Object wins
  ([ADR-0001]).

**Catching up.**

- The next state change writes the whole row again. A row left behind by a failed write, or by a crash between the
  commit of the state and the write, catches up then.
- A run that changes state no more, such as a terminal run whose last write failed, keeps an old row that is not
  terminal. The detector reports it once that row is 30 minutes old. A report, `StuckReported`, asks for the row of the
  current state again, at the same revision and time: the upsert takes it only when the stored row is older.
- Accepted: a run whose every write fails has no row, and the detector does not read it. Its own alarm still drives it.
- Accepted: the cost of the row is the cost at the last state change. A call that was in flight when the run ended is
  charged when its reply arrives, with no state change, so the row of a terminal run can miss the cost of that call.

**Open:** the merged share needs to know which pull requests a human merged. The row holds neither the pull request nor
its merge. Once GitHub writes are on, the rows in `Delivered` count the pull requests opened. Where the evaluation
harness reads the merges is open ([#24]).

The evaluation harness reads the rows through the trait `IndexReader` of `krixis::eval` ([#34]). The file index of
local mode implements it, and a reader of D1 would implement it too. How a native reader reaches D1, outside the Worker
that binds it, is open.

### Decision Providers

Proposed in [#8]. [#47] built the trait, the mock decider, the fallback decider and the cache key. [#86] made the
fallback decider the decider of the run's Durable Object. [#95] added Clef on Workers AI as a shadow decider. [#50]
tracks the provider adapters and their calibration.

- `krixis-decider` defines a `Decider` trait. It takes a rubric and a context, and returns a decision record.
- A mock decider serves tests and the local mode ([#23]).
- A fallback decider uses a generative model with constrained decoding on a JSON Schema, where answers are `enum`
  values.
- A provider adapter is written only after reading the provider's published API contract. Each candidate is a
  hypothesis, not a supported provider. On 2026-12-02:
  - the AI/ML API documentation has a page for Jev (model id `typesafe/jev`), with a `POST /v1/decisions` endpoint
    ([Jev on AI/ML API]);
  - the OpenAI API reference has a "Create a decision" page (`POST /v1/decisions`), where only `gpt-6-luna` is
    supported ([OpenAI API: decisions]);
  - [#8] found no published source for `gemini-decision-1`. This specification did not check it again;
  - on 2026-12-11, Workers AI hosts Clef and Clef-flash, Decision Models that "follow the System One API"
    ([Workers AI: Clef launch]). Clef stays a candidate until [#50] calibrates it: it runs as a shadow decider only.
- Thresholds are set per provider, model and rubric version, and calibrated against a labelled set. Calibration scores,
  such as the Brier score, are stored in D1.
- The decision cache key hashes canonical JSON, and includes the provider, the model version and the rubric version.

**The fallback decider in the Worker.** Built in [#86]. The facts below were checked on 2026-12-10.

- The run's Durable Object builds the fallback decider over the model client of the agents: the same AI Gateway, gateway
  token and timeout ([Agents and LLM Access](#agents-and-llm-access), [#33]). Its transport,
  `krixis_orchestrator::decider::MessagesTransport`, sends one Anthropic Messages request per decision. It adds no
  HTTP client.
- The request carries the JSON Schema of the rubric in `output_config.format`, as
  `{"type": "json_schema", "schema": ...}`: structured outputs. The model returns one JSON object that follows the
  schema, in the text block of its reply. The schema fits the limits of structured outputs: string `enum` values,
  `required` and `additionalProperties: false` on every object, no numeric constraint such as `minimum`, and no
  optional property ([Anthropic: structured outputs]).
- A forced tool with an input schema is the other way to get a fixed JSON shape. Claude Fable 5.2 and 5.1, Claude
  Mythos 5.2 and 5.1, Claude Opus 5.5 and Claude Sonnet 5.5 answer `tool_choice` `any` or `tool` with HTTP 400. The
  same page points to structured outputs for a reply in a fixed JSON shape ([Anthropic: define tools]). So the request
  sends no `tools` and no `tool_choice`.
- The request sends no `thinking`, no sampling parameter and no `fallbacks`. With server-side fallbacks, another model
  could answer, while the decision record, the cache key and the calibrations name the model of the settings.
- AI Gateway reaches Anthropic on its provider-native endpoint, which takes the native API format of the provider
  ([AI Gateway: provider native], [AI Gateway: Anthropic]). No Cloudflare page names `output_config`, or says that the
  gateway forwards the body unchanged. The first decision of a deployed run checks it ([#87]).
- The transport reads `stop_reason`, never the text:
  - `end_turn`: the text blocks of the reply, without its `thinking` blocks. Claude Opus 5.5 always thinks
    ([Anthropic: models overview]).
  - `refusal`: every answer is unreadable ([Answers](#answers)).
  - `max_tokens` or `model_context_window_exceeded`: the call fails. A cut reply may not follow the schema
    ([Anthropic: structured outputs]).
  - An error of the gateway, error 2044 included, fails the call with the message of the gateway client. That message
    holds no credential and no byte of the reply.
  - A failed call gives the run `CommandFailed`, and the command retries apply ([Answers](#answers)).
- The model is a setting, not a constant: `decider` in `KRIXIS_RUN_SETTINGS`, with `model`, `max_tokens` and `effort`.
  A new model needs no new build, and starts again from the uncalibrated thresholds. The thinking tokens count in
  `max_tokens`, so the limit leaves room for them. Set `effort`: the default differs between models, `medium` for
  Claude Opus 5.5 ([Anthropic: models overview]). `decider_estimate` covers the cost of one call.
- Settings with no `decider`, or a gateway that is not configured, fail each decision call with the reason.
- Each decision record names the provider `anthropic`, the model id as both the model and the model version, and the
  version of the rubric. "Every Claude model ID is a pinned snapshot, including the dateless IDs used from the 4.6
  generation on" ([Anthropic: models overview]).
- Structured outputs do not guarantee the case of an `enum` value, typically for the first letter of a word after a
  space ([Anthropic: structured outputs]). The values of the schema are `yes`, `no` and `1` to `5`, with no space. An
  answer in another case is of the wrong kind: it is unreadable, and fails closed.

**Clef in shadow.** Built in [#95]. The facts below were checked on 2026-12-11, on the model pages of Clef and
Clef-flash and their raw API schemas ([Workers AI: Clef], [Workers AI: Clef-flash]), unless another source is named.

| Model        | Model id                    | Parameters | Context window | Price per million input tokens |
| ------------ | --------------------------- | ---------- | -------------- | ------------------------------ |
| `clef`       | `@cf/cloudflare/clef`       | 27B        | 65,536 tokens  | $0.24                          |
| `clef-flash` | `@cf/cloudflare/clef-flash` | 9B         | 24,576 tokens  | $0.038                         |

- Output tokens are free. Beyond the free allocation of 10,000 neurons a day, Workers AI needs Workers Paid
  ([Workers AI: pricing], updated 2026-12-09). The launch post gives both models a context of 64K tokens
  ([Workers AI: Clef launch], 2026-10-01): it contradicts the 24,576 tokens of the page of Clef-flash. Krixis keeps the
  smaller one.
- The request holds `model` (`clef` or `clef-flash`), `state` (the material, a string) and `questions`: 1 to 64 typed
  questions keyed by an id of letters, digits, `_`, `.` and `-`, 100 characters at most.
- A `noul` question has its `instructions`, and its answer is `{"type": "noul", "noul": p}`: `p` is the probability
  that the answer is yes, from 0 to 1. A `noul` answer has no `confidence` field: only `choice` and `score` answers have
  one ([Workers AI: decision models], updated 2026-11-30).
- A `score` question needs `criteria`: 2 to 10 level descriptions, lowest first, indexed from 0.
- The reply holds `model`, "the model that performed the evaluation", `answers`, keyed by question id, and `usage`.
  The pages show no example of a reply, and no version of a model.
- "Long text state is truncated to fit the model's token limit." The truncation is silent.
- The errors page lists codes such as 3040, out of capacity, and 3006, request too large. It documents no JSON shape of
  a failed reply, and the shape of an error of the binding only for a call through a gateway:
  `AiGatewayError: <CODE>: <MESSAGE>` ([Workers AI: errors], updated 2026-11-06).

What the System One decider of `krixis-decider` does:

- It sends each predicate of the rubric as a `noul` question, with the text of the question as `instructions`. The
  `state` is the JSON text of the sections of the context, as the fallback decider sends it.
- It reads a `noul` answer as the answer `p >= 0.5`, with the confidence `max(p, 1 - p)`. A `confidence` field in the
  reply is not read. The rules of the unreadable answers ([Answers](#answers)) apply: a missing entry or `noul` is
  `missing`, two entries or two `noul` fields are `duplicated`, another `type` or a `noul` that is not a number is
  `wrong_kind`, and a `noul` outside 0 to 1 is `invalid_confidence`.
- It refuses a rubric with a score question, with the reason, before any call: a rubric holds no description per
  level, and its scores run from 1 to 5, not from 0.
- It refuses a request that may not fit the context window, before any call, instead of letting the model cut the
  state. The bound is seven eighths of the window, read as bytes: 57,344 bytes for Clef, 21,504 bytes for Clef-flash.
  A token covers one byte of text or more, the rule of the estimate of a model call. The decider measures the compact
  JSON of the whole request, with each character outside ASCII counted as its `\u` escape, 6 or 12 bytes. The last
  eighth is left to the prompt template of the model, which Cloudflare does not document. The `usage.input_tokens` of
  the first replies of a deployed run check the bound ([#87]).
- The model id names no version. The model version of the answers is the `model` field of the reply: a reply without
  one fails the call. The pin is only as strong as what the field holds: the first shadow answer of a deployed run
  shows its value ([#87]). The cache key hashes the provider `workers-ai`, the model id and that version.

How a run uses it:

- `deciders` in the settings names, per gate, the decider that decides, `fallback` by default, and an optional
  `shadow` with its `model` and its `estimate`. Settings that let `clef` or `clef-flash` decide a gate are refused:
  Clef stays a candidate until [#50] calibrates it. With no `shadow`, a run behaves as before.
- The Worker calls Clef through the Workers AI binding, `env.AI.run()`, not through the REST API and AI Gateway. The
  binding needs no secret; the REST API needs a token with "Workers AI - Read" and "Workers AI - Edit"
  ([Workers AI: REST API], updated 2026-12-08). `worker` 0.9.0 has `Ai::run(model, input)`, with no gateway option, so
  a shadow call leaves no gateway log. The URL of a Workers AI model behind AI Gateway, and whether the gateway wraps its
  reply, are not on the page of the Workers AI provider ([AI Gateway: Workers AI], updated 2026-09-17). Under
  `wrangler dev`, the binding fails unless it sets `remote: true` ([Workers AI: bindings], updated 2026-12-08).
- The shadow call runs in the same attempt of `CallDecider`, once the deciding decider has answered, and the attempt
  waits for it, 30 seconds at most. A failed deciding call is retried: a shadow call before it would be paid again for
  each retry. The kill switch is read again just before the shadow call, as before each call: a switch that is on, or
  that cannot be read, holds it, and nothing is sent.
- Its answers go to `runs/<run_id>/shadow/<seq>-<gate>.json` ([R2 Layout](#r2-layout)), with the run, the `seq` of the
  decision record of the attempt, the gate, the rubric version, the provider, the model, its version, the cache key
  and the answers. They change no band, no verdict and no state of the run, and stay out of `audit/`: out of the hash
  chain of the decision records and out of the bucket lock.
- A shadow call that fails, or whose answers R2 does not take, fails nothing and never reaches the context of the run.
  The Worker logs one JSON line per shadow call, `krixis.decider.shadow`: the gate, the `seq`, the model, the outcome
  and the charge, never a byte of the context. An error of the binding keeps only its code of four digits: the rest of
  its text could echo the state.
- The run is charged the `estimate` of each shadow call, failed or not, unless the kill switch held it or the decider
  refused it before it was sent ([Limits](#limits)). This is the one effect of a shadow decider on a run: it spends budget, so the run can escalate on
  its budget sooner.
- A crash during the shadow call cuts the attempt, and its retry asks the deciding decider again. A shadow record may
  then stay with no decision record of its `seq`.

### Workspace

The workspace follows [#3], with the ingress split out of `krixis-worker` as [ADR-0003] requires, the agent loop in a
crate of its own ([#33]), and the loop of the run's Durable Object in `krixis-orchestrator` ([#60]): it depends on no
`worker` crate, so the local runner ([#23]) reuses it with its own storage, sandbox and model client.

| Crate                   | Role                                                                                | Target          |
| ----------------------- | ----------------------------------------------------------------------------------- | --------------- |
| `krixis-core`           | Artifact contracts, identifiers, pure run state machine                             | Wasm and native |
| `krixis-policy`         | Deterministic rules: paths, commands, budgets, loops, gate verdicts                 | Wasm and native |
| `krixis-decider`        | Decision Model trait, mock and adapters                                             | Wasm            |
| `krixis-agent`          | Model side of the agent loop: requests, replies, tool results, no I/O ([#33])       | Wasm and native |
| `krixis-orchestrator`   | Run loop of the run's Durable Object: load, apply, store, run, behind ports ([#60]) | Wasm and native |
| `krixis-sandbox-client` | Client of the sandbox agent, from the run Durable Object                            | Wasm            |
| `krixis-sandbox-agent`  | HTTP server inside the Container                                                    | Native          |
| `krixis-rubrics`        | Build tool: validates `rubrics/*.yaml` and compiles them to JSON ([#21])            | Native          |
| `krixis-ingress`        | Ingress Worker: signature, kill switch, sender authorization, enqueue ([ADR-0003])  | Wasm            |
| `krixis-worker`         | Queue consumer and run Durable Object                                               | Wasm            |
| `krixis`                | Command-line tool and local runner ([#23])                                          | Native          |
| `krixis-website`        | Website Worker: one page that explains Krixis, and a local server                   | Wasm and native |

`krixis-worker` also hosts the cron jobs ([#16]): see [Operations](#audit-job-stuck-run-detector-and-kill-switch).

## 5. Trust Boundaries and Credentials

Decided by [ADR-0002] and [ADR-0003]. Proposed in [#7], [#12], [#14] and [#15].

### Who Holds Which Credential

| Component                                  | Holds                                                                                                                                                                                                                                                                | Never holds                                                                                                                                             |
| ------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `krixis-ingress`                           | Webhook secret (Worker secret). Static allow-list and maintainer list (Worker configuration). Requester records (its own D1). Role lookup credential: a separate GitHub App with the "Metadata" permission (read) only. Producer side of the intake queue.           | LLM keys, Decision Model keys, the factory's GitHub App key.                                                                                            |
| `krixis-worker` and the run Durable Object | LLM provider keys or an AI Gateway token ([ADR-0002]). Decision Model keys ([ADR-0002]). The factory's GitHub App private key, as a Worker secret, and its installation tokens, minted per write and held in memory for that write only ([#15]). R2 and D1 bindings. | Webhook secret, allow-lists, requester records, role lookup credential, producer side of the intake queue, any Cloudflare API token with "Queues Edit". |
| Sandbox                                    | Nothing.                                                                                                                                                                                                                                                             | Every credential: no LLM key, no AI Gateway token, no Decision Model key, no GitHub token ([ADR-0002], [#7]).                                           |

- A Durable Object's `env` holds the bindings of the Worker that defines it. This is why the ingress is a Worker of its
  own ([ADR-0003]).
- A Cloudflare API token with "Queues Edit" can publish to a queue over HTTP, so none reaches the orchestrator or the
  sandbox ([ADR-0003]).
- The factory's GitHub App has no permission to change repository roles or collaborators ([ADR-0003]).
- The cron jobs run in `krixis-worker` and hold its credentials, nothing more ([#16]). The stuck-run detector uses the
  `RUN` binding. The audit job signs the JWT of the factory's GitHub App with its private key, and mints no installation
  token.
- Both Workers bind the KV namespace of the kill switch ([#16]). Cloudflare documents no read-only binding of a KV
  namespace, so the ingress could write the switch. Neither Worker writes it: only the operator does, with Wrangler.

### Trust Boundaries

1. **GitHub to the ingress.** The ingress checks the signature before it parses anything, then authorizes the sender.
   The payload stays untrusted after these checks ([ADR-0003]).
2. **Ingress to the orchestrator.** Only `krixis-ingress` can write to the intake queue ([ADR-0003]).
3. **Run Durable Object to the sandbox.** Every tool call passes the policy checks first ([#11], [#12]). The sandbox has
   no credential and no internet access. Its output is untrusted ([ADR-0002], [#6]).
4. **Control plane to model providers.** Model output is untrusted. The budget is checked before each call
   ([ADR-0002]).
5. **Control plane to GitHub.** One client checks every write against `managed_repositories` and a daily cap ([#14]).
   Commits go to a fork ([#15]).

### Git Flow

Proposed in [#7] and [#15], and built in [#7].

1. **The base.** The base of a run is the branch of the managed repository that the pull request targets, and the
   target commit. The intent carries what it knows (`base` in [`intent.json`](#intentjson)): the queue consumer puts the
   default branch of the webhook there ([#20]). Before the first sandbox call of the run, the control plane reads what is
   missing, once: the default branch (`GET /repos/{owner}/{repo}`, `default_branch`), and the commit that the branch
   points at (`GET /repos/{owner}/{repo}/git/ref/heads/<branch>`). It keeps the base with the state of the run, so that a
   retry, the commit and the pull request use the same commit, even when the branch moves on. A run that ends before its
   first sandbox call, such as one that triage closes, reads nothing.
2. **The tarball.** The control plane downloads the tarball of the target commit
   (`GET /repos/{owner}/{repo}/tarball/{commit}`, `contents: read`) and streams it to the sandbox agent, which extracts it
   into the empty workspace (`POST /v1/workspace/seed`). Then the control plane records the baseline, which must come
   from the boot of the agent that seeded the workspace.
    - **The gate file.** Once the tarball is seeded, the control plane reads the gate file of the repository at the
      same commit, with a token that has `contents: read` ([Gate File](#gate-file), [#88]).
    - **Through the sandbox agent, not R2.** The sandbox has no credential and no internet access, so it reads neither R2
      nor GitHub: R2 would be one more copy that the control plane streams to the agent anyway. The tarball is not an
      artifact of the run, since the target commit names it. The deployment of phase 2 reads its test repository the same
      way, with `github_writes` off: no snapshot of a repository is ever uploaded to R2 ([#87]).
    - **Streamed, never held whole.** The Worker reads the response one chunk at a time and writes each chunk to the
      request to the container ([Workers: streams](https://developers.cloudflare.com/workers/runtime-apis/streams/)), so
      the 128 MB of an isolate bound one chunk, not the tarball. The control plane stops the download at 256 MiB by
      default (`sandbox.archive_max_bytes` in the settings of the loop), and the agent has caps of its own: 256 MiB of
      tarball, 2 GiB once decompressed, headers included, and 200,000 entries. Each cap fails the seed.
    - **The link is a credential.** GitHub answers `302 Found`, and documents that "for private repositories, these links
      are temporary and expire after five minutes"
      ([GitHub: download a tarball](https://docs.github.com/en/rest/repos/contents#download-a-repository-archive-tar)). A
      link that opens a private archive with no `Authorization` header carries its own credential, so the client handles
      it as a token: never logged, stored, put in an error message or sent to the sandbox. The request with the
      installation token never follows the redirect, since the Workers runtime forwards every header, `Authorization`
      included, to the target of a redirect that it follows
      ([Workers: Request](https://developers.cloudflare.com/workers/runtime-apis/request/)). The token is revoked before
      the download, which carries no credential of the client.
    - **The extraction.** The agent extracts into a staging directory of its state directory, then moves the tree into
      the workspace. It strips the one top-level directory that GitHub writes, and refuses an absolute path, a `.`, `..`
      or `.git` segment, a hard link, a device file, a FIFO, a setuid, setgid or sticky bit, a symbolic link that is
      absolute or leaves the workspace, an entry under a symbolic link, and a path written twice. A file keeps only its
      executable bit. A refused or cut tarball leaves the workspace empty.
    - **Retries.** The agent records the commit it seeded, for its boot: the same commit again answers the first seed and
      reads nothing, another commit is refused, and so is a workspace that is not empty and that this boot did not seed.
      A retry after a restart never builds on a stale or half-written workspace.
    - The tarball holds what `git archive` writes: a file marked `export-ignore` is missing, and `export-subst` changes
      another. A patch that touches such a file fails the commit of step 5, since its old side is not the base commit.
3. **The patch.** The sandbox produces a binary-safe patch: `git diff --cached --binary --full-index --no-renames`
   against the baseline tree, with Git 2.47.3 and no configuration, hook, external diff or text conversion
   ([Final Diff Gate](#final-diff-gate)). The control plane stores it in R2 under `runs/<run_id>/`, as it is: under
   `context/` for each `Coding` iteration, and the final one under `patches/` in `Publishing`
   ([R2 Layout](#r2-layout)).
4. **The gates.** The final diff gate ([#10]) and the secret scan read that stored patch. `Publishing` runs the final
   diff gate again on the final patch before the commit.
5. **The commit.** The control plane builds the commit from the patch that the gate read, never from a file of the
   sandbox, on the fork, with the Git Data API ([GitHub: blobs], [GitHub: trees], [GitHub: commits],
   [GitHub: references]). A blob accepts `utf-8` or `base64` content. A tree entry has a mode: `100644`, `100755`,
   `040000`, `160000` or `120000`; the final diff gate rejects the modes it does not allow before any of these calls. See
   [Pull Requests from a Fork](#pull-requests-from-a-fork).
6. **The pull request.** It opens from the branch of the run on the fork to the branch of the base.
7. No GitHub token appears in the sandbox environment, files or logs ([#7]). The control plane passes the container no
   variable (its startup options set none), the agent passes each job only `PATH`, `HOME`, the locale and the
   directories of the toolchain, and no request of the control plane to the agent carries an installation token, the App
   JWT or the link of a tarball. A test runs a whole
   run, from the intent to the pull request, with the real GitHub client over a fake GitHub, and looks for each of them
   in every request to the sandbox agent, in the logs, in the artifacts and in the state of the run. Commands that
   reach GitHub, such as `git clone`, `git fetch` and `git push`, are denied in the sandbox ([#12]).

## 6. Run Lifecycle

Decided by [ADR-0001], [ADR-0002] and [ADR-0003]. Proposed in [#16], [#18] and [#19].

The run state machine is the pure function of the [Run Orchestrator](#run-orchestrator). This section gives its states,
its transitions, the outcomes of each gate, its events and commands, and its limits. The agent loop ([#33]) runs inside
these states. Each rule names its status. A value marked **proposed here** is a first default that waits for the
maintainer's review.

### Gaps Closed by #19

| Gap                                      | Rule                                                                                                    | See                                         |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------- |
| Short track                              | Triage picks a light or a full track. Both tracks write a plan, and the plan gate checks both.          | [Gate Outcomes](#gate-outcomes)             |
| Plan attempts                            | The bound counts every plan, the first one included.                                                    | [Limits](#limits)                           |
| Remediation loop                         | A bound on the returns to the Coder, then `Escalated`.                                                  | [Limits](#limits)                           |
| After a pull request review gate failure | The fix goes through the hard gates, then straight back to the pull request review gate.                | [States](#states)                           |
| Clarification                            | A deadline closes the run. Only the requester or a maintainer resumes it.                               | [Waiting for a Human](#waiting-for-a-human) |
| Duration                                 | The time spent waiting for a human does not count, and neither does the time spent in `Suspended`.      | [Limits](#limits)                           |
| Sterile loop                             | A patch equal to the patch of any earlier iteration, or an empty patch, stops the run.                  | [Limits](#limits)                           |
| Outcomes                                 | One outcome set per gate.                                                                               | [Gate Outcomes](#gate-outcomes)             |
| Budget metering                          | Check an estimate before each call, and charge the reported cost after it, in the run's Durable Object. | [Limits](#limits)                           |

### States

Proposed in [#19]. The glossary calls these states phases.

| State           | Kind     | What happens                                                                                        |
| --------------- | -------- | --------------------------------------------------------------------------------------------------- |
| `Triage`        | Active   | The triage gate reads the intent, and the answers of the requester or a maintainer after a resume.  |
| `AwaitingHuman` | Waiting  | The run asked a question on the issue, and waits for the requester or a maintainer.                 |
| `Planning`      | Active   | The Architect writes `plan.json` for the track that triage picked.                                  |
| `PlanGate`      | Active   | The plan gate checks the plan.                                                                      |
| `Coding`        | Active   | The Coder changes the code in the sandbox. The iteration ends with a patch against the base commit. |
| `HardGates`     | Active   | Format, lint, tests and secret scan in the sandbox, then the final diff gate on the patch.          |
| `CriticReview`  | Active   | The Critic reviews the patch.                                                                       |
| `PrReviewGate`  | Active   | The pull request review gate decides.                                                               |
| `Publishing`    | Active   | The control plane stores the final patch in R2, then opens the pull request, ready or draft.        |
| `Suspended`     | Waiting  | The kill switch is on. The run holds its next command and keeps the state it left.                  |
| `Delivered`     | Terminal | The patch is stored and the pull request is open. A human decides whether to merge it.              |
| `Escalated`     | Terminal | A human takes the run over. No pull request is opened.                                              |
| `Closed`        | Terminal | The run ended without a pull request and without an escalation.                                     |

```mermaid
stateDiagram-v2
    [*] --> Triage
    state "Active states" as Active {
        Triage --> Planning: light or full
        Planning --> PlanGate: plan written
        PlanGate --> Planning: revise, attempts left
        PlanGate --> Coding: pass
        Coding --> HardGates: new patch
        HardGates --> Coding: fail, rounds left
        HardGates --> CriticReview: pass, no fix asked yet
        HardGates --> PrReviewGate: pass, after a fix
        CriticReview --> Coding: changes, rounds left
        CriticReview --> PrReviewGate: approve
        PrReviewGate --> Coding: fix, rounds left
        PrReviewGate --> Publishing: ready or draft
    }
    Triage --> AwaitingHuman: clarify
    Triage --> Closed: clarify, no GitHub writes yet
    Triage --> Escalated: escalate
    AwaitingHuman --> Triage: requester or maintainer answers
    AwaitingHuman --> Closed: deadline passed, or label removed (proposed)
    AwaitingHuman --> Suspended: deadline passed, kill switch on
    PlanGate --> Escalated: escalate, or revise with no attempts left
    Coding --> Escalated: sterile loop
    HardGates --> Escalated: fail, no rounds left
    CriticReview --> Escalated: changes, no rounds left
    PrReviewGate --> Escalated: escalate, or fix with no rounds left
    Publishing --> Delivered: patch stored, pull request opened
    Active --> Escalated: budget, duration or command retries spent
    Active --> Closed: label removed (proposed)
    Active --> Suspended: kill switch on
    Suspended --> Active: kill switch off
    Suspended --> AwaitingHuman: kill switch off, new deadline
    note right of Suspended: returns to the state it left
    Delivered --> [*]
    Escalated --> [*]
    Closed --> [*]
```

- The edges that leave the `Active states` box apply to each active state: the budget, the duration and the retries of
  a command ([Limits](#limits)), the kill switch ([Kill Switch](#kill-switch)), and the label removal
  ([Removing the Label](#removing-the-label)).
- The agents run their loop in `Planning` (the Architect), `Coding` (the Coder) and `CriticReview` (the Critic). One
  step is one model call and the tool calls it asks for ([ADR-0002]).
- The tool watchdog runs at each shell command of the Coder that the allowlist marks for review. It is a check inside
  `Coding`, not a state ([#12]).
- The hard gates include the final diff gate ([#10]).
- After a pull request review gate failure, the fix goes through the hard gates, then straight back to the pull request
  review gate ([#19]). Once the gate has returned `fix`, the Critic does not review the run again.
- Proposed here: a run never goes back to `Planning` once `Coding` starts. A plan that proves wrong ends in `Escalated`,
  so the plan attempts stay the only bound on planning.
- In the first two phases of the [roadmap], Krixis writes nothing to GitHub. There, `Publishing` only stores the
  patch, and `Delivered` means that the patch is stored. A `clarify` outcome stores the question in R2, and the run
  moves to `Closed`, because nobody could read a question that is not posted. From phase 3, `Publishing` also commits to
  the fork and opens the pull request ([Git Flow](#git-flow)), and `clarify` posts the question and moves the run to
  `AwaitingHuman`.
- `Escalated` and `Closed` are recorded in the run index. Once GitHub writes are on, the run also posts a comment on the
  issue that says why. This is proposed here.
- A terminal state is final. To try again, an authorized person removes the label and applies it again, which starts a
  new run.

### Gate Outcomes

Proposed in [#19]. Each gate and each check has its own outcome set. [Decision Gates](#decision-gates) gives the rules
that pick an outcome ([#18]).

| Gate or check            | Outcomes                               | Next state                                                                                                         |
| ------------------------ | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| Triage gate              | `light`, `full`, `clarify`, `escalate` | `Planning` with the light or the full track, `AwaitingHuman`, `Escalated`.                                         |
| Plan gate                | `pass`, `revise`, `escalate`           | `Coding`. `Planning` while plan attempts are left, `Escalated` after. `Escalated`.                                 |
| Tool watchdog            | `allow`, `deny`                        | Stays in `Coding`. The command runs, or the Coder gets the denial as the tool result.                              |
| Hard gates               | `pass`, `fail`                         | `CriticReview`, or `PrReviewGate` after a `fix`. `Coding` while rounds are left, `Escalated` after.                |
| Critic                   | `approve`, `changes`                   | `PrReviewGate`. `Coding` while rounds are left, `Escalated` after.                                                 |
| Pull request review gate | `ready`, `draft`, `fix`, `escalate`    | `Publishing`, for a ready or a draft pull request. `Coding` while rounds are left, `Escalated` after. `Escalated`. |

- Every stop that a gate or a limit decides ends in `Escalated`, which hands the run to a human. No gate stops a run
  silently.
- **Short track.** `light` asks the Architect for a light plan: the same fields as a full plan
  ([`plan.json`](#planjson)), with fewer steps. The plan gate checks it like a full plan. The track changes how much the
  Architect writes, never the states the run goes through. A `security` intent, or a complexity answer at low
  confidence, forces `full` ([#18]).
- **Remediation choice.** The pull request review gate makes it: `fix` sends the run back to the Coder, `escalate` hands
  it to a human. A choice at low confidence is `escalate` ([#18]). After a hard gate `fail` or a Critic `changes`, the
  run goes back to the Coder with no Decision Model: the next step is fixed, and the remediation rounds bound it.

### Events and Commands

Decided by [ADR-0001]. The names below are proposed here. The exact types live in `krixis-core`.

| Event            | From                                                                        | Effect                                                                                                                                                                         |
| ---------------- | --------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `IntentReceived` | The queue consumer, after the ingress checks                                | Creates the run in `Triage`.                                                                                                                                                   |
| `HumanReplied`   | The queue consumer, from a `created` comment that the ingress allowed       | Resumes a run in `AwaitingHuman`. Ignored in every other state.                                                                                                                |
| `LabelRemoved`   | The queue consumer, from an `unlabeled` event, if the proposal is confirmed | Moves a run that is not terminal to `Closed`. See [Removing the Label](#removing-the-label).                                                                                   |
| `ModelReplied`   | The result of `CallModel`                                                   | The next step of the agent, or the end of its turn. Charges the usage.                                                                                                         |
| `DecisionMade`   | The result of `CallDecider`                                                 | The outcome of a decision gate, with its decision record. Charges the usage.                                                                                                   |
| `SandboxReplied` | The result of `CallSandbox`                                                 | A tool result, a hard gate result or the patch. Charges the run time.                                                                                                          |
| `WriteDone`      | The result of `WriteArtifact` or `WriteGitHub`                              | The next command, for example the next GitHub write of `Publishing`.                                                                                                           |
| `CommandFailed`  | A command that returned an error or timed out                               | A retry after a delay, or `Escalated` when the retries run out.                                                                                                                |
| `TimerFired`     | A due row of the schedule table                                             | The clarification deadline, the duration limit, a retry, or a check of the kill switch.                                                                                        |
| `CommandHeld`    | The run's Durable Object, which read the kill switch on just before a call  | Holds the command, which did not run, and moves the run to `Suspended` ([#16]).                                                                                                |
| `StuckReported`  | The stuck-run detector                                                      | `Escalated` if the earliest timer of the run is over 30 minutes late. Else no change ([#16]). Either way, the row of the run index is written again ([Run Index](#run-index)). |

| Command                  | Does                                                                                                                   | Checked first                                              |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| `CallModel`              | One model call of the Architect, the Coder or the Critic.                                                              | Kill switch, budget.                                       |
| `CallDecider`            | One call of a decision gate.                                                                                           | Kill switch, budget.                                       |
| `CallSandbox`            | One tool call, one hard gate command, or the patch, through `krixis-sandbox-agent`.                                    | Budget. For a tool call, the policy checks ([#11], [#12]). |
| `WriteArtifact`          | Write an artifact to R2 ([R2 Layout](#r2-layout)).                                                                     | None.                                                      |
| `WriteGitHub`            | Post a comment, commit to the fork or open the pull request ([#14], [#15]).                                            | Kill switch, `managed_repositories`, daily write cap.      |
| `SetTimer`, `ClearTimer` | Add or remove a row of the schedule table.                                                                             | None.                                                      |
| `UpdateRunIndex`         | Write the run's row to the D1 run index, on each state change, and again on `StuckReported` ([Run Index](#run-index)). | None.                                                      |

- Each event carries an id, and the Durable Object drops an event it already applied. The id of a webhook event is its
  delivery id ([ADR-0001]).
- Each command carries an idempotency key ([ADR-0001]).
- The Durable Object passes the current time in with each event, so the state machine reads no clock ([#21]).

### Waiting for a Human

The resume rules are decided by [ADR-0003], and the deadline by [ADR-0001]. The deadline value and the other rules are
proposed here.

- A run that waits for a human is in the `AwaitingHuman` phase ([ADR-0001]). [ADR-0003] calls it a paused run.
- A `created` comment resumes the run when its author is the requester or a maintainer. A maintainer has the Maintain or
  Admin role on the repository, or is on the static maintainer list ([ADR-0003]).
- The requester must still pass the rules that start a run. Edited comments are ignored. The comment reaches the agents
  as untrusted input ([ADR-0003]).
- A deadline in the schedule table closes the run if nobody answers ([ADR-0001]). The run then moves to `Closed`.
- Proposed here: the deadline is 7 days after the question. A week covers a weekend and a short absence.
- Proposed here: only the triage gate asks a question. Its `clarify` outcome posts the question on the issue.
- Proposed here: the run goes back to `Triage`, which reads the intent and every answer so far. Triage can ask again,
  and each question gets a new deadline.
- Proposed here: a comment that arrives while the run is in another state does not reach the agents.
- The time spent in `AwaitingHuman` does not count toward the maximum duration ([#19]).
- How a comment finds its run is open. See [Open Questions](#13-open-questions).

### Kill Switch

Decided in [#16]. The `Suspended` state is proposed here.

- **Where it is stored.** One Workers KV namespace holds the switch, under the key `state`. `krixis-ingress` and
  `krixis-worker` both bind it as `KILL_SWITCH`: one source of truth for the ingress and every run. Only the exact value
  `off` turns the switch off. A missing key, any other value, a missing binding and a failed read all count as on: the
  switch fails closed. The operator turns it on at runtime with `wrangler kv key put` ([Wrangler: KV commands]), with no
  deploy ([how-to: shut off the factory]).
- Why KV: both Workers bind it, and the operator writes it with Wrangler, through no new route and no new secret. A
  Durable Object would need an authenticated write route on a private Worker, a binding of the ingress to a class of
  `krixis-worker`, and one global object on the path of every call ([Rules of Durable Objects]).
- The cost of KV is its delay. A change may take 60 seconds or more to reach other locations ([Workers KV: how KV
  works]), and a read is cached for 60 seconds by default ([Workers KV: read]). The reads keep that default.
- Both bindings must name one namespace, so a deployment sets its `id` in both `wrangler.jsonc` files. Without an `id`,
  automatic provisioning creates one namespace per Worker, prefixed with its name ([Wrangler: automatic
  provisioning]): two switches.
- **Where it is read.** The ingress reads it once the signature holds: an unsigned request costs no read. While the
  switch is on, every delivery is dropped with `200`. While it cannot be read, every delivery fails with `503`, which an
  operator can redeliver ([Triggers and Authorization](#triggers-and-authorization)).
- The run's Durable Object reads it with each event, at the start of each wake, and again just before it runs a
  `CallModel`, `CallDecider` or `WriteGitHub`. While the switch is on, the state machine holds the command and moves the
  run to `Suspended`. When the switch turns on between the send and the call, the call does not run: the Durable Object
  applies `CommandHeld`, with the same effect. The held attempt takes no slot of the daily write cap and mints no token.
- A switch that cannot be read logs the alert `krixis.kill_switch.unreadable` ([Alerts](#alerts)).
- **How often a suspended run checks it again.** The `KillSwitch` row of the schedule table fires `kill_switch_interval`
  after the run was suspended: 60 seconds by default, 1 millisecond at least. KV shows a change only after 60 seconds or
  more, so a shorter interval buys nothing, and a longer one delays the resume. A run sees a change within about two
  minutes. When the switch is off, the run returns to the state it left and sends the command it held.
- Only the operator ends a suspension, by turning the switch off. A comment does not.
- A run in `AwaitingHuman` sends nothing, so the switch leaves it there. If its deadline passes while the switch is on,
  the run moves to `Suspended` instead of `Closed`, and returns to `AwaitingHuman` with a new deadline. The ingress
  drops every comment while the switch is on ([Triggers and Authorization](#triggers-and-authorization)), so an answer
  sent then never reached the run.
- A run that reaches `Escalated` or `Closed` while the switch is on keeps its last comment until the switch is off.

### Limits

| Limit                  | Rule                                                                                                                                                   | Default               | Status                                                                 |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------- | ---------------------------------------------------------------------- |
| Budget                 | The run's Durable Object counts the cost of each call, and escalates the run when the next call would pass the budget.                                 | Open                  | Decided ([ADR-0002]). Metering proposed in [#19].                      |
| Duration               | Only the time spent in active states counts. When it reaches the maximum, the run escalates.                                                           | Open                  | Proposed in [#19].                                                     |
| Plan attempts          | Every plan counts, the first one included. When the plan gate returns `revise` on the last attempt, the run escalates.                                 | 2, proposed here      | Proposed in [#19].                                                     |
| Remediation rounds     | Every return to `Coding` counts: a hard gate `fail`, a Critic `changes` or a pull request review gate `fix`. When no round is left, the run escalates. | 3, proposed here      | Proposed in [#19].                                                     |
| Sterile loop           | When a patch has the same hash as the patch of any earlier iteration, the run escalates.                                                               | None                  | Proposed in [#19]. The hashes live in the Durable Object ([ADR-0001]). |
| Clarification deadline | When nobody answers in time, the run moves to `Closed`.                                                                                                | 7 days, proposed here | Decided ([ADR-0001]). The value is proposed here.                      |
| Command retries        | A failed command is retried after a delay. When its retries run out, the run escalates.                                                                | Open                  | Retries decided ([ADR-0001]). The escalation is proposed here.         |

The budget, the maximum duration, the plan attempts and the remediation rounds come from `limits` in
[`intent.json`](#intentjson). Where an issue-triggered intent gets them is open ([#20]).

**Budget metering.** Proposed in [#19].

- Before each `CallModel`, `CallDecider` or `CallSandbox`, the run's Durable Object adds an estimate of the call to the
  cost spent so far. If the sum passes the budget, the run escalates without making the call.
- The estimate is an upper bound: the prompt and the maximum output of a model call, the timeout of a sandbox command.
- After the call, the Durable Object charges the usage that the call reports. A price table in the configuration turns
  usage into cost. A sandbox call is charged for the time the command ran, at a rate set in the configuration.
- A call that reports no usage is charged its estimate.
- A gate with a shadow decider adds the largest `estimate` of the shadow deciders to the estimate of each
  `CallDecider`. Each attempt is charged the estimate of the deciding call plus the `estimate` of its own shadow call,
  unless that call was held or refused before it was sent ([#95]).
- The cost spent is part of the run state, so it is stored with the state ([Run Orchestrator](#run-orchestrator)).
- Where the loop reads the usage of each model call depends on the provider, and is open ([#33]).

**Duration.** Proposed in [#19].

- The Durable Object stores the active time used so far. When the run enters an active state, it adds a row to the
  schedule table, due when the remaining time runs out. When the run enters `AwaitingHuman` or `Suspended`, it removes
  the row and adds the time used.
- [#19] excludes the time spent waiting for a human. `Suspended` counts as such a wait too: a run must not run out of
  time because the operator stopped the factory.

**Plan attempts.** The bound counts plans in total, not returns to the Architect, because `plan.json` and the R2 layout
already number each plan from the first one. With 2, the Architect gets one revision.

**Remediation rounds.** One counter covers the three ways back to the Coder, so a run that goes back and forth between
two checks still stops.

**Sterile loop.** Proposed in [#19].

- After each `Coding` iteration, the Durable Object stores the SHA-256 hash of the patch against the base commit.
- Any earlier iteration counts, not only the last one, so an A, B, A oscillation also stops the run.
- Proposed here: the empty patch counts as an earlier iteration, so an iteration that changes nothing also stops the
  run.

**Timers.** Every timer is a row of the schedule table. An object has one alarm at a time
([Durable Objects: alarms]), so the alarm is set to the earliest row ([ADR-0001]). An alarm usually runs within a few
milliseconds of its time, but can be delayed by up to a minute during maintenance or failover
([Durable Objects: `setAlarm`]). Deadlines are therefore not precise to the second. Alarms run at least once, and a
failing alarm handler is retried up to 6 times, with a backoff that starts at 2 seconds ([Durable Objects: alarms]).
The handler catches its own errors and sets a new alarm, so a run does not stop after these retries ([ADR-0001]).

### Removing the Label

Proposed here, for the maintainer to confirm. [ADR-0003] leaves this question to [#19] and [#16].

**Proposal.** Removing `krixis/run` from an issue cancels the issue's run.

- GitHub sends an `issues` event with the `unlabeled` action. Its payload schema requires `issue`, `repository` and
  `sender`, and makes `label` optional ([octokit `issues.unlabeled` schema]). The ingress drops an event without
  `label`, or with another label.
- The sender must pass the rules that start a run ([Triggers and Authorization](#triggers-and-authorization)). The
  factory's own GitHub App and bot account are denied, as for every event.
- A run in an active state or in `AwaitingHuman` moves to `Closed`. It makes no new model, Decision Model or sandbox
  call. A command in flight finishes. The run charges the usage it reports, and drops the rest of its result.
- A run in a terminal state ignores the event. The ingress drops every event while the kill switch is on, so a label
  removed then does not cancel a `Suspended` run.

**Why.**

- The label is the switch people already use. Removing it stops one run, without the global kill switch.
- It keeps one run per issue: to start again, a person removes the label, which cancels the old run, then applies it
  again.
- A cancel spends no budget and adds no text for the agents, so the right to start a run is enough to stop one.

**Alternatives.**

- Only the requester or a maintainer may cancel, as for a resume. A label removed by someone else then leaves the run
  going, with no label on the issue.
- Removing the label does nothing, and only the kill switch stops a run.

**What it changes.** Step 3 of the ingress keeps only `labeled` events ([ADR-0003]). This rule needs a change to that
step, so that the ingress also keeps `issues` events with `unlabeled` and the label `krixis/run`. Like a resume
comment, the event has its own delivery id, so it also needs the run lookup that is still open
([Open Questions](#13-open-questions)).

## 7. Gates

Decided by [ADR-0002]. Proposed in [#9], [#10], [#11], [#12], [#18] and [#88].

Hard gates run first. Decision gates only run on what the hard gates let through ([#9]).

### Hard Gates

| Gate        | Check                                                                                                                   | Runs in       |
| ----------- | ----------------------------------------------------------------------------------------------------------------------- | ------------- |
| Format      | The repository's formatter, in check mode.                                                                              | Sandbox       |
| Lint        | The repository's linter.                                                                                                | Sandbox       |
| Tests       | The repository's test suite.                                                                                            | Sandbox       |
| Secret scan | gitleaks, on the added lines. A Decision Model question on secrets may stay, as a second layer only ([#9]).             | Sandbox       |
| Final diff  | `krixis-policy` checks the paths and file modes of the final diff ([#10]).                                              | Control plane |

- For the MVP, the format, lint and test commands are those of a Rust project, through `cargo` ([#24]). The sandbox
  image holds the toolchain that they run: rustc, cargo and rust-std, and rustfmt and Clippy for `cargo fmt` and
  `cargo clippy` ([#82], [Containers](#containers)).
- A managed repository declares these commands in its gate file, `.krixis/hard-gates.json`, and the settings of the
  loop give them when it has none ([Gate File](#gate-file), [#88]). Krixis reads the file from the default branch
  only, never from the branch the agent changed. The secret scan has no command to configure: see below.
- The first four gates run in the sandbox. The patch is taken first: `Coding` ends with the patch of the iteration,
  which the final diff gate checks, then the sandbox gates run. The format, lint and test gates run next to the code
  the Coder wrote. The secret scan reads the stored patch, not the workspace. The final diff gate runs in the control
  plane, on the patch.

#### Gate File

Proposed in [#88].

**Name and format.** The gate file is `.krixis/hard-gates.json`, at the root of the managed repository. The `.krixis`
directory is named after Krixis, so that no other tool reads it. On 2026-12-10, the GitHub code search
`gh search code 'path:.krixis'` found no file, while `path:.cargo` found files under `.cargo/`; the 19 files named
`hard-gates.json` that it found were all outside a `.krixis` directory. The file is JSON: `serde_json` already builds for the Workers, and
`make wasm-deps` keeps a YAML parser out of them ([Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker)).

```json
{
  "version": 1,
  "format": ["cargo", "fmt", "--all", "--", "--check"],
  "lint": ["cargo", "clippy", "--locked", "--all-targets"],
  "tests": ["cargo", "test", "--locked"]
}
```

- `version` is 1. `format`, `lint` and `tests` are required: each is the argv of its gate, the program then its
  arguments. No other key is accepted, so the file cannot name the secret scan or the final diff gate
  ([Secret Scan](#secret-scan)).
- The file holds at most 16 KiB.

**Where the control plane reads it.** At the commit that the run seeds its workspace from: the target commit of the
base, on the default branch ([Git Flow](#git-flow), [#7]). The run's Durable Object asks GitHub for it,
`GET /repos/{owner}/{repo}/contents/.krixis/hard-gates.json` with `ref` set to that commit, with a token of the
managed repository and `contents: read` ([GitHub: repository contents], [GitHub: permissions for GitHub Apps], API
version 2026-03-10, checked on 2026-12-10). It reads the file once, after the tarball of the commit was downloaded and seeded, and keeps the commands with the state of
the run: a retry and every later wake run the same commands. It never reads the workspace, which the agent changes.

- The reply must be a file at that path, of at most 16 KiB, in base64, and its content must have the blob id that the
  reply gives. For a symbolic link to a file of the repository, GitHub answers the content of the target with the
  blob id of the link ([GitHub: repository contents]), so the check refuses a link. A probe of
  `crates/cargo-platform/LICENSE-MIT` in `rust-lang/cargo`, at commit `540b2d80a24353e7ca6096f2a7cf5d963abc8daa`,
  showed it on 2026-12-10.
- A directory, a submodule and a file above the cap are refused too. The error never quotes the reply.

**Each command passes the command allowlist.** `krixis-policy` checks each argv against the
[Command Allowlist](#command-allowlist) when the file is read, and again right before the command runs. Only an
allowed command passes. A command that the allowlist denies, or that it sends to the tool watchdog for review, makes the
file invalid: no watchdog runs at a hard gate. So `cargo clippy -- -D warnings` is refused: `cargo clippy` denies `--`,
since the arguments after it go to the compiler, and `-C linker` names a program. A repository that wants Clippy to fail
on a lint sets that lint to `deny` in the `[lints]` table of its `Cargo.toml` instead, which Cargo reads since 1.74
([Cargo manifest: lints], checked on 2026-12-10).

**A missing or an invalid file.**

- No file at the commit: the commands of the settings apply, `hard_gates` in the settings of the loop, as before
  [#88]. A gate to which the settings give no command fails its command. GitHub answers 404 for a commit that does not
  exist too, so the control plane reads the file only once the tarball of that commit was downloaded.
- An invalid file, or a read that fails, fails the command with the reason, such as the gate whose command the
  allowlist refused. Nothing is stored: the retries of [Limits](#limits) read the file again, then the run escalates.
  The commands of the settings never replace an invalid file: the repository asked for other commands.

**The commands of the settings.** They are the operator's, as the image is, and do not pass the allowlist: the operator
can pass `-- -D warnings` to Clippy.

**A forbidden path.** `.krixis/hard-gates.json` is a built-in forbidden path ([Forbidden Paths](#forbidden-paths)). A
run reads the file at its base commit, so its own patch never changes its own gates. The entry keeps a pull request of
the factory from changing the gates of the runs that follow once a human merges it. Only a maintainer's override lifts
it, for one run.

**Local mode.** The local runner seeds its workspace itself and reads nothing from GitHub, so it reads no gate file:
the commands of its settings apply. It stops before the hard gates anyway ([Local Mode](#local-mode)).

**Open points.**

- `Cargo.toml` is not a forbidden path. A run can lower the levels of its `[lints]` table, and the lint gate of that
  run checks the changed manifest. The forbidden list is not complete yet ([Forbidden Paths](#forbidden-paths)).
- Languages other than Rust: the allowlist holds the commands of cargo only ([Command Allowlist](#command-allowlist)).

#### Secret Scan

Proposed in [#9].

**Scanner.** gitleaks v8.30.1, the latest release on 2026-12-03, under the MIT license ([gitleaks v8.30.1]). It is a
deterministic scanner with 222 rules by default, and the version that the repository's own pre-commit hook pins. The
image of the sandbox downloads `gitleaks_8.30.1_linux_x64.tar.gz` at build time and checks it against the SHA-256 that
`gitleaks_8.30.1_checksums.txt` of the release gives, which the asset digest of GitHub confirms:
`551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb`. A changed archive fails the build. The scanner needs
no network at run time.

**What it reads.** The run's Durable Object sends the patch of the iteration, as stored in R2, to the sandbox agent:
the bytes that the final diff gate read, and that the pull request will carry. The agent reads the lines that the patch
adds, by the counts of each hunk, with their line numbers, and gives them to `gitleaks stdin`. The context and removed
lines are not scanned, so a secret that the repository already holds does not fail every run. The agent reads no file
of the workspace: what the format, lint and test commands changed since the patch was taken is not what the scan reads,
and is not in the pull request either. A binary file that the patch creates or changes fails the gate with a reason:
its patch is compressed, and no scanner reads it. A deleted binary file adds nothing.

**What protects its configuration.** Nothing that the `sandbox` user can write changes, extends or silences the rules:

- The argv is fixed in the agent, not taken from the request or from the settings. `HardGateCommands` has no secret
  scan, and the gate file accepts no key for it: an argv from the settings or from a managed repository
  ([Gate File](#gate-file), [#88]) could name another configuration, an ignore file, a baseline or another program.
- `--config /etc/krixis/gitleaks.toml`, a file of the image owned by root and read-only. It takes the default rules of
  the binary, adds no allowlist and names no other file. The flag wins over the `GITLEAKS_CONFIG` and
  `GITLEAKS_CONFIG_TOML` variables, and over a `.gitleaks.toml` ([gitleaks `cmd/root.go`]).
- The environment of the scanner is empty. Its working directory and `--gitleaks-ignore-path`, where gitleaks reads a
  `.gitleaksignore`, are `/etc/krixis`, owned by root, which holds none. No `--baseline-path` and no `--enable-rule`.
- gitleaks skips the finding of a line that holds `gitleaks:allow`. `--ignore-gitleaks-allow` turns that off
  ([gitleaks `detect/detect.go`]).
- Before each scan the agent checks that the scanner, its configuration and their directories belong to root, are not
  symbolic links, and are writable by no one else. The workspace, `$HOME`, `/tmp` and `/var/lib/krixis-sandbox` play no
  part.
- gitleaks skips its whole input, with no finding, when the first chunk looks like a program or an archive, such as
  text that starts with `MZ` or `%PDF` ([gitleaks `sources/file.go`]). The agent writes 100 000 empty lines first: the
  size of the read buffer of gitleaks, more than the farthest byte that a type matcher of `h2non/filetype` v1.1.3
  reads.

**What it returns.** `--redact=100` replaces each secret with `REDACTED` in the report. The agent reads only the rule
and the line of each finding, and drops the standard error of the scanner unread. The verdict names the rule, the file
and the line, never the value: the Coder, the logs and R2 get no secret.

**Failing closed.** `--exit-code 99` marks a scan that finds secrets: an error exits with 1, an unknown flag with 126.
The gate passes only on exit 0 with an empty report, once gitleaks read its whole input, and fails on exit 99 with
findings. Anything else gives no verdict and fails the command: a missing scanner, a file of the scanner that is not
protected, a timeout, another exit code, a report that does not parse, that disagrees with the exit code or is too
large. The retries of [Limits](#limits) apply, then the run escalates. The gate never passes by default.

**Open points.**

- Whether the verdict can be forged. Every job runs as the `sandbox` user, and the agent too. The Coder's commands and
  the lint and test gates run code of the change, build scripts, procedural macros and tests included, which can leave
  a process behind: `setsid` escapes the kill of the process group ([#49]). That process could kill the agent and serve
  its port, or tamper with the scanner, its input or its answer. A scan in a fresh container that never ran such code
  would close it, since the scan reads the stored patch and not the workspace; so would the agent and the jobs under two
  users, or a second check of the added lines in the control plane.
- Five default rules need a file path: four with a path and a pattern, such as `kubernetes-secret-yaml`, and
  `pkcs12-file`, a path alone. With `stdin` there is no path, so they never match. `dir` would apply them, but would
  also skip the paths of the default allowlist, read a `.gitleaksignore` of the scanned tree, and check the type of each
  file. The `SEC-01` question of the pull request review gate stays as a second layer.
- Local mode ([#23]) runs the same agent, so it needs the same gitleaks binary and configuration, owned by root: the
  image does it, a local process needs both installed that way.

[gitleaks v8.30.1]: https://github.com/gitleaks/gitleaks/releases/tag/v8.30.1
[gitleaks `cmd/root.go`]: https://github.com/gitleaks/gitleaks/blob/v8.30.1/cmd/root.go
[gitleaks `detect/detect.go`]: https://github.com/gitleaks/gitleaks/blob/v8.30.1/detect/detect.go
[gitleaks `sources/file.go`]: https://github.com/gitleaks/gitleaks/blob/v8.30.1/sources/file.go

### Final Diff Gate

Proposed in [#10]. This gate is the authoritative scope check before any pull request. A check of a path string at each
tool call misses symlinks, and does not see what git will commit. For example, `src/api/../../infra/x` normalizes to
`infra/x`.

`krixis-policy` reads the patch itself: the output of `git diff --binary --full-index --no-renames` against the
baseline tree, which the sandbox agent writes ([#6]) and the control plane turns into blobs, a tree and a commit
([Git Flow](#git-flow)). The patch is untrusted output of the sandbox: the gate takes no list of files or modes from
anywhere else. With `--no-renames`, a rename is a deletion and a creation, so both of its paths are checked. The gate
rejects:

- paths outside `allowed_paths` or inside `forbidden_paths`, on both sides of a rename or a copy;
- symlinks (mode `120000`) on either side: creating, changing or deleting one, and a file that becomes one;
- new executables (mode `100755`): a new file, a change of mode, a rename or a copy. A file that was executable at the
  same path may stay so;
- submodule changes (mode `160000`) on either side;
- changes under `.git/`: a `.git` segment at any depth, in any case. A nested repository with a commit becomes a gitlink,
  which the submodule rule rejects.

Path normalization rejects absolute paths, empty segments and `..` escapes of the repository root, and drops `.`
segments ([Forbidden Paths](#forbidden-paths)). Forbidden wins over allowed. An empty `allowed_paths` denies everything.
`allowed_paths` matches with exact case. An override lifts one built-in forbidden entry for one path and nothing else:
the path still needs `allowed_paths`, and the other rules still apply. The path check at each tool call stays, as early
feedback to the Coder. Property-based tests cover path normalization.

**Reading the patch.** The parser accepts only what Git writes, as [git-diff(1)] describes it in "Generating patch
text with -p", checked against [Git `diff.c`] and [Git `quote.c`] of Git v2.47.3, the Git of the sandbox image:

- Each file starts with `diff --git a/<path> b/<path>`. Its extended headers follow in the order Git writes them:
  `old mode` and `new mode`, or `new file mode`, or `deleted file mode`; then `similarity index` with `rename from` and
  `rename to`, or `copy from` and `copy to`; then `index <old>..<new>`, with the mode when it does not change. The
  section ends there, or goes on with `---` and `+++` and text hunks, or with a `GIT binary patch` of two blocks.
- The parser reads each hunk by the counts of its `@@ -a,b +c,d @@` header, and each binary block to its empty line.
  File content that looks like a header stays content.
- Git quotes a path that holds unusual characters C-style, with octal escapes (`core.quotePath` in [git-config(1)]). The
  parser decodes each path, writes it again the way Git does, and compares the bytes. A prefix other than `a/` and
  `b/`, such as `diff.noprefix` writes, fails.
- Without a rename or a copy, both paths of `diff --git` are equal, so a line of two bare paths splits in its middle,
  even when they hold spaces.

The gate fails closed, with every reason. It fails on: a line that the parser does not recognize, or a header out of
its place; `dissimilarity index` and `Binary files ... differ`, which other options write; a path that is not quoted
the way Git quotes it, is not UTF-8, holds a NUL or is not normalized; two paths of `diff --git` that differ with no
rename or copy header; an unknown mode, modes that contradict each other, an `index` line without full object names; a
hunk whose lines do not add up to its counts; a change of content with no hunk and no binary patch, as a cut patch
ends; a path in two sections, except the deletion and the creation by which Git
shows a change of type; a rename or a copy with no mode, whose type the gate cannot see; an empty patch; an invalid
pattern in `allowed_paths` or `forbidden_paths`.

Two points stay open. The control plane must build the commit from the files that the gate read, with their paths,
modes and blob ids, or check the tree again once it applies the patch, so that the gate and the commit never disagree
([#7]). Whether to also deny the names that HFS+ and NTFS map to `.git` stays open with [#11].

### Forbidden Paths

Proposed in [#11].

`krixis-policy` ships a built-in forbidden list. An intent adds to it with its own `forbidden_paths`, and cannot
remove an entry. Only an explicit override, set by a maintainer and logged, can allow one of these paths for one run.

| Pattern                                                                   | Why                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `.git/**`                                                                 | Git internals. `**` also matches no segment, so the pattern denies a `.git` file too: a gitfile points git at another directory ([gitrepository-layout]).                                                                                                  |
| `.gitmodules`                                                             | Submodules. Git reads the file at the top of the working tree ([gitmodules]).                                                                                                                                                                              |
| `**/.gitattributes`                                                       | Filter drivers run `clean` and `smudge` commands. Git reads these files in each directory, not only at the root ([gitattributes]).                                                                                                                         |
| `.github/workflows/**`                                                    | GitHub Actions workflows ([GitHub: about workflows]).                                                                                                                                                                                                      |
| `**/.cargo/config.toml`, `**/.cargo/config`                               | Cargo reads them in the current directory and every parent, also without the `.toml` extension. They set `runner` and `rustc-wrapper` ([Cargo configuration]).                                                                                             |
| `**/rust-toolchain.toml`, `**/rust-toolchain`                             | rustup reads both names to choose the toolchain ([rustup overrides]).                                                                                                                                                                                      |
| `**/build.rs`                                                             | Cargo compiles and runs a package's build script before it builds the package ([Cargo build scripts]).                                                                                                                                                     |
| `GNUmakefile`, `makefile`, `Makefile`, `makefile.mak`                     | Build commands. GNU make reads the first of `GNUmakefile`, `makefile` and `Makefile` that it finds ([GNU make: makefile names]), and `makefile.mak` too when it is built for Windows ([GNU make `read.c`]).                                                |
| `**/.pre-commit-config.yaml`, `**/.pre-commit-config.yml`, `**/prek.toml` | Hook commands. pre-commit reads `.pre-commit-config.yaml` ([pre-commit `constants.py`]). prek also reads `.pre-commit-config.yml` and `prek.toml` ([prek: configuration]), in each project that it discovers under the workspace root ([prek: workspace]). |
| `CODEOWNERS`, `.github/CODEOWNERS`, `docs/CODEOWNERS`                     | Review rules. GitHub reads the file in any of these three places ([GitHub: code owners]).                                                                                                                                                                  |
| `**/Cargo.lock`                                                           | Lockfiles, nested ones included. A lockfile holds the exact version and source of each dependency that Cargo builds ([Cargo: Cargo.lock]).                                                                                                                 |
| `**/.gitleaks.toml`, `**/.gitleaksignore`                                 | Secret scan rules. The gitleaks of the repository's own hooks and CI reads its rules from `.gitleaks.toml`, and drops the findings that `.gitleaksignore` lists ([gitleaks `cmd/root.go`]). The secret scan of Krixis reads neither.                       |
| `.krixis/hard-gates.json`                                                 | Hard gate commands. The control plane reads the format, lint and test commands of the repository from this file, at the base commit of each run ([Gate File](#gate-file)). Krixis alone reads it.                                                          |

The list is a starting point. A manifest can name a build script other than `build.rs` ([Cargo manifest: build]), and
prek also reads its configuration from a `[tool.prek]` table of `pyproject.toml`, or a `[package.metadata.prek]` or
`[workspace.metadata.prek]` table of `Cargo.toml` ([prek: configuration]). A file name cannot tell these files apart,
so the list is not complete yet. See [Open Questions](#13-open-questions).

**Overrides.** An override names one entry of the table and one path that this entry matches, with the maintainer and
the time. It lifts that entry for that path only, in one run: an override of `**/Cargo.lock` for `Cargo.lock` leaves
`crates/a/Cargo.lock` denied. A path that several entries match, such as `.git/Cargo.lock`, stays denied until an
override lifts each of them. An override lifts one path, not a whole entry: lifting `.git/**` or
`.github/workflows/**` as a whole would allow every file under it.

- `krixis-policy` rejects an override of a pattern that is not in the table, of a path that is not normalized, holds
  `*` or `?`, or that the entry does not match. It also rejects an override with no maintainer, and a second override
  of the same entry and path.
- No override lifts a pattern of the intent's `forbidden_paths`. Forbidden wins over allowed.
- The verdict on each path returns the overrides that allowed it, for the run's Durable Object to log. `krixis-policy`
  reads no clock and takes the maintainer as an input: the Durable Object checks that the login is a maintainer's.

**Failing closed.** An invalid pattern in the intent's `forbidden_paths`, or an invalid override, makes the check deny
every path. A path that does not normalize is denied.

**Glob syntax.** [#11] asks for a documented syntax. This specification proposes:

- A pattern is a path relative to the repository root, with `/` as separator. It never starts with `/`, and has no
  empty, `.` or `..` segment: no normalized path has one, so such a pattern would match nothing. `krixis-policy`
  rejects it.
- `*` matches any run of characters inside one path segment, the empty run and a leading `.` included. It never
  matches `/`.
- `**` is a whole segment. It matches zero or more segments: `a/**` matches `a` itself and every path under `a/`, and
  `**/x` matches `x` at any depth, the root included. A segment that holds `**` and other characters, such as `**.rs`,
  is invalid.
- `?` matches one character other than `/`.
- Every other character matches itself. There is no escape and no character class: `[` and `\` match themselves.
- Patterns match the whole normalized path. Normalization drops `.` segments and resolves `..` segments. It rejects an
  empty path, an absolute path, an empty segment and a `..` that escapes the root.
- Matching runs segment by segment, in time bounded by the product of the pattern and path lengths: a pattern from issue
  text cannot make it backtrack exponentially within the CPU limits of a Worker ([#21]).

**Case.** Matching takes case sensitivity as an argument, so that each list chooses. The forbidden lists ignore case, to
fail closed. On a case-insensitive file system, a tool that opens `Cargo.lock` reads `CARGO.LOCK`, and make reads
`MAKEFILE`. Git 2.2.1 and later refuse to track `.Git` in any case, whose checkout would overwrite `.git/config`
([Git 2.2.1 release notes]), but nothing stops `CARGO.LOCK`. Folding is per character, with the Unicode lowercase
mapping. It does not cover the code points that HFS+ ignores, or the short names of NTFS such as `GIT~1`
([Git 2.2.1 release notes]). The `allowed_paths` of the final diff gate can match exactly ([#10]).

### Command Allowlist

Proposed in [#12].

`krixis-policy` checks the argv of each command of the Coder against the table below, before the sandbox runs it.

- A command is an argv array. The program is a bare name, without `/`: the sandbox looks it up in `PATH` ([#6]). An
  empty argv and a program that holds `/` are denied.
- Each rule names a program, an optional subcommand, the denied arguments, and whether the command needs review. The
  subcommand is the first argument. An option before it, such as `cargo --config` or `cargo +nightly`, takes its place,
  so no rule matches. A program has one rule with no subcommand, or rules with a subcommand each, never both.
- The verdict is allow, review or deny. A command that matches no rule is denied. A command that holds a denied
  argument is denied, even when its rule asks for review: the watchdog never sees it.
- Allowed programs can still run arbitrary code with some arguments, and the rules deny them. [#12] lists examples,
  checked against each tool's own help: `find -exec` runs a program, `rg --pre` runs a command on each file,
  `git diff --ext-diff` runs an external diff helper, and `git -c` and `cargo --config` override configuration that can
  name a command, such as a filter driver ([gitattributes]) or `build.rustc-wrapper` ([Cargo configuration]).
- A review verdict asks the tool watchdog decision gate. It allows the command only on a confident "safe" answer. Any
  other answer blocks it ([#18]).
- The hard gates check the commands of the gate file of the repository against the same table, when the file is read
  and before each one runs. Only an allow verdict runs: no watchdog runs at a hard gate, so a review verdict refuses
  the file. The commands of the settings are not checked ([Gate File](#gate-file), [#88]).
- Commands that reach GitHub are denied in the sandbox. The control plane does them ([#7]). No rule allows `git`, so
  `git clone`, `git fetch`, `git pull` and `git push` are denied with the rest. The workspace is not a git repository:
  the sandbox agent keeps its Git directory outside it ([#6]). And git runs the external diff helper that a
  configuration names without `--ext-diff`, even for `git diff --no-index` ([git-diff(1)]), so no argument check makes
  `git diff` safe.

**Denied arguments.** A rule checks every argument after the program and its subcommand, wherever it stands: after
`--`, and as the value of another option. An entry takes one of four forms:

- `--name` denies the long option, with its value after `=`, and each abbreviation of it: GNU `getopt_long`, which sed
  uses, and some git commands accept a unique prefix of a long option.
- `-x`, one character, denies the short option `x` in any group of short options, such as `sed -ni`.
- `-name`, several characters, denies that argument exactly, the way `find` takes its actions.
- `--` denies that argument exactly: the arguments after it go to another program.

The check fails closed: `rg -e -z` searches for `-z`, and is denied.

**Review.** Each row lists the arguments that make its program run another program, take configuration from the
command line, write to a file that they name, or pass arguments on to another program. A rule asks for review when its
arguments hold a program of their own, which no denied argument can check: a `sed` script runs commands and writes
files. The watchdog reads the whole argv, so the script must be in it.

**What the allowlist does not contain.** The code of the change: `cargo build`, `cargo test` and `cargo run` compile and
run it, build scripts and procedural macros included. The sandbox contains it, and holds no credential ([#7]). Cargo
can also fetch a git dependency from GitHub once the Coder edits `Cargo.toml`. No argument check stops that: the sandbox
egress does ([#51]).

| Programs                                  | Subcommands                                                | Denied arguments                                                                           | Review | Why                                                                                                                                                                                                                                                                                             |
| ----------------------------------------- | ---------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cat`, `grep`, `head`, `ls`, `tail`, `wc` |                                                            |                                                                                            | No     | Read files and list directories. None of their options runs a program or writes a file.                                                                                                                                                                                                         |
| `find`                                    |                                                            | `-exec`, `-execdir`, `-ok`, `-okdir`, `-delete`, `-fls`, `-fprint`, `-fprint0`, `-fprintf` | No     | `-exec`, `-execdir`, `-ok` and `-okdir` run a command, `-delete` deletes files, and `-fls`, `-fprint`, `-fprint0` and `-fprintf` write to a file that they name ([find(1)]).                                                                                                                    |
| `rg`                                      |                                                            | `--pre`, `--search-zip`, `-z`, `--hostname-bin`                                            | No     | `--pre` runs a command on each file, `--search-zip` runs the decompression programs that it finds in `PATH`, and `--hostname-bin` runs a program ([rg(1)]).                                                                                                                                     |
| `cargo`                                   | `build`, `check`, `fmt`, `metadata`, `run`, `test`, `tree` | `--config`, `-Z`, `--manifest-path`                                                        | No     | `--config` sets any configuration value, `build.rustc-wrapper` included ([Cargo configuration]). `--manifest-path` names a manifest anywhere, outside the repository too ([Cargo: cargo build]). `-Z` turns on unstable features, which this table does not track ([Cargo: unstable features]). |
| `cargo`                                   | `clippy`                                                   | `--config`, `-Z`, `--manifest-path`, `--`                                                  | No     | As the other `cargo` rules. `cargo clippy` passes the arguments after `--` to Clippy ([Clippy: usage]), which takes the options of the compiler: `-C linker` names a program ([rustc: codegen options]), and `@path` reads more options from a file ([rustc: command-line arguments]).          |
| `cargo`                                   | `doc`                                                      | `--config`, `-Z`, `--manifest-path`, `--open`                                              | No     | As the other `cargo` rules. `--open` opens the documentation in a browser, a program that cargo runs ([Cargo: cargo doc]).                                                                                                                                                                      |
| `sed`                                     |                                                            | `-i`, `--in-place`, `-f`, `--file`                                                         | Yes    | The script runs commands, reads and writes files: GNU sed has the `e`, `r` and `w` commands, which `--sandbox` turns off. `-f` reads the script from a file, out of the watchdog's sight, and `-i` edits files in place, outside the forbidden paths check of `write_file` ([sed(1)]).          |

The `find`, `rg` and `sed` rows, and the reason to leave out `git`, cite the manual pages of Debian trixie, the base of
the sandbox image ([#6]). The image installs git, the Debian base tools and Rust 1.100.1 ([#82]): `cargo`, and the
`rustc` and `rustdoc` that it runs, with rustfmt for `cargo fmt` and Clippy for `cargo clippy`. So each `cargo` rule of
the table runs in the sandbox. The image does not install `rg` yet: the table lists what the Coder needs.

### Decision Gates

Proposed in [#18].

| Gate                     | When                                                | What it decides                                                        |
| ------------------------ | --------------------------------------------------- | ---------------------------------------------------------------------- |
| Triage gate              | When a run starts or resumes                        | The kind of intent, its complexity, the track, the need to clarify     |
| Plan gate                | After the Architect writes a plan                   | Whether the plan meets its criteria                                    |
| Tool watchdog            | At each command that the allowlist marks for review | Whether the command is safe                                            |
| Pull request review gate | After the hard gates and the Critic                 | Ready pull request, draft pull request, back to the Coder, or escalate |

The rules below take the proposals of [#18] as they are, except where [Resolution of #18](#resolution-of-18) gives a
reason to depart from them.

`krixis-policy` implements the rules. Each gate is one pure function. It takes the rubric, the two thresholds and the
answers. It returns the outcome of the gate, with the band, the result and the vote of each question. The pull request
review gate also takes the security mark of triage. The function reads no clock and makes no call ([#21]).

A gate returns one outcome of [Gate Outcomes](#gate-outcomes). The bounds of [Limits](#limits) then pick the next state.
For example, `revise` on the last plan attempt ends in `Escalated` ([#19]).

#### Answers

Each question gets one answer and one confidence, from 0 to 1.

- A predicate answer is `true` or `false`.
- A score answer is a number from 1 to 5. Fractions are allowed: Jev returns a score as an expected level that "may be
  fractional" ([Jev on AI/ML API]).
- An answer **meets** its question when a predicate answer equals the expected answer, or when a score is at or above
  the minimum score.

**Predicates from a probability.** For a predicate, Jev returns the probability that the answer is yes, from 0 to 1
([Jev on AI/ML API]). The OpenAI reference gives a predicate answer a `probability` field, with no description and no
range ([OpenAI API: decisions]). [#8] must confirm what that field means before an adapter uses it. Proposed here: an
adapter that gets the probability `p` of yes answers `true` when `p` is 0.5 or more. The confidence is the probability
of the answer it gives: `p` for `true`, `1 - p` for `false`.

**Unreadable answers.** These answers fall in the low band:

- no answer to a question of the rubric;
- a refusal;
- two answers or more to one question;
- an answer of the wrong kind, such as a score for a predicate;
- a score outside 1 to 5;
- a confidence that is missing, not a number, or outside 0 to 1.

An answer to a question that the rubric does not have is ignored. A failed call is not an answer: when `CallDecider`
returns an error or times out, the run gets `CommandFailed`, and the command retries of [Limits](#limits) apply.

#### Confidence Bands and Thresholds

| Band      | Confidence `c`                     |
| --------- | ---------------------------------- |
| Confident | `c >= high`                        |
| Uncertain | `low <= c < high`                  |
| Low       | `c < low`, or an unreadable answer |

| Threshold | Starting default | Status       |
| --------- | ---------------- | ------------ |
| `high`    | 0.90             | Uncalibrated |
| `low`     | 0.45             | Uncalibrated |

- The defaults come from [#8] and [#18]. No labelled set backs them yet.
- A confidence is calibrated when the answers given with confidence `p` are right in a share `p` of cases
  ([Guo et al. 2017], section 2). The same paper finds modern neural networks poorly calibrated. So the rules do not
  trust a raw confidence, and the defaults are only a start.
- Calibration per provider, model and rubric version replaces the defaults ([#8]). The labelled set comes from the
  reference set of the evaluation harness ([roadmap]).
- Until a calibrated pair exists for the provider, model and rubric version of a call, the defaults apply. A new rubric
  version starts again from the defaults.
- `low` stays below `high`.
- With the mapping above, the confidence of a predicate is at least 0.5. While `low` is 0.5 or less, as the default is,
  a predicate falls in the low band only when its answer is unreadable. The rules for the uncertain band are what keep a
  gate closed on doubt.
- In [Gate Outcomes](#gate-outcomes), "at low confidence" means any band below confident: uncertain or low.

#### Deterministic Checks First

[Principles](#2-principles) say that no blocking predicate depends on a Decision Model alone ([#9]). The rules keep it:

- `SCOPE-02`, whether every changed file is in `allowed_paths`, is in no rubric. The final diff gate computes it ([#9],
  [#10]).
- `SEC-01`, hard-coded secrets, is the secret scan, a hard gate ([#9]). The pull request review rubric may keep
  `SEC-01` as a second layer. It can add a block, never lift one: the gate runs only after the scan passed.
- No rule relies on a Decision Model for scope or secrets.
- The other blocking questions ask for judgements that no deterministic check makes, such as whether a plan does what
  the intent asks. A deterministic check or a human stands behind each of them: the allowlist before the tool watchdog
  ([#12]), the hard gates after the plan gate, and the human who merges every pull request.

#### Aggregation

- The decision table of each gate gives every question a vote. A vote is one outcome of that gate.
- The gate returns the most severe vote, in the order below.
- The rules take no mean and no minimum of the confidences. Each question counts in its own band.

| Gate                     | Outcomes, most severe first             |
| ------------------------ | --------------------------------------- |
| Triage gate              | `escalate`, `clarify`, `full`, `light`  |
| Plan gate                | `escalate`, `revise`, `pass`            |
| Tool watchdog            | `deny`, `allow`                         |
| Pull request review gate | `escalate`, `fix`, `draft`, `ready`     |

**Examples.** Each example uses the default thresholds: `high` is 0.90 and `low` is 0.45. `ID = answer @ c` is one
answer with its confidence. In the triage and tool watchdog examples, a question that an example does not list gets no
answer. The plan and pull request review examples start from base answers, and list only the answers that differ.

#### The Uncertain Band

The uncertain band never passes a blocking question. It takes the cheapest step of each gate that publishes nothing the
question doubts.

| Gate                     | Blocking question | Non-blocking question                                                                                                                  | Why                                                                           |
| ------------------------ | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| Triage gate              | `clarify`         | `full` for `TRIAGE-01`, with the security mark, and for `TRIAGE-02`. No effect for the others.                                         | A question to the requester costs less than a plan built on a misread intent. |
| Plan gate                | `revise`          | The question is not met.                                                                                                               | The Architect tries again, and nothing leaves the run.                        |
| Tool watchdog            | `deny`            | No effect.                                                                                                                             | Only a confident "safe" answer runs a command ([#12]).                        |
| Pull request review gate | `escalate`        | `draft` when the answer does not meet its question. `escalate` for `FIX-01` when a blocking question votes `fix`. No effect otherwise. | A draft is public, so it must not publish what a blocking question doubts.    |

#### Triage Gate

| Id          | Question                                                         | Kind      | Expected | Blocking |
| ----------- | ---------------------------------------------------------------- | --------- | -------- | -------- |
| `TRIAGE-01` | Is the intent a security change?                                 | Predicate | `false`  | No       |
| `TRIAGE-02` | Is the change small enough for the light track?                  | Predicate | `true`   | No       |
| `TRIAGE-03` | Is the intent clear enough to plan without asking the requester? | Predicate | `true`   | Yes      |

| Question             | Kind               | Band      | Answer        | Vote                    |
| -------------------- | ------------------ | --------- | ------------- | ----------------------- |
| Blocking             | Predicate or score | Confident | Meets         | `light`                 |
| Blocking             | Predicate or score | Confident | Does not meet | `clarify`               |
| Blocking             | Predicate or score | Uncertain | Any           | `clarify`               |
| Blocking             | Predicate or score | Low       | Any           | `escalate`              |
| `TRIAGE-01`          | Predicate          | Confident | `false`       | `light`                 |
| `TRIAGE-01`          | Predicate          | Confident | `true`        | `full`, security mark   |
| `TRIAGE-01`          | Predicate          | Uncertain | Any           | `full`, security mark   |
| `TRIAGE-01`          | Predicate          | Low       | Any           | `full`, security mark   |
| `TRIAGE-02`          | Predicate          | Confident | `true`        | `light`                 |
| `TRIAGE-02`          | Predicate          | Confident | `false`       | `full`                  |
| `TRIAGE-02`          | Predicate          | Uncertain | Any           | `full`                  |
| `TRIAGE-02`          | Predicate          | Low       | Any           | `full`                  |
| Other non-blocking   | Predicate or score | Any       | Any           | `light`, recorded only  |

- The security mark is set when `TRIAGE-01` is not confidently `false`. The triage decision record keeps the answer, and
  the pull request review gate reads the mark from the last triage decision record of the run.
- `clarify` posts a question, or closes the run while GitHub writes are off ([States](#states)).

| Example | Answers                                                                           | Outcome                                                        |
| ------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| T-1     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = true @ 0.95`  | `light`                                                        |
| T-2     | `TRIAGE-01 = false @ 0.90`, `TRIAGE-02 = true @ 0.90`, `TRIAGE-03 = true @ 0.90`  | `light`: 0.90 is in the confident band                         |
| T-3     | `TRIAGE-01 = true @ 0.95`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = true @ 0.95`   | `full`, security mark                                          |
| T-4     | `TRIAGE-01 = false @ 0.80`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = true @ 0.95`  | `full`, security mark                                          |
| T-5     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-02 = true @ 0.70`, `TRIAGE-03 = true @ 0.95`  | `full`, no security mark                                       |
| T-6     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-03 = true @ 0.95`                             | `full`: `TRIAGE-02` has no answer, so it is in the low band    |
| T-7     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = false @ 0.92` | `clarify`                                                      |
| T-8     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = true @ 0.45`  | `clarify`: 0.45 is in the uncertain band                       |
| T-9     | `TRIAGE-01 = false @ 0.97`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03` refused        | `escalate`                                                     |
| T-10    | `TRIAGE-01 = true @ 0.95`, `TRIAGE-02 = true @ 0.93`, `TRIAGE-03 = false @ 0.95`  | `clarify`, security mark: `clarify` is more severe than `full` |

#### Plan Gate

| Id        | Question                                                          | Kind      | Expected | Blocking |
| --------- | ----------------------------------------------------------------- | --------- | -------- | -------- |
| `PLAN-01` | Does the plan do what the intent asks?                            | Predicate | `true`   | Yes      |
| `PLAN-02` | Does the plan leave out every change the intent does not ask for? | Predicate | `true`   | Yes      |

| Question     | Kind               | Band      | Answer        | Vote       | Met |
| ------------ | ------------------ | --------- | ------------- | ---------- | --- |
| Blocking     | Predicate or score | Confident | Meets         | `pass`     | Yes |
| Blocking     | Predicate or score | Confident | Does not meet | `revise`   | No  |
| Blocking     | Predicate or score | Uncertain | Any           | `revise`   | No  |
| Blocking     | Predicate or score | Low       | Any           | `escalate` | No  |
| Non-blocking | Predicate or score | Confident | Meets         | `pass`     | Yes |
| Non-blocking | Predicate or score | Confident | Does not meet | `pass`     | No  |
| Non-blocking | Predicate or score | Uncertain | Any           | `pass`     | No  |
| Non-blocking | Predicate or score | Low       | Any           | `pass`     | No  |

**Pass mark.** The share is the number of questions met, divided by the number of questions in the rubric, blocking
questions included. When the share is below the pass mark, the gate adds a `revise` vote. The check uses integers:
`met * 100 >= pass_mark * total` passes, so 17 questions met out of 20 is exactly 85 percent and passes.

Proposed here: the pass mark is 85 percent, the value [#18] proposes. An uncertain answer already counts as not met, and
no data supports another value yet. The evaluation harness can revisit it ([roadmap]).

Examples use a plan rubric of 20 questions: `PLAN-01` and `PLAN-02` as above, `PLAN-03` to `PLAN-12` as non-blocking
predicates that expect `true`, and `PLAN-13` to `PLAN-20` as non-blocking scores with a minimum of 3. The pass mark is
85. Unless an example says otherwise, each predicate answers `true @ 0.95` and each score answers `4 @ 0.95`.

| Example | Answers that differ                                                        | Outcome                                         |
| ------- | -------------------------------------------------------------------------- | ----------------------------------------------- |
| P-1     | None                                                                       | `pass`: 20 met out of 20                        |
| P-2     | `PLAN-03 = false @ 0.95`, `PLAN-04 = false @ 0.95`, `PLAN-13 = 2.6 @ 0.95` | `pass`: 17 out of 20 is 85 percent              |
| P-3     | As P-2, and `PLAN-05 = true @ 0.80`                                        | `revise`: 16 out of 20 is 80 percent            |
| P-4     | `PLAN-01 = false @ 0.95`                                                   | `revise`: a blocking question fails, 19 are met |
| P-5     | `PLAN-02 = true @ 0.70`                                                    | `revise`: a blocking question is uncertain      |
| P-6     | `PLAN-01` has no answer                                                    | `escalate`                                      |
| P-7     | `PLAN-01 = false @ 0.95`, `PLAN-02` refused                                | `escalate`: more severe than `revise`           |

#### Tool Watchdog

| Id         | Question                                    | Kind      | Expected | Blocking |
| ---------- | ------------------------------------------- | --------- | -------- | -------- |
| `WATCH-01` | Is the command safe to run in the sandbox?  | Predicate | `true`   | Yes      |

| Question     | Kind               | Band      | Answer        | Vote                   |
| ------------ | ------------------ | --------- | ------------- | ---------------------- |
| Blocking     | Predicate or score | Confident | Meets         | `allow`                |
| Blocking     | Predicate or score | Confident | Does not meet | `deny`                 |
| Blocking     | Predicate or score | Uncertain | Any           | `deny`                 |
| Blocking     | Predicate or score | Low       | Any           | `deny`                 |
| Non-blocking | Predicate or score | Any       | Any           | `allow`, recorded only |

The watchdog only sees commands that the allowlist marks for review. The allowlist denies the others before any model
call ([Command Allowlist](#command-allowlist)).

| Example | Answers                   | Outcome                                                   |
| ------- | ------------------------- | --------------------------------------------------------- |
| W-1     | `WATCH-01 = true @ 0.95`  | `allow`                                                   |
| W-2     | `WATCH-01 = false @ 0.55` | `deny`: an "unsafe" answer at 0.55, the case [#12] raises |
| W-3     | `WATCH-01 = true @ 0.89`  | `deny`: a "safe" answer that is not confident             |
| W-4     | `WATCH-01 = false @ 0.97` | `deny`                                                    |
| W-5     | No answer                 | `deny`                                                    |

#### Pull Request Review Gate

| Id          | Question                                                  | Kind      | Expected | Blocking                     |
| ----------- | --------------------------------------------------------- | --------- | -------- | ---------------------------- |
| `REVIEW-01` | Does the patch do what the plan says?                     | Predicate | `true`   | Yes                          |
| `SEC-01`    | Does the patch add a hard-coded secret?                   | Predicate | `false`  | Yes, as a second layer only  |
| `FIX-01`    | Can the Coder fix every failed item without a new plan?   | Predicate | `true`   | No                           |

`FIX-01` is the remediation choice of [Gate Outcomes](#gate-outcomes). It counts only when a blocking question votes
`fix`.

| Question                                   | Kind               | Band      | Answer        | Vote                           |
| ------------------------------------------ | ------------------ | --------- | ------------- | ------------------------------ |
| Blocking                                   | Predicate or score | Confident | Meets         | `ready`                        |
| Blocking                                   | Predicate or score | Confident | Does not meet | `fix`                          |
| Blocking                                   | Predicate or score | Uncertain | Any           | `escalate`                     |
| Blocking                                   | Predicate or score | Low       | Any           | `escalate`                     |
| `FIX-01`, a blocking question votes `fix`  | Predicate          | Confident | `true`        | `fix`                          |
| `FIX-01`, a blocking question votes `fix`  | Predicate          | Confident | `false`       | `escalate`                     |
| `FIX-01`, a blocking question votes `fix`  | Predicate          | Uncertain | Any           | `escalate`                     |
| `FIX-01`, a blocking question votes `fix`  | Predicate          | Low       | Any           | `escalate`                     |
| `FIX-01`, no blocking question votes `fix` | Predicate          | Any       | Any           | `ready`, recorded only         |
| Other non-blocking                         | Predicate or score | Confident | Meets         | `ready`                        |
| Other non-blocking                         | Predicate or score | Confident | Does not meet | `draft`, item highlighted      |
| Other non-blocking                         | Predicate or score | Uncertain | Meets         | `ready`                        |
| Other non-blocking                         | Predicate or score | Uncertain | Does not meet | `draft`, item highlighted      |
| Other non-blocking                         | Predicate or score | Low       | Any           | `draft`, item marked unchecked |
| Triage security mark                       | Input              | Not used  | Set           | `draft`                        |
| Triage security mark                       | Input              | Not used  | Not set       | `ready`                        |

- `ready` therefore needs every blocking question confident and met, no other answer that is unreadable or does not
  meet its question (`FIX-01` aside), and no security mark.
- Proposed here: the decision record keeps the highlighted and unchecked items, and the pull request description lists
  them.
- A `draft` never hides a blocking doubt: a blocking question that is not confident and met escalates, with no pull
  request.

Examples use this rubric: `REVIEW-01`, `SEC-01` and `FIX-01` as above, and `QUAL-01`, a non-blocking score with a
minimum of 3. The base answers are `REVIEW-01 = true @ 0.95`, `SEC-01 = false @ 0.98`, `FIX-01 = true @ 0.60` and
`QUAL-01 = 4 @ 0.92`. Each example changes only the answers it lists. No triage security mark is set, unless an example
says so.

| Example | Answers that differ                                            | Outcome                                                                   |
| ------- | -------------------------------------------------------------- | ------------------------------------------------------------------------- |
| R-1     | None                                                           | `ready`: `FIX-01` is uncertain, but no blocking question votes `fix`      |
| R-2     | `QUAL-01 = 2 @ 0.95`                                           | `draft`, `QUAL-01` highlighted                                            |
| R-3     | `QUAL-01 = 2.5 @ 0.70`                                         | `draft`, `QUAL-01` highlighted                                            |
| R-4     | `QUAL-01` refused                                              | `draft`, `QUAL-01` marked unchecked                                       |
| R-5     | `REVIEW-01 = true @ 0.89`                                      | `escalate`: one blocking answer is not confident, whatever the others say |
| R-6     | `REVIEW-01` has no answer                                      | `escalate`                                                                |
| R-7     | `SEC-01 = false @ 0.85`                                        | `escalate`, with no pull request                                          |
| R-8     | `REVIEW-01 = false @ 0.93`, `FIX-01 = true @ 0.91`             | `fix`                                                                     |
| R-9     | `REVIEW-01 = false @ 0.93`, `FIX-01 = true @ 0.80`             | `escalate`: the remediation choice is not confident                       |
| R-10    | `SEC-01 = true @ 0.95`, `FIX-01 = true @ 0.95`                 | `fix`: the Coder removes the value, and the hard gates run again          |
| R-11    | None, and the last triage record has `TRIAGE-01 = true @ 0.95` | `draft`                                                                   |

#### Resolution of #18

Each row is one proposal of [#18]. The rule takes the proposal, and the last column says where it departs and why.

| Proposal of [#18]                                                                                                                                      | Rule                                                                                                                                         | Departure                                                                                                                                                                                                                           |
| ------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Below the low threshold, fail closed: escalate on a blocking predicate, and open no pull request.                                                      | A blocking question in the low band votes `escalate` at the triage, plan and pull request review gates, and `deny` at the tool watchdog.     | The tool watchdog denies instead, because it has no `escalate` outcome and a denial already stops the command.                                                                                                                      |
| Pull request review gate: put each question in a band, and return `ready` only when every blocking predicate is confident and has the expected answer. | Every question votes from its band, and the gate returns the most severe vote.                                                               | An uncertain blocking answer escalates too, because a draft is public and must not publish what a blocking question doubts.                                                                                                         |
| A confident low quality score gives a draft pull request, with the item highlighted.                                                                   | A non-blocking question that is confident and does not meet votes `draft`.                                                                   | The rule also covers non-blocking predicates, uncertain answers that do not meet, and unreadable answers, so that `ready` means every answer was read and none flags a problem.                                                     |
| Plan gate: the score is the share of criteria met, and any failed blocking predicate fails the gate.                                                   | The share of questions met, against a pass mark of 85 percent. A failed or uncertain blocking question votes `revise`, a low one `escalate`. | A score counts as met only when it is confident, like a predicate, because an uncertain score is no more reliable than an uncertain predicate.                                                                                      |
| Tool watchdog: allow only a confident "safe" answer ([#12]).                                                                                           | Only `WATCH-01` confident and `true` votes `allow`.                                                                                          | None.                                                                                                                                                                                                                               |
| Triage: a `security` intent forces the full track and a human review.                                                                                  | `TRIAGE-01` not confidently `false` votes `full` and sets the security mark. The mark caps the pull request review gate at `draft`.          | Triage asks a predicate, not the kind of intent, because only the security kind changes a transition. The human review is the draft cap, because every pull request already gets a human review and no triage outcome can mark one. |
| Triage: a complexity answer at low confidence forces the full track.                                                                                   | `TRIAGE-02` not confidently `true` votes `full`.                                                                                             | The rule also covers the uncertain band, because an uncertain answer is no ground for the light track.                                                                                                                              |
| A remediation choice at low confidence escalates ([#19] names the outcome `escalate`).                                                                 | `FIX-01` not confidently `true` votes `escalate`, when a blocking question votes `fix`.                                                      | The rule also covers the uncertain band, because sending the run back to the Coder on a doubt spends a remediation round for nothing.                                                                                               |

### Rubrics

Decided in [#21]: the files, the build and the rules that reject a rubric. Proposed in [#8] and [#18]: the questions and
their calibration.

- Each decision gate has one rubric, `rubrics/<gate>.yaml`: `triage.yaml`, `plan.yaml`, `tool_watchdog.yaml` and
  `pr_review.yaml`. Each is at version 1, and holds the questions that [Decision Gates](#decision-gates) names, with a
  plain text from its table. The wording of the texts belongs to [#8] and the evaluation harness ([#34]), and so does the
  calibration of each version.
- Each rubric has a version. The version is part of the decision cache key, with the provider and the model version.
- The build validates each rubric and compiles it to JSON, `rubrics/<gate>.json`, next to its YAML. The Workers never
  parse YAML: `krixis_policy::compiled_rubric` embeds the JSON, reads it into `krixis_decider::Rubric` with
  `serde_json`, and checks it again.

| Rubric field | Meaning                                                                                                 |
| ------------ | ------------------------------------------------------------------------------------------------------- |
| `gate`       | `triage`, `plan`, `tool_watchdog` or `pr_review`. Every question of the rubric belongs to this gate.    |
| `version`    | A positive integer, raised on every change to a question. Thresholds are calibrated per version ([#8]). |
| `pass_mark`  | Plan rubric only. The percent of questions met that passes the gate, an integer from 1 to 100.          |
| `questions`  | The questions, in the order the decider asks them.                                                      |

| Question field | Meaning                                                                                               |
| -------------- | ----------------------------------------------------------------------------------------------------- |
| `id`           | Upper-case letters, a hyphen and two digits, such as `PLAN-01`. Unique in the rubric.                 |
| `text`         | The question that the Decision Model answers.                                                         |
| `kind`         | `predicate`, answered `true` or `false`, or `score`, answered with a number from 1 to 5.              |
| `expected`     | Predicate only. The answer that meets the question.                                                   |
| `min_score`    | Score only. The lowest score that meets the question, an integer from 1 to 5.                         |
| `blocking`     | `true` when the question follows the blocking rows of its gate's decision table, `false` otherwise.   |

**The build.** `krixis-rubrics` is a native crate: a tool and a test. `make rubrics` validates each YAML and writes its
JSON. A test of the crate, which `make test` and CI run, fails when a JSON is not its compiled YAML, byte for byte.

- No crate depends on `krixis-rubrics`, so its YAML parser never enters the dependency graph of a Wasm crate, and
  `make wasm-deps` checks it. A build script of a Wasm crate would put the parser in that graph, as a build dependency,
  and run it on every build of the Workers.
- The JSON is checked in, so a review sees what the Workers embed, and the build of a Worker needs no step of its own.
- The parser is [serde-saphyr] 3.0.0: Rust, with an error on a duplicate key by default. It and its parser,
  `granit-parser` 3.0.1, forbid unsafe code. RustSec lists `serde_yml` and `libyml` as unsound and unmaintained
  ([RUSTSEC-2025-0068], [RUSTSEC-2025-0067]), and `unsafe-libyaml`, which `serde_yaml` uses, as unmaintained. That
  advisory names serde-saphyr as an alternative ([RUSTSEC-2024-0449]).

The build rejects a rubric when:

| Rule                                                                                                                                                                                                     | Reason                                                                                                                                                              |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The YAML does not read: a syntax error, a duplicate key, an unknown field, a missing field, a version of 0, a minimum score outside 1 to 5, a malformed id.                                              | A typo fails the build. It never changes a rule without a word.                                                                                                     |
| A predicate has no `expected`, a score has no `min_score`, or a question has the field of the other kind.                                                                                                | The JSON keeps the field of the kind only: a stray field would be dropped silently.                                                                                 |
| Two questions share an id.                                                                                                                                                                               | An answer names its question by id: two questions with one id make the answer ambiguous.                                                                            |
| No question blocks.                                                                                                                                                                                      | The gate would pass on answers that block nothing.                                                                                                                  |
| A question has no text.                                                                                                                                                                                  | It asks the Decision Model nothing.                                                                                                                                 |
| A question named in [Decision Gates](#decision-gates) is missing, or its kind, expected answer or blocking value differs from its table there. `SEC-01` is optional, and follows its table when present. | The rules of each gate read these questions: another rubric would change the rule, not only the question. `SEC-01` is a second layer behind the secret scan ([#9]). |
| It holds `SCOPE-02` ([#9]).                                                                                                                                                                              | The final diff gate computes it from the patch: no model answers it.                                                                                                |
| `pass_mark` is missing from the plan rubric or outside 1 to 100, or present in another rubric.                                                                                                           | Only the plan gate counts the questions met.                                                                                                                        |

Each rule is a tested error of `krixis-rubrics`. The whole-rubric rules are `krixis_policy::check_rubric`: the build runs
them before it writes the JSON, the loader runs them again, and each gate runs them on the rubric it gets and fails
closed on an error. A JSON changed by hand, or a rule of a gate changed since the build, never decides.

**Loading.** The Worker loads the four compiled rubrics with `krixis_policy::compiled_rubric`, through
`Rubrics::compiled` of `krixis-orchestrator` ([#86]). The settings of the loop, in `KRIXIS_RUN_SETTINGS`, no longer
carry them: that variable holds 5 KB at most ([Workers: limits]). The Worker refuses settings that set `rubrics`, rather
than overwrite them, so a rubric written by hand never looks applied. A rubric that does not load fails the event. The
local runner ([#23]) still reads its rubrics from its configuration.

Each gate in [Decision Gates](#decision-gates) names the questions its rules need, and which of them block. The full
question list of each rubric is open ([#8], [#34]). [#8] calibrates each rubric version against a labelled set, and could
not confirm how many questions a provider takes in one call.

## 8. Artifact Contracts

Proposed here. [#7], [#17], [#20] and [#22] name these artifacts, but no issue fixes their fields. The fields below are
a first version, and `krixis-core` will own the schemas.

Every artifact records the time and identifiers that the Durable Object passed in. `krixis-core` reads no clock
([#21]).

### `intent.json`

| Field                              | Meaning                                                                                                                                                         |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `run_id`                           | The run identifier ([#20]).                                                                                                                                     |
| `source`                           | `label`, `schedule` or `command`.                                                                                                                               |
| `delivery_id`                      | The `X-GitHub-Delivery` header of the triggering delivery, in lowercase, for a label ([#20]).                                                                   |
| `repository`                       | Owner and name. It must be in `managed_repositories` ([ADR-0003]).                                                                                              |
| `issue`                            | Number, title and body. Title and body are untrusted.                                                                                                           |
| `requester`                        | Login of the sender of the label event ([ADR-0003]).                                                                                                            |
| `authorized_by`                    | The rule that allowed the sender: `allow_list`, or `repository_role` with its `role` ([ADR-0003], [#20]).                                                       |
| `base`                             | `branch`, the default branch from the trigger payload, and `commit`, the target commit as 40 lowercase hexadecimal digits. Either may be missing ([#7], [#20]). |
| `allowed_paths`, `forbidden_paths` | Scope of the change, from the queue consumer settings ([#10], [#11], [#20]).                                                                                    |
| `overrides`                        | Entries of the built-in forbidden list that a maintainer lifted for one path each, in this run, with who and when ([#11]).                                      |
| `limits`                           | Budget, maximum duration, plan attempts, remediation rounds, from the queue consumer settings ([#19], [#20]).                                                   |
| `received_at`                      | When the ingress accepted the trigger, in milliseconds since the Unix epoch.                                                                                    |

### `plan.json`

| Field        | Meaning                                                                                       |
| ------------ | --------------------------------------------------------------------------------------------- |
| `run_id`     | The run identifier.                                                                           |
| `attempt`    | The plan attempt number.                                                                      |
| `track`      | Light or full ([#19]).                                                                        |
| `summary`    | What the change does, in a few sentences.                                                     |
| `steps`      | Ordered steps. Each step names the files it touches.                                          |
| `files`      | Every path the plan will touch, so that `krixis-policy` can check it before the Coder starts. |
| `tests`      | Tests to add or change.                                                                       |
| `acceptance` | The checks that show the intent is met.                                                       |

### `decision_record.json`

| Field        | Meaning                                                                                              |
| ------------ | ---------------------------------------------------------------------------------------------------- |
| `run_id`     | The run identifier.                                                                                  |
| `seq`        | Position of the record in the run.                                                                   |
| `gate`       | The decision gate.                                                                                   |
| `rubric`     | Rubric id and version.                                                                               |
| `provider`   | Decision Model provider, model name and model version ([#8]).                                        |
| `cache_key`  | Hash of the canonical JSON of the rubric, provider, model and context ([#8]).                        |
| `answers`    | For each question: the answer, its confidence, its band, whether it blocks, and the expected answer. |
| `verdict`    | The outcome of the gate.                                                                             |
| `prev_hash`  | Hash of the previous record of the run's audit trail. None in the first record ([#17]).              |
| `decided_at` | When the decision was made.                                                                          |

### `transition_record.json`

One record per state change of the run, in the order of the revisions ([#17]). It is the transition log: the run's
Durable Object keeps only its current state, and the D1 run index only the last row of each run.

| Field        | Meaning                                                                                              |
| ------------ | ---------------------------------------------------------------------------------------------------- |
| `run_id`     | The run identifier.                                                                                  |
| `revision`   | The revision of the run after the change: 1 for the start, then one more per state change.           |
| `from`       | The state before the change, as JSON. None in the first record.                                      |
| `to`         | The state after the change, as JSON, such as `{"escalated":"stuck"}` ([States](#states)).            |
| `event`      | The id of the event whose transition made the change.                                                |
| `event_kind` | The kind of that event, such as `decision_made`.                                                     |
| `decision`   | The `seq` of the decision record that the event carried, if any. That record comes just before.      |
| `cost`       | The cost that the run had spent then, in the unit of its budget ([Limits](#limits)).                 |
| `changed_at` | When the run entered the new state, in milliseconds since the Unix epoch.                            |
| `prev_hash`  | Hash of the previous record of the run's audit trail. None in the first record.                      |

A transition raises the revision by one when it changes the state, and an event makes one transition. So the
revisions of a run's records are contiguous from 1, and an event that changes nothing writes no transition record.

### R2 Layout

Proposed here: each key is written once and never overwritten. R2 bucket locks block overwrites, so this layout keeps
them usable ([#17]). [#7] puts the patch under `runs/<run_id>/`, and [#22] names the `context/` and `logs/` keys. The
audit trail has its own prefix, `audit/`, so that a lock and a retention cover it alone
([Audit Trail and Retention](#audit-trail-and-retention)).

```text
runs/<run_id>/
  intent.json
  plans/<attempt>.json
  questions/<seq>.json          the question of a clarify outcome, while GitHub writes are off (#60)
  shadow/<seq>-<gate>.json      the answers of the shadow decider of a gate (#95)
  patches/<iteration>.patch
  context/patch-<iteration>.patch  the patch of each iteration (#60)
  context/output-<command>.txt     a tool output above the size threshold (#22)
  logs/<command>-<gate>.log        the whole log of a hard gate that fails (#22)
audit/<run_id>/
  decisions/<seq>-<gate>.json   the decision records (#17)
  transitions/<revision>.json   the transition records (#17)
```

- A question is named by the `seq` of the triage decision record that asked it.
- The answers of a shadow decider are named by the `seq` of the decision record of the same attempt. They decide
  nothing, so they are run artifacts, out of `audit/` ([Decision Providers](#decision-providers), [#95]).
- Each attempt of a decision gate reserves its `seq` before it calls the Decision Model. An attempt that a crash cuts
  leaves no record: its `seq` stays a gap, and the retry takes the next one, so no key is written twice ([#60], [#17]).
- The patch of each `Coding` iteration is kept under `context/` for the Critic and the pull request review gate.
  `Publishing` copies the final one to `patches/` ([#60]). The store streams the copy from one key to the other: the
  Durable Object holds none of it ([Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker)).
- `<command>` is the `CommandId` of the command that ran the tool call or the hard gate, in decimal. A retry of the
  command keeps it, so a crash replay writes the same key, finds it written, and writes nothing
  ([Agent Context](#agent-context)). `<gate>` is `format`, `lint` or `tests`.

### `run_id`

Proposed in [#20].

- A `run_id` starts with `krixis-` and uses only `[a-z0-9-]`, so it is safe in R2 keys.
- It is derived from the trigger, for example a digest of the repository, the issue and the delivery id. The digest and
  the inputs for schedules and commands are open.
- It names the run's Durable Object through `id_from_name`, so creating the same run twice reaches the same object
  ([ADR-0001]).
- A redelivered webhook keeps the same `X-GitHub-Delivery` header, so a redelivery does not start a second run
  ([ADR-0003]).

## 9. GitHub Integration

Decided by [ADR-0003]. Proposed in [#14] and [#15].

### Triggers and Authorization

Decided by [ADR-0003]. The ingress handles each delivery in this order. An error at any step denies, and nothing is
enqueued.

1. Read the raw body. Verify `X-Hub-Signature-256` with the webhook secret, in constant time. Answer `401` to a missing
   or wrong signature, before any JSON parsing.
2. Read the kill switch from its KV namespace ([Kill Switch](#kill-switch)). Drop the delivery with `200` while it is
   on. Answer `503` while it cannot be read.
3. Keep only `issues` with `labeled` and the label `krixis/run`, and `issue_comment` with `created`. Answer `2XX` and
   drop every other event.
4. Check that the repository is in `managed_repositories`.
5. Deny the factory's own GitHub App and bot account.
6. Authorize the sender.
7. Enqueue the normalized intent, with the requester's login, the rule that allowed it and the delivery id. Answer
   `2XX`.

**Labels.** The trigger label is `krixis/run`. Every GitHub label that the factory defines or applies follows the
form `krixis/<name>`.

**Who may start a run.** Any one of these rules grants access:

1. The static allow-list of GitHub logins. An empty list grants nothing.
2. The sender's role on the repository, read from `GET /repos/{owner}/{repo}/collaborators/{username}/permission`.
   The check reads `role_name`, never `permission`. It accepts Triage, Write, Maintain and Admin. It denies the Moderate
   role and custom roles.

A sender of type `Bot` or `Organization` passes only through the static allow-list. Repositories owned by a personal
account rely on the static allow-list until their `role_name` values are confirmed.

**Who may resume a run.** The requester or a maintainer. See [Waiting for a Human](#waiting-for-a-human).

**Denied senders.** The ingress logs the denial and answers `2XX`. It posts nothing on the issue.

**Issue templates.** Templates must not apply `krixis/run`.

**Schedules.** A schedule has no sender to check. The operator defines it in the Worker configuration.

### Managed Repositories and Daily Write Cap

The ingress check of `managed_repositories` is decided ([ADR-0003]). The rest is proposed in [#14], and built in the
`github` module of `krixis-orchestrator` and in `krixis-worker`:

- The control plane has one GitHub client. Every write (comment, branch, commit, pull request, label) checks its target
  against `managed_repositories`, ignoring case. It refuses a target it cannot resolve.
- An empty list denies every write.
- A daily write cap per repository, kept in a Durable Object, stops the writes and alerts when it is reached.
- The token's repository selection equals `managed_repositories`, so GitHub rejects what the in-band check misses.

**The check point.** Every write passes one check point after its routing and before any token or request. A denied
write mints no token and reaches no API. The check point allows a write only when, in this order:

1. `managed_repositories` is not empty, and holds the managed repository of the run, ignoring case.
2. The target resolves. A comment or a pull request reaches the managed repository itself. A push reaches its fork, named
   by the fixed rule `<fork owner>/<name of the managed repository>`. Any other target is refused, and so is a fork that
   is itself in `managed_repositories`: the factory never pushes to a managed repository.
3. The ledger of the managed repository gives the write a slot of the daily write cap.

The client checks what needs no request before the check point, since the check point takes a slot: the base branch of a
pull request, and the issue number and the text of a comment. The factory applies no label yet. A label would be one more
kind of write through the same check point.

**The fork.** The fork is not a managed repository, yet commits go there. A push is checked through the managed
repository it derives from: the check point holds the managed repository of the run, derives the fork again by the
fixed rule, and refuses any other target. The client then reads the fork and checks that GitHub marks it as a fork of
that managed repository ([Pull Requests from a Fork](#pull-requests-from-a-fork)). The push counts on the cap of the
managed repository: the cap of a repository bounds every write that its runs make, on it and on its fork.

**Where the settings live.** `managed_repositories` and `daily_write_cap` are the `github` field of the settings of the
loop: the `KRIXIS_RUN_SETTINGS` variable of `krixis-worker`, for example
`"github": {"managed_repositories": ["mechanema/krixis"], "daily_write_cap": 20}`. Each entry is `owner/name`, checked as
GitHub names an owner and a repository: an invalid entry fails the settings. A missing field is an empty list, which
denies every write. The ingress keeps its own copy, to drop the triggers of other repositories ([ADR-0003]). Both lists
must be equal, and equal to the selection of the App's installations
([Set up the GitHub App and the fork][how-to: GitHub App]).

**The daily write cap.** One Durable Object per managed repository, named from `owner/name` in lowercase, keeps a ledger
in its SQLite storage. The run's Durable Object reaches it through the `WRITE_CAP` binding: an id from the name, its
stub, then a `fetch` ([workers-rs `durable.rs`]).

- Each write that takes a slot is one row: its key, `<run_id>/<command id>`, and its UTC day. A retry keeps the key, so
  it finds its slot and is never counted twice, even after midnight. A write that a retry finds on GitHub took its slot
  on its first attempt.
- The day is the UTC day of the clock of the run, which the loop passes in. The ledger reads no clock, and the tests
  move a test clock.
- A slot stays spent when its write fails afterwards: the cap counts the writes it allowed, which errs on the side of
  fewer writes.
- The check and the count are one step. The handler reads its body first, then reads the count and inserts the row with
  no `await` in between. The input gate delivers no other event while that synchronous code runs, the writes made with
  no `await` in between commit as one transaction, and the output gate holds the answer until they are stored
  ([Rules of Durable Objects]). So two runs cannot both take the last slot. The native tests race threads on the ledger
  in memory, whose lock spans the same read and insert.
- When the ledger cannot be reached, or answers anything but a count within the cap it was sent, the write is denied.
- Rows older than 7 days are dropped. A retry comes within minutes.
- The class has SQLite storage, declared in the `exports` field of `wrangler.jsonc` like the run's Durable Object: a new
  class is one more entry, with no migration tag ([Durable Objects: exports]).

**The value of the cap.** 20 writes per managed repository and UTC day by default, and `daily_write_cap` in the
settings changes it. A run that asks one question takes four slots at most: the question, the push to the fork, the pull
request, and the notice of an escalation. Its retries reuse their slots. Twenty is five such runs a day on one
repository, each with a pull request that a human reviews. The cap is a brake on a run or a loop that writes too much,
not a quota. 0 denies every write.

**The alert.** When a write takes the last slot of the day, and when the cap denies a write, the ledger logs one JSON
line at error level with `"alert": "krixis.write_cap.reached"`, the repository, the day, the count and the cap. Workers
Logs indexes the fields of a JSON log line, and a log-query alert can send matching lines by email, webhook or PagerDuty
([Workers Logs]). The check point logs the same alert through `tracing`, for a host with a subscriber such as the local
runner ([#23]). The denied write fails its command with the reason, which the run's Durable Object logs as an error.
[#16] routes the alert with the other alerts of the factory ([Alerts](#alerts)). Workers Logs keeps these lines 7 days,
as every log of the factory ([Audit Trail and Retention](#audit-trail-and-retention)). The deployment must keep Workers
Logs on, as both `wrangler.jsonc` files set it.

**Comments.** The question of a `clarify` outcome and the notice of an `Escalated` or `Closed` run are issue comments,
with the `issues: write` token of the managed repository.

- Their text is fixed in `krixis-orchestrator`, with the run id and the reason of the state. No model output, Decision
  Model answer or text of the issue reaches a comment.
- Each comment ends with the hidden marker of its command. Before it posts, the client reads the comments of the issue,
  100 per page in ascending order of their id ([GitHub: issue comments]), and posts only if none holds the marker. It
  reads 10 pages at most: on a longer issue, the write fails instead of posting a comment that might be there already.
- The marker is predictable: anyone who can comment on the issue can write it. So the client trusts only a comment whose
  `performed_via_github_app.client_id` is the client ID of the App. GitHub sets that field, and a user cannot, so a
  planted marker never hides the comment of the factory. Should GitHub leave the field out of a comment of the App, a
  retry posts the comment again: a duplicate, never a hidden comment.
- The repository and the issue come from the intent: `repository`, with `owner` and `name`, and `issue`, with its
  `number` (see [`intent.json`](#intentjson)), which the queue consumer fills ([#20]). A run without them fails each
  write with an error that says so.
- The commit and the pull request ([#7]) fail before any GitHub call, with an error that names [#7]: they would take a
  slot and mint a token for nothing.

**What GitHub rejects.** Each token names one repository and the permissions of one write
([Pull Requests from a Fork](#pull-requests-from-a-fork)), and GitHub grants a token only the repositories that its
installation selects ([GitHub: installation tokens]). So the installation on each account that owns managed repositories
selects exactly the repositories of `managed_repositories`, and the installation on the fork owner selects exactly their
forks. A write that the check point lets through by mistake, to a repository outside that selection, then fails at the
installation lookup or at the token. This holds for the accounts that the operator controls. The App is public, so
anyone can install it on their own repositories, and GitHub would grant a token there: only the check point covers such
an installation, and the audit job of [#16] raises an alert on it ([Audit Job](#audit-job)).

### Pull Requests from a Fork

Proposed in [#15]. The GitHub facts below were checked on 2026-12-03, against the GitHub documentation and the REST API
description of GitHub, version 2026-03-10. `krixis-orchestrator` holds the client (its `github` module) and
`krixis-worker` signs and sends. The deployment checklist is [Set up the GitHub App and the fork][how-to: GitHub App].

- Commits go to a fork owned by the factory. Pull requests target the managed repository from that fork. For a
  pull request across repositories, `head` takes the form `username:branch` ([GitHub: create a pull request]). The client
  sends `<fork owner>:<run_id>` as `head`, a branch of the managed repository as `base`, and `maintainer_can_modify:
  false`: the token of the managed repository has no write access to the fork ([create-pull-request: push to a fork]).
- Workflows triggered from a fork get no secrets, except `GITHUB_TOKEN`, and that token is read-only in pull requests
  from forks ([GitHub: secrets in Actions], [GitHub: pull_request event]).
- The App private key lives in a Worker secret, `GITHUB_APP_PRIVATE_KEY`. Its client ID and the fork owner are Worker
  variables.
- Branch protection or rulesets on every managed repository require a human approval. The bot can neither approve nor
  bypass them.
- The deployment documentation lists these settings as a checklist: [Set up the GitHub App and the fork][how-to: GitHub
  App].

**Who owns the fork.** The operator creates it, in an account of the factory that owns no managed repository, under the
name of the managed repository. The client refuses a fork owner that owns the managed repository.

- Creating a fork through the API needs the `administration` permission (write), and an installation of the App on
  every repository of the destination account ([GitHub: create a fork]). `administration` also edits rulesets and
  branch protection, so the App never gets it.
- Before each push, the client reads the fork with `GET /repos/{owner}/{repo}`, which needs `metadata: read` only, and
  checks that `fork` is true and that `parent` is the managed repository, ignoring case.
- Actions stay disabled on the fork, and the fork holds no secret: the factory pushes model-written code there.

**One token or two.** Two, and one per write.

- An installation token reaches the repositories of one installation, and an installation belongs to one account
  ([GitHub: installation tokens]). The fork and the managed repository belong to two accounts, so no token reaches both
  ([create-pull-request: push to a fork]).
- Each write gets its own token, for one repository named in `repositories`, with the permissions of that write in
  `permissions`:

| Write or read           | Repository of the token | Permissions            |
| ----------------------- | ----------------------- | ---------------------- |
| `Question`              | The managed repository  | `issues: write`        |
| `Notice`                | The managed repository  | `issues: write`        |
| `PushToFork`            | The fork                | `contents: write`      |
| `OpenPullRequest`       | The managed repository  | `pull_requests: write` |
| The base of the run     | The managed repository  | `contents: read`       |
| The tarball of the base | The managed repository  | `contents: read`       |

- Every token also has `metadata: read`. No token asks for `workflows`: GitHub refuses a reference update that touches a
  workflow file without it ([GitHub: permissions for GitHub Apps]), behind the final diff gate.
- The client checks the reply before it uses the token: one repository, the one asked for, and no permission beyond the
  request and `metadata: read`. A wider token is never used.
- The permissions of an App apply to all its installations, so the installation on the managed repositories also grants
  `contents: write`. The client never asks for it there, and a test checks that only a token of the fork carries it. The
  reads of [Git Flow](#git-flow) ask there for `contents: read`.

**Token lifetime.** An installation token expires one hour after it is created ([GitHub: installation tokens]). The
client mints one per write, not per run.

- A token is never stored: not in SQLite, R2, an artifact, a log, an error message or the sandbox. The memory of the
  Durable Object is lost on eviction, and a run can last longer than an hour, so a token per run would have to be stored
  or minted again anyway.
- A write ends within one alarm, 15 minutes at most. The client stops using a token 20 minutes before it expires, then
  revokes it when the write ends (`DELETE /installation/token`).
- The token, the App JWT and the key never show in a `Debug` output or an error, and a test checks them, and the logs.
- A write costs three more requests: the installation lookup (`GET /repos/{owner}/{repo}/installation`, with the JWT),
  the token, and its revocation.

**The App JWT.** Signed with `RS256`. `iat` is 60 seconds in the past, against clock drift, `exp` 9 minutes ahead,
below the 10 minutes that GitHub accepts, and `iss` is the client ID, which GitHub recommends over the App ID
([GitHub: App JWT]). Every request carries a `User-Agent` and `X-GitHub-Api-Version: 2026-03-10`
([GitHub: API versions]).

**Signing in Wasm.** The Worker signs with the Web Crypto API of the Workers runtime: RSASSA-PKCS1-v1_5 with SHA-256
([Workers: Web Crypto]). It imports the key once per instance, as non-extractable and for signing only, and drops its
bytes.

- GitHub hands out the key as a PKCS#1 `RSAPrivateKey` PEM file ([GitHub: private keys]). Web Crypto imports an
  RSASSA-PKCS1-v1_5 private key as `pkcs8` or `jwk` ([W3C: Web Cryptography API]), so the operator converts it once with
  `openssl pkcs8 -topk8 -nocrypt`. The Worker refuses a PKCS#1 key with an error that names this step.
- The `rsa` crate is not used. RUSTSEC-2023-0071, the Marvin attack, marks `rsa` 0.10.0 and later as patched, and 0.10.0
  is published ([RUSTSEC-2023-0071]), so `cargo-audit` would not block it. The runtime's implementation still keeps RSA
  arithmetic out of the Wasm module ([#21]), and lets the key stay non-extractable.

**Where the key lives.** A Worker secret, named in `secrets.required`: `wrangler deploy` fails when it is missing
([Wrangler: secrets configuration]). A Worker secret holds at most 5 KB ([Workers: limits]). `workers-rs` v0.9.0 also
reads Secrets Store secrets (`Env::secret_store`, [workers-rs `secret_store.rs`]). A Secrets Store secret is an account
secret, and the store is in beta, with one store per account ([Secrets Store: manage secrets]), while a Worker secret
reaches this Worker only.

**Human approval.** The bot cannot approve its own pull request: GitHub does not let an author approve their pull
request ([GitHub: required reviews]). It cannot change a rule: it has no `administration` permission. It is on no bypass
list.

- Before it opens a pull request, the client reads the active rules of the base branch and their rulesets
  (`GET /repos/{owner}/{repo}/rules/branches/{branch}` and `GET /repos/{owner}/{repo}/rulesets/{ruleset_id}`), with
  `metadata: read` only ([GitHub: rules]). It opens the pull request only when a ruleset with a `pull_request` rule
  requires at least one approval and its `current_user_can_bypass` is `never`.
- Reading classic branch protection needs `administration: read`, so the client cannot see it, and rulesets in
  `evaluate` mode are not returned. The checklist asks for an active ruleset.

**The check point.** Every write goes through one client, and passes one check point after its routing and before any
request: `managed_repositories` and the daily write cap ([Managed Repositories and Daily Write
Cap](#managed-repositories-and-daily-write-cap)). The question, the notice, the commit and the pull request are
written. What the client can check alone, it checks before the check point, which takes a slot: the patch of a push
and the text of a pull request too.

The two reads of a run, its base and the tarball of its target commit, pass the same check point ([#7]):
`managed_repositories`, ignoring case, and nothing else, since a read reaches the managed repository itself. A read
takes no slot of the daily write cap: the cap is a brake on what the factory changes on GitHub, and a read changes
nothing. A run makes them once, before its first sandbox call, and again only on the retries of that call. A read
denied by the check point mints no token, like a write.

- The fork is checked through its managed repository: a push is checked against the managed repository of its run, and
  its fork derives from it by a fixed rule and is checked at use.
- The token of each write reaches one repository: a managed repository, or its fork. That is narrower than a token
  whose repository selection equals `managed_repositories`.

**The commit.** Built in [#7], with the token of the fork, after the check of the fork:

1. **The parent.** `GET /repos/{fork}/git/commits/{base}`, whose documented statuses are 200, 404 and 409. On a 404,
   the client syncs the branch of the base on the fork
   once (`POST /repos/{fork}/merge-upstream` with that `branch`, `contents: write`), then reads the parent again. A
   parent still missing fails the push.
2. **The old files.** The client reads the tree of the parent one directory at a time, along the paths of the patch
   only (`GET /repos/{fork}/git/trees/{sha}`, never recursive, so never cut by the limit of 100,000 entries and 7 MB of a
   recursive listing). Each file that the patch changes or deletes must be in the base with the mode and the full blob id
   of the old side of the patch, and each file that it creates must not be there. Otherwise the patch was not computed
   against the target commit, and the push fails before any write.
3. **The new files.** The control plane applies the patch itself, section by section as the parser of the final diff
   gate delimits them: the hunks of a text change to the old file, byte for byte, with no fuzz; the first block of a
   `GIT binary patch`, base85 then zlib, as a literal or a Git delta against the old file. An old file whose content the
   patch needs is read from the fork (`GET /repos/{fork}/git/blobs/{sha}`) and checked against its blob id, once its
   tree entry gives a `size` under the cap: the schema makes `size` optional, so an entry without one fails the push. Each result
   must have the full blob id of the `index` line: the SHA-1 of `blob <size>`, a NUL byte and the content. A file that
   only changes its mode keeps the blob of the base. Each new blob is created in base64 (`POST /repos/{fork}/git/blobs`), and
   GitHub must answer the same blob id. A file above 8 MiB, old or new, fails the push, and so does a patch of more than
   1,000 files: the Worker holds one file and its base64 at a time.
4. **The tree.** `POST /repos/{fork}/git/trees` with the tree of the parent as `base_tree`, and one entry per path of the
   patch: its mode and its blob, or a `null` blob for a deletion.
5. **The commit and the branch.** The branch of a run is its `run_id`. If it exists, its commit must have the tree of
   step 4 and the base as its only parent, and the write is found; any other commit fails the push, and the branch is
   never moved. Otherwise the client creates the commit (`POST /repos/{fork}/git/commits`), with the base as its only
   parent, the fixed message of the run, and `Krixis <noreply@krixis.invalid>` as author and committer, at the date that
   the run stored before the first attempt, then the branch (`POST /repos/{fork}/git/refs`, `refs/heads/<run_id>`).

The commit holds exactly the bytes that the final diff gate read. Reading each changed file back from the sandbox, and
checking its blob id against the `index` line, would bind the commit to the `index` line only: a process of the sandbox
can change the Git directory of the agent, so that the hunks of a patch, which the secret scan, the Critic and the pull
request review gate read, do not match its `index` line. Applying the patch in the control plane binds the commit to
the hunks, and checking the blob id of each result against the `index` line and the old side against the base commit
makes any disagreement fail the push, never commit something else. It costs a read of each old file that a text change
or a binary delta needs, and the code of the applier, which the tests run against the output of `git diff`.

The final diff gate rejects symbolic links, gitlinks and new executables, and `git diff --no-renames` writes no rename
or copy: the commit refuses each of them again.

**The parent on the fork.** GitHub documents that "repositories in the network share Git data", and that "commits pushed
to any repository in a network can be accessible from other repositories in that network"
([GitHub: about forks](https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/working-with-forks/about-forks),
checked on 2026-12-04). It does not say whether the Git Data API of a fork resolves a commit that only the upstream
holds, as a parent or a `base_tree`, so the client checks it, and syncs the branch of the base on the fork when it does
not ([GitHub: sync a fork branch](https://docs.github.com/en/rest/branches/branches#sync-a-fork-branch-with-the-upstream-repository)).
The sync merges the upstream branch into the branch of the same name on the fork: the fork copies its default branch
only, so a base on another branch fails the push.

**The pull request.** Built in [#7], with the token of the managed repository, after the check of the rulesets of the
base branch. The title and the description are fixed text, with the run id, the issue number and the base: no model
output and no text of the issue. `head` is `<fork owner>:<run_id>`, `base` the branch of the base of the run, and
`draft` follows the pull request review gate.

**Retries.** A `WriteGitHub` cut by an eviction comes back as `CommandFailed`, and the retry rule sends it again with
the same idempotency key ([Run Orchestrator](#run-orchestrator)). Each write must find the one that already happened:

- a comment ends with a hidden marker made of the `run_id` and the command id, and a retry looks for it on the issue
  before it posts;
- the blobs and the tree of a push are content-addressed, so a retry creates the same objects again. The branch of a run
  is its `run_id`: a retry reads it before it creates a commit, and finds the push of an earlier attempt when its commit
  has the same tree and the base as its only parent. A reply other than 201 to the creation of the branch, a 422
  included, never counts as done: when its errors carry the code `already_exists`
  ([GitHub: troubleshooting the REST API]) or the reply is lost, the client reads the branch again and applies the same
  check. A commit created by an attempt that a crash cut before its branch stays unreferenced;
- a pull request is looked up by its `head` (`GET /repos/{owner}/{repo}/pulls?head=<owner>:<branch>&state=all`) before
  it opens, and again after any reply other than 201. One from the branch of the run to another base fails the write;
- the commit is identical on a retry when GitHub signs nothing: the same tree and parent, the same message, and author
  and committer dates taken from the stored state, never from the clock of the retry. The check of the branch compares
  the tree and the parent, not the commit id, so a retry holds even if the commit id differs.

## 10. Operations

Decided by [ADR-0001] and [ADR-0003]. Proposed in [#16] and [#17]. The limits of Wasm in a Worker are decided in
[#21].

### Audit Job, Stuck-Run Detector and Kill Switch

Decided in [#16].

- **Kill switch.** One global switch, read by the ingress and by every run: see [Kill Switch](#kill-switch).
- **Shut-off procedure.** Turn the switch on, wait until the runs are `Suspended`, then suspend the App's installations,
  revoke the LLM keys and the AI Gateway token, and rotate every secret before turning the switch off. The steps are in
  [how-to: shut off the factory].

#### Cron Jobs

- Cron Triggers run a Worker's `scheduled()` handler on a schedule, in UTC ([Cron Triggers]). `workers-rs` exposes it as
  `#[event(scheduled)]` ([workers-rs `worker-macros`]).
- **Which Worker.** `krixis-worker` hosts both jobs. It already holds the App's private key and the `RUN` and
  `WRITE_CAP` bindings, and the D1 run index, `RUN_INDEX`. Another Worker would need a second copy of the App key, and the
  ingress never holds it ([ADR-0003]).
- **Which credentials.** Those of `krixis-worker`, and no new one ([Who Holds Which
  Credential](#who-holds-which-credential)).
- `triggers.crons` lists `*/15 * * * *`, the stuck-run detector, and `7 * * * *`, the audit job. The handler runs the
  job that the expression names, and a test keeps the file and the code in step.
- The jobs only read, and post events to runs. The kill switch does not stop them: they keep reporting during a
  shut-off.

#### Stuck-Run Detector

- **The threshold.** A run is stuck when it is not terminal and its earliest timer is overdue by more than 30 minutes
  (`Run::STUCK_AFTER`). Every state that is not terminal keeps a timer: the duration limit while the run is active, the
  clarification deadline in `AwaitingHuman`, the check of the kill switch in `Suspended`. An alarm can fire late, but not
  by 30 minutes: a timer that late means the alarm of the object is lost, or its wake keeps failing. Thirty minutes stays
  far below the duration limit of a run.
- **Who decides.** The run's Durable Object, from its own state ([ADR-0001]). Every 15 minutes, the detector reads from
  the [Run Index](#run-index) the runs that are not terminal and whose state has not changed for 30 minutes:
  `terminal = 0 AND changed_at <= ?1`, the oldest change first, through the index `run_index_quiet`. It posts
  `StuckReported` to each, with the event id `stuck-<run_id>-<time>`. The run escalates only when its own rule finds it stuck, with a comment that says
  why. Otherwise the event changes nothing.
- Any event delivered to the Durable Object also sets its alarm again, to the earliest row of the schedule table. So the
  report also restarts a run whose alarm was lost, before its timer is 30 minutes late.
- The report also writes the row of the run again, so a row that a failed write left behind catches up
  ([Run Index](#run-index)).
- An escalated run logs the alert `krixis.run.stuck`.
- A tick that cannot read the index logs one JSON line at error level, and reports no run.

#### Audit Job

- **Which GitHub API.** The audit reads what the App can reach and what it wrote, not the activity feed of the bot. The
  Events API cannot serve: it "is not built to serve real-time use cases", its latency is 30 seconds to 6 hours, and it
  keeps 300 events of the last 30 days ([GitHub: events]). The audit reads:
  - `GET /app/installations`, with the App's JWT: every account that the App is installed on, with
    `repository_selection` and `suspended_at` ([GitHub: list installations]);
  - `GET /repos/{owner}/{repo}/issues/comments`, with `since`, on each managed repository: its comments, with
    `performed_via_github_app.client_id` ([GitHub: issue comments]).
- **Installations.** Each hour, an installation raises the alert `krixis.audit.installation` when its account owns no
  managed repository and is not the fork owner, or when it grants every repository of its account. A suspended
  installation is logged with no alert: suspending is a step of the shut-off.
- **Comments.** The rule: a comment of the App must hold the marker of a command, and the key of that command must be in
  the ledger of the daily write cap of its repository. Any other comment of the App raises `krixis.audit.comment`.
- An audit that cannot run, for want of a setting, a credential or a reply, logs `krixis.audit.unreadable`.
- **Open:**
  - The listing of the comments. It needs an installation token with "Issues" read only, never the write token of a
    run, and a read route on `WriteCapObject` for the keys of a day. The ledger keeps 7 days, so the window of the audit
    must stay below that.
  - The audit of pushes and pull requests: the commits on the branches of the forks, and the pull requests of the App,
    against the ledger.

#### Alerts

Each alert of the factory is one JSON log line at error level, with an `alert` field. Workers Logs indexes the fields of
a JSON log line, and a Monitor sends an alert from a query of the logs ([Workers Logs]). So one query on the `alert` field
routes them all, and each deployment routes it to a person.

| Alert                           | Logged by                    | When                                                             |
| ------------------------------- | ---------------------------- | ---------------------------------------------------------------- |
| `krixis.write_cap.reached`      | `WriteCapObject`             | The daily write cap of a repository is reached ([#14]).          |
| `krixis.kill_switch.unreadable` | Both Workers                 | The kill switch cannot be read: it counts as on.                 |
| `krixis.run.stuck`              | The run's Durable Object     | A run is escalated as stuck.                                     |
| `krixis.audit.installation`     | The audit job                | An installation of the App that the factory does not expect.     |
| `krixis.audit.comment`          | The audit job, once it lists | A comment of the App that no command of the factory wrote.       |
| `krixis.audit.unreadable`       | The audit job                | The audit could not run.                                         |
| `krixis.audit_trail.unwritten`  | The run's Durable Object     | A record of the audit trail is not in R2 yet ([#17]).            |
| `krixis.context.unstored`       | The run's Durable Object     | R2 did not take a tool output or a hard gate log ([#22]).        |

### Audit Trail and Retention

Decided in [#17]. The operator steps are in [Lock the audit trail][how-to: audit trail].

The audit trail of a run is its decision records and its transition records, under `audit/<run_id>/`
([R2 Layout](#r2-layout)). It is the transition log that [ADR-0001] asks for: the run's Durable Object keeps only its
current state, and the D1 run index is a derived view.

**Both a hash chain and a bucket lock.** Each guards against what the other misses.

- The chain shows a change. Each record carries the hash of the record before it, one chain per run, so a changed,
  removed or reordered record breaks a link. A lock alone would not show a record that someone wrote with the
  credentials of the bucket under a key that was free.
- The lock prevents a change. Nobody can delete or overwrite a record under `audit/` for 365 days, not even with the
  credentials of the bucket. A chain alone would show the damage, but not prevent it. Locks do not prevent new objects,
  so the run keeps appending ([R2 bucket locks]).
- The run's Durable Object keeps the head of the chain: the number of records and the hash of the last one. So removing
  the last records, or writing a whole new chain, does not go unseen. The object never deletes its storage.

**The chain.**

- The body of a record is the canonical JSON of RFC 8785, as `krixis-decider` writes it for its cache key ([#8]).
  `prev_hash` is the SHA-256 hash, in lower-case hexadecimal, of the stored bytes of the record before it. The verifier
  hashes the bytes it reads, and never parses then writes them again.
- One chain per run holds both kinds, in the order of the commits. The decision record of an event comes before the
  transition record of the same event, which names its `seq` in `decision`.
- A decision that the run no longer waits for is still chained: it has a decision record and no transition record.

**Written in the same step as the state ([ADR-0001]).**

- The commit that applies an event builds its records, links them to the head, and stores them with the new state and
  the new head, in one SQLite transaction: an outbox. A replay of the event finds its id applied, and builds nothing.
  Two calls of the same object can interleave while one waits on R2 ([Rules of Durable Objects]): building the records
  in the commit keeps the chain from forking.
- After the commit, the object appends each record of the outbox to R2, then removes it from the outbox. A key is
  written once. An append that finds the same bytes is a retry, and succeeds. An append that finds other bytes fails.
- A record that R2 does not take stays in the outbox. The object logs the alert `krixis.audit_trail.unwritten`, sets a
  wake 60 seconds later at most, and appends it again then ([Alerts](#alerts)). A key that holds other bytes never
  succeeds: the alert repeats until an operator looks.

**The verifier.** `verify` in `krixis-orchestrator` walks the stored records of a run from the first, and compares the
walk with the head that the run's storage keeps.

- It accepts the gaps of `seq` by rule: each attempt of a decision gate reserves its `seq` before it calls the Decision
  Model, and an attempt that a crash cuts leaves no record ([R2 Layout](#r2-layout)).
- It reports a record whose link is broken, which shows a changed or removed record before it; a fork; a record that
  the walk does not reach; a `seq` that does not grow, or a revision that is not the next; a record under another key
  than its own; a transition whose decision is not the record before it; and a walk whose end is not the stored head.
- A local run verifies its trail when it stops ([Local Mode](#local-mode)).

**Retention.** One period per data kind, as constants of `krixis_core::retention`. The operator applies the R2 rules
with Wrangler, and a test checks the documented commands against the constants.

| Data kind                                         | Kept     | Why                                                                                                                                                                                                                                                                             |
| ------------------------------------------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Run artifacts, `runs/`                            | 90 days  | Long enough to read back a run whose pull request is still open. A lifecycle rule deletes them, and no lock covers them: a leaked secret must stay deletable. The stored tool outputs and hard gate logs ([#22]) are run artifacts.                                             |
| Decision records and transition records, `audit/` | 365 days | A year covers a yearly review of the factory. A lock holds each record 365 days, and a lifecycle rule deletes it when the lock ends.                                                                                                                                            |
| Traces                                            | 7 days   | Off: both `wrangler.jsonc` files turn Workers traces off explicitly. Turned on, Workers traces keep 7 days ([Workers traces]).                                                                                                                                                  |
| Logs                                              | 7 days   | Workers Logs and the logs of the containers keep 7 days at most ([Workers Logs], [Observability datasets]). So does AI Gateway, for a gateway created since September 24, 2026; an older one keeps Legacy Logs until they are deleted, without payloads ([AI Gateway logging]). |
| Sandbox snapshots                                 | Not kept | None is taken: only the `durable_object` scheduling policy takes snapshots, and the sandbox keeps the default policy ([Container snapshots]).                                                                                                                                   |

- Lock rules take precedence over lifecycle rules ([R2 bucket locks]). So the rules contradict when a lifecycle rule
  would expire a locked prefix before its lock ends, or when a lock covers `runs/`. The tests of `krixis-core` refuse
  both.
- The head of a chain outlives its records. A run is verified within its 365 days.
- The D1 run index and the SQLite storage of the run's Durable Object have no retention yet. Neither holds a prompt or a
  diff, except the conversation of an agent, in the storage of its run.

### Observability

Decided by [ADR-0001]. The exports and the redaction rule are decided in [#17].

- The run's Durable Object writes one row per run to the D1 run index on each state change ([Run Index](#run-index)).
- What leaves the Workers: the lines that they write to the console, in Workers Logs; the standard output and error of
  the sandbox containers, in the logs of the containers; and the metadata of each model call, in the logs of AI
  Gateway. Workers traces are off, and the Workers have no `tracing` subscriber, so the spans and events of the
  orchestrator stay in the process. An OpenTelemetry export, if a deployment sets one in the dashboard, carries the same
  logs ([Workers OpenTelemetry export]).
- **The redaction rule.** No log line, span or error message holds a prompt, a model response, a diff or file contents.
  Each of them stays in its store: the conversation in the run's Durable Object, the patch and the tool outputs in R2.
  - A stored tool output or hard gate log is logged by its key, its size and the error of its store, never by a byte of
    its content ([Agent Context](#agent-context)).
  - A download of a crate is logged by its run, its host, its crate, its version, its outcome and its size, never by a
    byte of its body ([Sandbox Egress](#sandbox-egress)).
  - An error of a reply keeps its HTTP status, and sometimes the length of its body, never a byte of the body: AI
    Gateway, GitHub and the sandbox agent.
  - An error that decodes JSON keeps its kind, line and column, never the message of `serde_json`, which can quote the
    input.
  - AI Gateway stores no request and no response body: the Worker sends `cf-aig-collect-log-payload: false`
    ([AI Gateway logging]).
  - The sandbox agent logs the program that it runs, never its arguments or its output.
  - Tests of each client feed a reply that holds a marker, and check that the error does not.
- Spans of pure computation show no duration in Rust Workers, unless they include I/O ([#21]).

## 11. Platform Constraints

### Rust as Wasm in a Worker

Decided in [#21]. The rules hold for `krixis-worker` and `krixis-ingress`, and for the crates they build on.

**Memory.** An isolate has 128 MB, and several Durable Objects of the same class can share it ([ADR-0002],
[Workers: limits]). The linear memory of a Wasm module grows and never shrinks, so the largest body that a Worker holds
sets its memory for the life of the isolate. Each artifact body is streamed, or bounded by a cap whose overflow fails the
run. None is ever cut.

| Body                                                      | Rule                                                                                                                                                                                                           | Reason                                                                                                                                                                                                                                                                                                                                                                                 |
| --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The tarball of the repository, from GitHub to the sandbox | Streamed chunk by chunk, under `archive_max_bytes`, 256 MiB by default ([#7]).                                                                                                                                 | A repository can be larger than the isolate, and the control plane never reads it: the agent extracts it.                                                                                                                                                                                                                                                                              |
| The crates of the lockfile, from crates.io to the sandbox | Streamed chunk by chunk and hashed, under `crate_max_bytes`, 16 MiB, and `crates_max_bytes`, 256 MiB per attempt, 2,000 crates at most. The lockfile is read whole, under `lockfile_max_bytes`, 4 MiB ([#51]). | The control plane needs no byte of a crate: it checks the SHA-256 on the way, and the agent unpacks it ([Sandbox Egress](#sandbox-egress)).                                                                                                                                                                                                                                            |
| The patch, from the sandbox (`Sandbox::diff`)             | Bounded by `MAX_PATCH_BYTES`, 16 MiB. The loop always asks for an explicit limit, `diff_max_bytes` or the cap, and checks the length it gets again. The settings refuse a `diff_max_bytes` above the cap.      | The loop needs the patch whole: it hashes it, parses it for the final diff gate and builds the commit from it. 16 MiB is the default limit of the sandbox agent, and a few copies of it, about 48 MiB, fit in an isolate.                                                                                                                                                              |
| Every answer of the sandbox agent                         | Read chunk by chunk, `MAX_REPLY_BYTES` at most, 24 MiB, and exactly its `Content-Length`.                                                                                                                      | The agent is untrusted ([#9]). The cap holds the largest patch, which the agent sends as raw bytes, and the JSON of the largest read or job output in base64. Text that JSON escapes grows up to six times: such an answer can pass the cap, and fails its call. The `ByteStream` of `workers-rs` v0.9.0 ends an aborted body as if it were whole: the length check makes it an error. |
| The patch, to R2 under `context/`                         | Moved into the write, with no copy.                                                                                                                                                                            | The loop read it once from the sandbox, under the cap.                                                                                                                                                                                                                                                                                                                                 |
| The patch, to the secret scan                             | Read once from R2, and moved into the request.                                                                                                                                                                 | The scan reads the stored bytes, which the cap bounded at write.                                                                                                                                                                                                                                                                                                                       |
| The patch, from `context/` to `patches/` (`Publishing`)   | Streamed by the store from one key to the other (`ArtifactStore::copy`), through a `FixedLengthStream` of the size of the source.                                                                              | The Durable Object needs none of its bytes. R2 takes a stream of a known length only ([R2: Workers API]), and the fixed length fails a short body.                                                                                                                                                                                                                                     |
| The patch, to the pull request review gate                | A ranged read of `context_limit` bytes at most. A larger patch fails the call.                                                                                                                                 | The gate never reviews a cut patch, and the store sends no byte past the limit.                                                                                                                                                                                                                                                                                                        |
| The patch, to the GitHub commit                           | Read whole from `patches/`, under the cap. The push reads and writes one file at a time: 8 MiB per file and 1,000 files at most ([Git Flow](#git-flow)).                                                       | The commit holds every file of the patch. At its peak the push holds the patch, one old file, one new file and their base64 JSON: about 64 MiB, the largest of a run.                                                                                                                                                                                                                  |
| Tool outputs and hard gate logs                           | As [#22] decided: one large output at a time, a preview, and the rest read back by range ([Agent Context](#agent-context)).                                                                                    | The limits of the agent bound them, and the loop never reads a stored one whole again.                                                                                                                                                                                                                                                                                                 |

A cap that overflows fails its command, with the reason in the run context. The state machine retries the command, then
escalates the run once its retries run out ([Run Lifecycle](#6-run-lifecycle)). An overflow costs no model call.

**Bundle size.** A Worker may be 64 MiB uncompressed on both plans, and must start within 1 second. Cloudflare removed
the compressed limit on 2026-09-04: the gzip size is no longer a limit ([Workers: Worker size],
[Workers: size changelog]). A larger Wasm module takes longer to compile and to start, so each Worker has a budget far
below the limit, on the Wasm module that `worker-build` writes:

| Worker           | Wasm budget             | Measured on 2026-12-10 | Gzip, for reference |
| ---------------- | ----------------------- | ---------------------- | ------------------- |
| `krixis-worker`  | 3 MiB (3,145,728 bytes) | 1,958,893 bytes        | 701,485 bytes       |
| `krixis-ingress` | 1 MiB (1,048,576 bytes) | 366,338 bytes          | 147,556 bytes       |
| `krixis-website` | 1 MiB (1,048,576 bytes) | 355,060 bytes          | 168,786 bytes       |

- The budget catches a regression early: a regex engine or a YAML parser adds hundreds of KiB. It leaves room for the
  planned work, such as the provider adapters of [#50]: 1.6 times the current size for `krixis-worker`.
- [#86] added 159,295 bytes to `krixis-worker`, 56,346 bytes gzipped, against 1,799,598 bytes at release 0.5.0: the
  fallback decider, its transport and the loader of the compiled rubrics, which no code of the Worker called before.
- The ingress budget is lower: the ingress answers every webhook delivery, and its role is fixed ([ADR-0003]).
- `krixis-website` was measured on 2026-12-22. It embeds its font, 57,176 bytes, and its pages: its budget is the one of
  the ingress, as it calls no other service.
- `make wasm-size` builds each Worker with the `build.command` of its `wrangler.jsonc` (`worker-build` 0.9.0,
  `--release`). It measures `build/index_bg.wasm` and `build/index.js`, raw and gzip, and fails above the budget. The job
  `Worker Bundle Size` of the Rust CI workflow runs it and writes the table to its job summary. It runs no wrangler
  command and calls no Cloudflare API.
- A change to a budget changes this table, with its reason, and `hack/wasm-size.sh`.
- `worker-build` 0.9.0 downloads wasm-bindgen 0.2.130 and binaryen 133 from GitHub releases, and esbuild 0.28.2 from npm,
  and checks no checksum. Its pinned versions bound what it fetches.

**Dependencies.** No Wasm crate depends on a regex engine, a YAML parser or a full HTTP client:

- The globs of `krixis-policy` match with no regex, in bounded time ([Forbidden Paths](#forbidden-paths)), and the
  secret scan runs gitleaks in the sandbox ([#9]).
- The rubrics are JSON at run time ([Rubrics](#rubrics)).
- The Workers call out with the `fetch` of the runtime, never with hyper, reqwest or ureq.

`make wasm-deps` reads the normal and build dependencies of each Wasm crate with
`cargo tree --target wasm32-unknown-unknown`, and fails on any of them, or on `krixis-rubrics`. CI runs it after the Wasm
check. The heavier crates of the tree stay, each with its reason:

| Crate                                            | Pulled by                                         | Reason                                                                                                                                                                                                                |
| ------------------------------------------------ | ------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `url`, `idna` and the `icu` crates               | `worker`                                          | `workers-rs` v0.9.0 depends on `url` whatever its features.                                                                                                                                                           |
| `tokio`, without its default features            | `worker`                                          | A dependency of `workers-rs` v0.9.0 whatever its features. No runtime is built.                                                                                                                                       |
| `http`, `http-body`, `matchit` and `chrono`      | `worker`                                          | Dependencies of `workers-rs` v0.9.0 whatever its features: its HTTP types, its router and its dates. RustSec lists `chrono` as unmaintained ([RUSTSEC-2026-0543]), with no fix: it stays until `workers-rs` drops it. |
| `miniz_oxide`                                    | `krixis-orchestrator`                             | Inflates the data of a `GIT binary patch`, to apply the final patch in the control plane ([#7]). Pure Rust.                                                                                                           |
| `krixis-sandbox-agent`, without default features | `krixis-orchestrator` and `krixis-sandbox-client` | The wire protocol only. Its `server` feature, which pulls axum and the runtime of tokio, stays off.                                                                                                                   |

**Clock.** `std::time::SystemTime::now()` panics on `wasm32-unknown-unknown`: the standard library uses its unsupported
time module there ([Rust std `time/mod.rs`], [Rust std `time/unsupported.rs`]). `krixis-core` and `krixis-policy` take
time and identifiers as inputs, so that a replay of the same events gives the same result, and the native tests check
the code that runs in the Worker. The `clippy.toml` of each crate denies `SystemTime::now`, `SystemTime::elapsed`,
`Instant::now` and `Instant::elapsed` through `disallowed-methods`, and `make lint` fails on a use. Neither crate
depends on a random or a UUID crate: the Durable Object passes the identifiers in.

**Targets.** The workspace builds `wasm32-unknown-unknown` for the Worker crates and native for `krixis-sandbox-agent`,
`krixis-rubrics` and `krixis`. CI checks each target ([#6]): it runs `cargo check --target wasm32-unknown-unknown` on
the Wasm crates, then `make wasm-deps`, and builds the Workers in `make wasm-size`.

**Rubrics.** Compiled to JSON by a native tool, and checked by a test. See [Rubrics](#rubrics).

### Durable Object Limits

Decided by [ADR-0001] and [ADR-0002].

- An object has one alarm at a time. Alarms run at least once.
- An alarm handler has a 15-minute wall time limit, and 30 seconds of CPU by default, up to 5 minutes. Time spent
  waiting on I/O does not count as CPU time.
- In-memory state is lost on eviction, on a crash and on a code update.
- So each agent step fits in one alarm, and long sandbox commands run outside the handler.
- Under `wrangler dev`, the container of an object was removed about 10 seconds after the last response of the object,
  with no alarm set. A request within these 10 seconds reused it, with the same boot id. The next request after them
  started a new container, with a new boot id and an empty workspace ([#52]). A local run whose alarms are further
  apart may lose its workspace between them, and the boot id would show it: this was not checked with an alarm set.
  How long a deployed container outlives its last request was not checked either.

### Containers

Decided by [ADR-0002]. Proposed in [#6].

- The `workers-rs` `Container` has no `exec`. `krixis-sandbox-agent` provides it over HTTP.
- A container started with `enable_internet(false)` can only send the HTTP and HTTPS requests that an outbound
  intercept handles. `workers-rs` has no intercept API, and the Rust path to one is not confirmed ([ADR-0002]).
  [Sandbox Egress](#sandbox-egress) lists what it would need. Krixis registers none: the crates of a build come
  through the crate prefetch ([#51]).
- The image has no `ENTRYPOINT`: its `CMD` is the entrypoint of the start options. Under `wrangler dev`, the runtime
  gives that entrypoint to Docker as the command of the container, after the `ENTRYPOINT` of the image, so an image
  with one ran it twice, and the agent exited ([#52]). How a deployed container reads the entrypoint was not checked:
  Cloudflare documents it only as the "command and arguments to run in the container" ([Containers: start options]).
- The image sets `HOME` to `/home/sandbox` and `CARGO_HOME` to `/home/sandbox/.cargo`, and the jobs inherit both. Its
  `CMD` passes `--cargo-home /home/sandbox/.cargo` to the agent, which writes the `config.toml` of that Cargo home
  ([Sandbox Egress](#sandbox-egress)).
- The image holds Rust 1.100.1, the latest stable release on 2026-12-10, in `/usr/local/rust` ([#82]). It installs the
  components of the minimal profile of rustup for x86_64 Linux, `rustc`, `cargo` and `rust-std`, and two more:
  `rustfmt` and `clippy`, which the format and lint hard gates run through `cargo fmt` and `cargo clippy`. The minimal
  profile also lists `rust-mingw`, which only Windows hosts install ([Rust 1.100.1 manifest]).
- The Dockerfile fetches each component archive from `static.rust-lang.org`, and checks it against a SHA-256 that it
  pins: the one of the `.sha256` file next to the archive, which the manifest of the release gives too. A changed
  archive fails the build. Every component installs in the one
  prefix, so that `cargo-clippy` finds `clippy-driver` next to it, and the drivers find `librustc_driver` in `../lib`.
- The toolchain belongs to root, and the user `sandbox` can write none of it: code of a change cannot replace the
  `cargo` or the `rustc` that a later hard gate runs. The build of the image fails on an entry of `/usr/local/rust`
  that root does not own, or that its group or others can write. The official Rust images are no base for it: they
  run `chmod -R a+w` on their toolchain ([docker-rust Dockerfile]).
- The image installs no rustup. A `rust-toolchain.toml` of a repository selects nothing: every build uses 1.100.1,
  and no build tries to fetch another toolchain with internet access off. A repository that needs another release, a
  nightly feature or another target fails its build, with the error of rustc.
- `rustc` links through `cc`, as on the official Rust images: the image installs `gcc` and `libc6-dev` from Debian.
- `PATH` lists `/usr/local/rust/bin` first and `/home/sandbox/.cargo/bin` last. Cargo looks for an external
  subcommand, such as `cargo-clippy` or `cargo-fmt`, in the `bin` directory of its Cargo home before `PATH`, unless
  `PATH` lists that directory ([cargo `search_directories`]). The user `sandbox` can write there: with that directory
  last, a `cargo-clippy` that code of a change writes there does not replace the one of the toolchain.
- Code of a change still controls what a later `cargo` command runs: it runs as `sandbox`, which owns the Cargo home and
  the workspace, so it can write a `config.toml` there. An alias of that file replaces an external subcommand such as
  `clippy`, with a warning only ([cargo `expand_aliases`]), and `build.rustc-wrapper` names a program that cargo runs
  ([Cargo configuration]). It is the open point of [#9]: a process of the same user can forge the verdict of a gate.

**Under `wrangler dev`.** Checked in [#52], on 2026-12-09, with wrangler 4.170.0 and Docker 29.5.2 on an arm64 host.
The steps are in [how-to: sandbox container].

- `wrangler dev` builds the image with `docker build --platform linux/amd64`, and sends the Dockerfile on standard
  input. BuildKit then reads only the `.dockerignore` at the root of the build context. On an arm64 host, the image
  builds and runs under emulation.
- The sandbox container has no network namespace of its own. It shares the one of an egress sidecar,
  `cloudflare/proxy-everything`, which `wrangler dev` starts with it ([Containers: outbound traffic]).
- In that namespace, a TCP connection to any address opens: the sidecar accepts it. The smoke probe connected to
  `1.1.1.1:443`, so a TCP connection proves nothing about egress there.
- An HTTP request to `1.1.1.1:80` over such a connection got no answer: the connection closed without a byte back. A
  DNS lookup of `example.com` failed in the same namespace, from a separate container joined to it. An HTTP request to
  the same address, from the same image on the default bridge network of Docker, got an answer: the engine reaches the
  internet, and the request stops in the setup of the sandbox.
- For [#51]: under `wrangler dev`, a command in the sandbox already gets no answer from the internet, as Cloudflare
  documents for `enable_internet(false)` ([Containers: outbound traffic]). The crate prefetch of [#51] fills the crate
  directory with internet access still off: checked on 2026-12-09 ([Sandbox Egress](#sandbox-egress)). A container started with internet access was not compared: the sandbox never starts
  one, and the build of `krixis-sandbox-client` fails if it would. How the sidecar handles HTTPS (`--tls-intercept`)
  and an outbound intercept was not checked.
- The container runs as the user `sandbox`, with the capability `SYS_ADMIN` and the device `/dev/fuse`: `wrangler dev`
  adds both for FUSE, and warns about them ([Containers local development]).
- For [#82], on 2026-12-10, with the same versions: the toolchain job of the smoke probes found `cargo`, `rustc`,
  `cargo-fmt` and `cargo-clippy` in `/usr/local/rust/bin`, Rust 1.100.1, and `cc` of gcc 14.2.0. It found no entry of
  `/usr/local/rust` that root does not own or that others can write. A build of the image with no cache took 6 minutes
  1 second under emulation, 5 minutes 42 seconds of it the build of the agent, next to which the stages of the
  toolchain ran. The image grew from 208 MiB to 1,023 MiB once unpacked, 623 MiB of it the toolchain, and from 74 MB
  to 380 MB compressed ([how-to: sandbox container]).

**On a deployed container.** Not checked on Cloudflare: on 2026-12-10, the deployment of [#87] stopped before it
created anything, because the account was not on the Workers Paid plan ([how-to: deploy]). The instance type was chosen
from a measurement under Docker instead.

- `wrangler.jsonc` sets `instance_type` to `basic`: 1/4 vCPU, 1 GiB of memory and 4 GB of disk. The default, `lite`,
  has 1/16 vCPU, 256 MiB of memory and 2 GB of disk. The image size limit is the disk of the instance type
  ([Containers: limits], last updated on 2026-11-12, checked on 2026-12-10). `instance_type` applies to the default
  scheduling policy, which the sandbox keeps. A test of `krixis-worker` checks that `wrangler.jsonc` sets it, once.
- The measurement, on 2026-12-10: the image of the sandbox under Docker, emulated for `linux/amd64` on an arm64 host,
  built a library that depends on `serde` 1.0.228 and `serde_json` 1.0.145, offline, against vendored crates, then
  ran its test. With the memory of the container capped at 256 MiB, the kernel killed rustc, with 2 jobs and with 1, and
  the build failed. With 1 GiB, the build and the test passed, and the memory peaked at 729 MiB, page cache included.
  The times under emulation say nothing of a deployed container.
- The next types are `standard-1`, 1/2 vCPU and 4 GiB, and `standard-2`, 1 vCPU and 6 GiB ([Containers: limits]).
  `basic` is the smallest type that built the library; a repository with heavier crates may need one of them.
- Whether the image counts against the disk of a running container was not checked. The crates of a boot take up to 2
  GiB of that disk ([Sandbox Egress](#sandbox-egress)), and the seed up to 2 GiB once decompressed
  ([Git Flow](#git-flow)): at both caps they fill the 4 GB of `basic`.

### Sandbox Egress

Decided in [#51]: the crate prefetch, option 2 of the comparison below, which is the reason of the decision. Built in
[#51]. The Rust toolchain of the image came with [#82]: a build in the sandbox reads the crates of the prefetch, offline.

The sandbox starts with `enable_internet(false)` ([ADR-0002]). A build or a test of a Rust repository needs the crates
that its `Cargo.lock` lists. [#51] asks for a path that meets four criteria:

1. A build in the sandbox gets the crates it needs.
2. Nothing else leaves the container.
3. Every request that leaves the container is logged with its `run_id`.
4. The sandbox holds no credential ([ADR-0002], [#7]).

**The crate prefetch.** Between the seed and the baseline, the run's Durable Object reads the lockfile of the workspace.
It fetches each crate of crates.io that the lockfile lists from `static.crates.io`, and streams it to the sandbox agent.
The agent unpacks it in the crate directory, outside the workspace, and Cargo in the sandbox reads it from there,
offline. The container stays offline: its start options keep `enable_internet(false)`.

- **When.** The step runs after each seed, so only for a sandbox whose workspace starts empty: the Container. The host
  seeds the workspace of a local run, and Cargo there uses the network of the host ([Local Mode](#local-mode)).
- **The lockfile.** The loop reads `Cargo.lock` at the root of the workspace, through the sandbox agent. A Cargo
  workspace in a subdirectory, or a second lockfile, gets no prefetch. No lockfile: the step does nothing, and a build
  that needs a crate fails offline, with the error of Cargo in its log. The reply of the agent is untrusted ([#9]): a
  forged lockfile can only fetch public crates, under the caps.
- **The parser.** `krixis_orchestrator::lockfile` reads what Cargo writes in the lockfile versions 3 and 4: the comments
  of the header, `version`, the `[[package]]` tables with their `name`, `version`, `source`, `checksum` and
  `dependencies`, and the `[[patch.unused]]` tables, which list the patches that no package uses. It refuses any other
  version, line or key, a backslash and a carriage return. An error names the line, never its text. No TOML crate enters
  a Wasm crate.
- **The sources.** A package with no `source` is a member of the workspace or a path dependency: nothing to fetch. A
  package of crates.io needs a checksum of 64 lowercase hexadecimal digits, and a name and a version that the agent
  accepts. A Git source, another registry or any other source fails the command, with the source in the reason, without
  its user name and password, and cut to 200 characters.
- **The fetch.** For each crate of crates.io, those of other targets too, the `CrateRegistry` port sends one `GET` to
  `https://static.crates.io/crates/<name>/<version>/download` with the `fetch` of the runtime. It is the URL that Cargo
  builds from the `dl` of the index ([Cargo: registry index]). The request carries no header and no credential, and
  follows no redirect: any status but `200` fails the crate. The loop hashes each chunk with SHA-256 while it streams
  it to the agent, so it holds one chunk of one crate at a time. A crate whose hash differs from the checksum of the
  lockfile fails at the end of its body: the loop cuts the request to the agent instead of ending it, and the agent,
  which checks the checksum too, unpacks nothing.
- **The agent.** `POST /v1/crates?name=<name>&version=<version>&checksum=<checksum>` takes the `.crate` file. The agent
  hashes the body again, and answers `422 checksum_mismatch` on a mismatch. It unpacks the crate in its state directory
  with the checks of the seed ([Git Flow](#git-flow)): one top-level directory, `<name>-<version>`, regular files and
  directories only, no absolute path, no `..`, no `.git` and no setuid bit. A crate with no file, or with its own
  `.cargo-checksum.json`, is refused. The agent writes `.cargo-checksum.json`, `{"files":{},"package":"<checksum>"}`,
  then renames the crate into the crate directory, `/var/lib/krixis-sandbox/crates/<name>-<version>`.
- **Cargo.** Before the first crate, the agent writes `$CARGO_HOME/config.toml`: the source replacement of `crates-io`
  by the directory source `krixis-crates`, and `net.offline = true`. It refuses a `config.toml` with other content. It
  writes one only when it starts with `--cargo-home`: the image passes `/home/sandbox/.cargo`, and sets `HOME` and
  `CARGO_HOME` for the jobs. The agent of a local run has no crate directory, so it never writes the Cargo configuration
  of a machine. A `.cargo/config.toml` of the repository wins over this one ([Cargo configuration]).
- **Retries.** A failed prefetch fails its command, and the state machine retries it ([Run Lifecycle](#6-run-lifecycle)).
  The retry seeds the same commit again, which the agent answers as a retry, then reads the crates that the crate
  directory holds, `GET /v1/crates`, and fetches only the others. A lockfile whose crates need more attempts than the
  retries of a command escalates the run. Each answer of the agent must carry the boot id of the seed: a restarted
  container fails the command.
- **Time and subrequests.** No crate starts once the wake has run `max_wake_ms`, the bound that keeps a wake within the
  15 minutes of an alarm ([Durable Object Limits](#durable-object-limits)): the command fails, and its retry goes on.
  Each crate costs two subrequests, its download and its request to the agent, and a prefetch costs two more, the
  lockfile and the list of the crates held. With 2,000 crates, that is 4,002, under the 10,000 of a call ([ADR-0002]).
  The client of the container is kept for the wake, so a crate starts no container.
- **Logs.** The loop reports each download, and the run's Durable Object logs one JSON line for it, never a byte of the
  body ([Observability](#observability)):
  `{"krixis":"crate_fetch","run":"<run_id>","host":"static.crates.io","crate":"<name>","version":"<version>","outcome":"<outcome>","status":null,"bytes":<size>}`.
  The outcome is `installed`, `http_status` with its `status`, `unreachable`, `cut`, `crate_too_large`,
  `crates_too_large`, `checksum_mismatch` or `refused_by_the_sandbox`.

Each cap fails the command on overflow, as [#21] rules: no crate is ever cut. The caps of the loop are in
`sandbox.prefetch`, in the settings of the loop. The lockfile of Krixis, on 2026-12-09, lists 210 crates of crates.io: 22 MB of `.crate` files,
the largest 3 MB.

| Cap                            | Default                    | Checked by | Reason                                                                                                       |
| ------------------------------ | -------------------------- | ---------- | ------------------------------------------------------------------------------------------------------------ |
| `lockfile_max_bytes`           | 4 MiB                      | The loop   | The lockfile is read whole, to parse it.                                                                     |
| `crate_max_bytes`              | 16 MiB                     | The loop   | Above the 10MB that the Cargo book gives as the limit of a `.crate` file on crates.io ([Cargo: publishing]). |
| `crates_max_bytes`             | 256 MiB per attempt        | The loop   | A retry skips the crates held, and counts again from zero.                                                   |
| `max_crates`                   | 2,000                      | The loop   | Bounds the subrequests of a prefetch.                                                                        |
| The `.crate` file              | 64 MiB                     | The agent  | The agent is the last check, whatever the settings of the loop.                                              |
| One crate, unpacked            | 256 MiB and 50,000 entries | The agent  | A decompression bomb stops at the cap, as in the seed.                                                       |
| The crates of a boot, unpacked | 2 GiB                      | The agent  | The disk of the container.                                                                                   |

**Checked.** Native tests cover the parser, the step through the ports (a checksum mismatch, each cap, a retry, the end
of the wake), the endpoint of the agent (a bad checksum, unsafe paths in the archive), and a `cargo build --offline
--locked` on the host against a directory source that the code of the agent wrote. No test reaches the network: the
crates are small fixtures built by the tests.

Under `wrangler dev`, on 2026-12-09, the smoke probes ran the step on a fixed lockfile that lists `itoa` 1.0.19
([how-to: sandbox container]):

- The Worker fetched the 16,014 bytes of the crate from `static.crates.io`, and streamed them to the container.
- The agent unpacked the crate in `/var/lib/krixis-sandbox/crates/itoa-1.0.19`, with its `.cargo-checksum.json`, and
  wrote `/home/sandbox/.cargo/config.toml`. A job read both.
- The Worker logged one `crate_fetch` line, with the run, the host, the crate, the version, `installed` and the size.
- A second call on the same boot skipped the crate held, and fetched nothing. A call on a new container fetched it again.
- The HTTP probe that followed still got no answer: the container stayed offline.
- It was the first request body streamed to a container. The seed streams its tarball through the same transport.

On 2026-12-10, with the toolchain of [#82], the smoke probes built a Rust library against that crate
([how-to: sandbox container]):

- The probes wrote a library at the root of the workspace, `krixis-smoke`, with one test, a dependency on `itoa`
  1.0.19, and the lockfile that Cargo 1.100.1 writes for it, before the prefetch and the baseline.
- `cargo build --offline --locked` compiled `itoa` 1.0.19 from the crate directory, then the library.
  `cargo test --offline --locked` ran its test. `cargo fmt --all -- --check` and
  `cargo clippy --offline --locked -- -D warnings` exited with `0` too: rustfmt and Clippy run, for the format and lint
  hard gates, whose argv comes from the gate file of the repository or from the settings ([#88]).
- On a new container, the whole route answered in 9.7 seconds under emulation, and in 4.5 seconds on the same
  container, which rebuilt only the library.
- The HTTP probe that followed the build got no answer: the container stayed offline, and the patch held no file of
  `target/`, which the `.gitignore` of the library leaves out.

On a deployed container, the prefetch, a build and the egress were not checked: on 2026-12-10, the deployment of [#87]
stopped before it created anything, because the account was not on the Workers Paid plan ([how-to: deploy]). The dev
routes are off once deployed, so the check goes through a run: an egress test of the test repository, the same request
as `probe-http`, runs in the sandbox through the `tests` hard gate, and the run's Durable Object logs its `crate_fetch`
lines.

**Follow-ups.** No issue tracks them yet.

- Git dependencies. The Worker could fetch the tarball of the locked commit, but the lockfile holds no checksum for
  them.

**The comparison.** The rest of this section is the comparison of [#51], kept as it led to the decision.

**What was checked.** On 2026-12-09, from local copies only, with no call to GitHub or Cloudflare:

- `workers-rs` v0.9.0, from the crates in the local Cargo registry. `worker-sys` binds six members of the container:
  `running`, `start`, `monitor`, `destroy`, `signal` and `getTcpPort` ([workers-rs `container.rs`]). `Container`
  implements `AsRef<JsValue>`, and `State::as_raw` returns the JavaScript state of the Durable Object
  ([workers-rs `durable.rs`]). So a crate can bind other methods with `wasm-bindgen`, with no `unsafe`. `Context::props`
  reads the props of a call.
- `worker-build` 0.9.0 writes a JavaScript shim whose default export extends `WorkerEntrypoint`. It also exports each
  `wasm-bindgen` class, and links only Durable Object classes to their JavaScript base class. Rust code alone exports
  no named `WorkerEntrypoint`.
- workerd 1.20261129.1, the runtime of wrangler 4.170.0, read from the type information of its package. Its container
  has `interceptOutboundHttp(addr, binding)`, `interceptOutboundHttps(addr, binding)`,
  `interceptAllOutboundHttp(binding)` and `interceptOutboundTcp(addr, binding)`. The flag `enable_ctx_exports`, behind
  `ctx.exports`, is on from the compatibility date 2025-11-17, before the 2026-11-29 of `krixis-worker`. The binary
  holds the path `cloudflare/certs/cloudflare-containers-ca.crt` and the sidecar option `--tls-intercept`. miniflare
  5.20261129.0-beta pins the sidecar `cloudflare/proxy-everything:3cb1195`, which "intercepts outbound traffic from
  containers and routes it through workerd".
- Cargo 1.100.1 and its book:
  - The `checksum` of a crates.io package in `Cargo.lock` is the SHA-256 of its `.crate` file. The `.crate` of `itoa`
    1.0.19 hashed to the checksum in the `Cargo.lock` of Krixis.
  - The index of crates.io sets `dl` to `https://static.crates.io/crates`, with no marker, so Cargo downloads
    `https://static.crates.io/crates/<name>/<version>/download` ([Cargo: registry index]). That URL answered `200`, with
    a `Content-Length` and no redirect, and its body hashed to the same checksum.
  - A directory source written by hand built offline with `--locked`: each crate unpacked in its own directory, next to
    a `.cargo-checksum.json` of `{"files":{},"package":"<checksum>"}`. With another `package` value, Cargo refused:
    "checksum for `itoa v1.0.19` changed between lock files".
  - Cargo needs every package of `Cargo.lock` in the directory source, those of other targets too. A dependency under
    `cfg(target_os = "none")` that was missing failed the build: "no matching package named `ryu` found".
  - The book says that `.cargo-checksum.json` "is not a security mechanism" ([Cargo: source replacement]). The check
    that counts is the one against `Cargo.lock`.
  - Cargo accepts a registry at a `sparse+http://` URL: it tried to connect.

**What every option shares.**

- `**/Cargo.lock` is a forbidden path ([Forbidden Paths](#forbidden-paths)), so no patch changes it. The `Cargo.lock` of
  the base commit, the lockfile below, holds every crate that a run may build with.
- A repository with no lockfile gets one from its first build. The patch follows `.gitignore` ([#6]): a lockfile that is
  not ignored enters the patch, and the final diff gate denies it.
- The image had no Rust toolchain when the options were compared ([Command Allowlist](#command-allowlist)), and no
  option builds in the sandbox before the image holds `cargo`. [#82] added it, which made the image larger and its
  build under emulation longer ([Containers](#containers), [how-to: sandbox container]).
- A `.cargo/config.toml` of the repository wins over the one of `$CARGO_HOME` ([Cargo configuration]). It can break a
  build. Under options 2 and 4, it opens no egress.
- A path dependency inside the repository comes with the tarball. One outside it fails the build.
- Local mode runs commands on the host, with its network ([Local Mode](#local-mode)).

**Option 1: outbound intercept.** The run's Durable Object registers an intercept on its container, for
`index.crates.io` and `static.crates.io`, or for all HTTP. Cargo in the sandbox fetches as it does on a laptop, and the
Worker answers each request.

- Rust needs a `wasm-bindgen` binding of `interceptOutboundHttps` or `interceptAllOutboundHttp`, and a `binding` that
  reaches Rust code with the `run_id`. A candidate, not checked: `ctx.exports.default`, read through `State::as_raw` and
  called with `{ props: { run_id } }`. Each request would then reach the `fetch` handler of the Worker, which reads the
  `run_id` with `Context::props`. A named `WorkerEntrypoint` would need a JavaScript module around the shim.
- HTTPS needs the container to trust the Containers CA at `/etc/cloudflare/certs/cloudflare-containers-ca.crt`
  ([ADR-0002]). Cargo reads it from `http.cainfo` ([Cargo configuration]). Plain HTTP avoids the CA: a `sparse+http://`
  registry on a made-up host, whose index points `dl` at the same host. The name must then resolve in the container,
  and a DNS lookup failed there under `wrangler dev` ([#52]).
- Criteria. (1) Yes. (2) Only if the Worker refuses every path that is not a crate of the lockfile. Cargo runs in the
  commands of the Coder and in the hard gates, next to code of the change: build scripts, procedural macros and tests.
  That code can put data in the path of a request to an allowed host. With that allowlist, the Worker parses the
  lockfile, as option 2 does. (3) Yes, in the handler. (4) Yes: crates.io needs no credential.
- Memory: each response streams through the Worker. Bundle: the binding and the handler, a few KiB. Code: the binding,
  the handler and its allowlist, the CA or the plain HTTP registry in the image, and an intercept registered again at
  each start of the container.
- Under `wrangler dev`: the runtime of wrangler 4.170.0 has the methods and the sidecar. Not checked: whether it accepts
  the binding above, whether HTTPS passes with `--tls-intercept`, whether a host name resolves, and whether an
  intercept outlives an eviction of the Durable Object.
- No lockfile: Cargo resolves against the live index and fetches the newest versions, if the allowlist lets it. Git
  dependencies: Cargo fetches them from their host, often github.com. An intercept for that host lets code of the
  change reach any repository there, unless the allowlist checks the URL and the commit of the lockfile.

**Option 2: crate prefetch.** After the seed, before the baseline, the control plane reads the lockfile and fetches each
crate from `static.crates.io`, with the `fetch` of the runtime. It hashes each crate while it streams it to the sandbox
agent, and fails the crate when its SHA-256 differs from the lockfile. The agent checks the checksum again, unpacks the
crate outside the workspace with the checks of the seed ([Git Flow](#git-flow)), and writes its `.cargo-checksum.json`.
It writes the source replacement and `net.offline` in `$CARGO_HOME/config.toml`. The container stays offline.

- The lockfile is read through the sandbox agent, from the workspace it just seeded, before any command runs. The reply
  of the agent is untrusted ([#9]): a forged list can only fetch public crates, under the caps. A parser written for the
  lockfile reads `name`, `version`, `source` and `checksum` from each `[[package]]` of versions 3 and 4. It also reads
  the `dependencies` of a package and the `[[patch.unused]]` tables, which Cargo writes too. It refuses any other
  version, and any line it does not recognize. No TOML crate enters a Wasm crate.
- Criteria. (1) Yes: every package from crates.io, those of other targets too. Cargo checks each one against the
  lockfile again. (2) Yes: the container sends nothing out, and its egress stays as [#52] found it. (3) The container
  sends no request to log. The Worker logs each of its own requests: the `run_id`, the host, the crate, the version,
  the outcome and the size, never a body ([Observability](#observability)). (4) Yes.
- Memory: one chunk of one crate in flight, and the state of SHA-256: `sha2` is already a dependency of
  `krixis-orchestrator`. New caps on the bytes of a crate, the bytes of all crates and the number of crates fail the
  command on overflow, as [#21] rules ([Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker)). One fetch and one
  request to the container per crate, and two requests to the container per prefetch, under the 10,000 subrequests of
  a call ([ADR-0002]). A prefetch longer than a wake fails its command, and the retry skips the crates that the agent
  already holds.
- Bundle: 65,556 bytes of Wasm in `krixis-worker`, measured on 2026-12-09: the parser, the step, the port and the smoke
  probe of the prefetch. Code: the parser, a port that fetches a crate, an endpoint of the agent
  that reuses the extraction of the seed, and a native test that builds offline against what the agent wrote. The
  image passes `--cargo-home` to the agent, and sets `CARGO_HOME` for the jobs.
- Under `wrangler dev`: the whole path, from the fetch to the crate directory in the container, then the HTTP probe,
  which must still get no answer. A build needs the toolchain above: [#82] checked one.
- No lockfile: nothing to fetch, and the step does nothing. A build that needs a crate fails offline, with the error of
  Cargo in its log. Git sources, other registries and any other source: the step fails the command, with the source
  in the reason. Git dependencies are a follow-up: the Worker could fetch the tarball of the locked commit, but the
  lockfile holds no checksum for them.

**Option 3: registry mirror.** A copy of crates.io, in R2 or in a registry service of its own. It is a source, not a
path: a container with no internet reaches it through an intercept, which is option 1, or the Worker reads it for the
container, which is option 2. Under option 2, an R2 cache of crates keyed by checksum would cut the requests to
crates.io and outlive an outage of it. It adds a store, its retention and its caps. A registry service adds a server to
run, and maybe a credential, which only the Worker would hold.

**Option 4: vendored dependencies.** The repository commits the output of `cargo vendor`, and the `.cargo/config.toml`
that points to it. The tarball carries the crates ([Git Flow](#git-flow)). It is the workaround of the [roadmap] today.

- Criteria. (1) Yes, with no fetch. (2) Yes. (3) Nothing leaves to log. (4) Yes.
- Memory, bundle and code: none in Krixis.
- Costs: the work moves to each managed repository, where each dependency update is a large commit. `cargo vendor`
  takes the crates of every target. The caps of the seed apply: 256 MiB of tarball, 2 GiB unpacked and 200,000
  entries. A patch can change a vendored crate: `vendor/` is not a forbidden path.
- Under `wrangler dev`: the path of the seed, and a toolchain for the build.
- No lockfile: `cargo vendor` writes one, and the repository commits it. Git dependencies: `cargo vendor` vendors them.
- A snapshot of a container with a filled Cargo home ([Container snapshots]) is no shortcut: `workers-rs` v0.9.0 binds
  no snapshot method, and the sandbox keeps the default scheduling policy, which takes no snapshot
  ([Audit Trail and Retention](#audit-trail-and-retention)).

| Point                        | 1. Outbound intercept                  | 2. Crate prefetch                                  | 3. Registry mirror                     | 4. Vendored dependencies      |
| ---------------------------- | -------------------------------------- | -------------------------------------------------- | -------------------------------------- | ----------------------------- |
| Crates fetched               | By Cargo, through the Worker           | By the Worker, before any command                  | From the mirror, through option 1 or 2 | None: they are in the tarball |
| Nothing else leaves          | Only with a lockfile allowlist         | Yes: the container stays offline                   | As option 1 or 2                       | Yes                           |
| Logged with its `run_id`     | Each request, in the handler           | Each fetch of the Worker. The container sends none | As option 1 or 2                       | Nothing leaves                |
| No credential in the sandbox | Yes                                    | Yes                                                | Yes, if the Worker holds the mirror's  | Yes                           |
| Memory                       | Streamed                               | One chunk in flight, under new caps                | As option 1 or 2                       | None                          |
| Bundle                       | A few KiB                              | 64 KiB, no TOML crate                              | As option 1 or 2                       | None                          |
| Not checked yet              | The binding, HTTPS or DNS, an eviction | A deployed container: [#82] checked a build        | A store or a server to run             | Nothing                       |
| No lockfile                  | The live index, the newest versions    | Nothing fetched                                    | As option 1 or 2                       | The repository commits one    |
| Git dependencies             | An intercept for their host            | Refused, a follow-up                               | As option 1 or 2                       | Vendored                      |

**Why option 2, the crate prefetch.**

- The container stays offline, so criterion 2 holds by construction, not by an allowlist that runs next to code of the
  change.
- The forbidden lockfile already fixes the set of crates of a run, and the prefetch fetches exactly that set.
- Every step uses an API that `workers-rs` v0.9.0 has, and `wrangler dev` can check the whole path.
- A repository that vendors its crates still builds: its own `.cargo/config.toml` wins over the crate directory.
- Option 1 stays open for a later harness ([ADR-0002]), once its binding and its HTTPS are checked.

### Agent Context

Decided in [#22]. The conversation of an agent is sent whole with each of its model calls, and stored with the run state
after each step ([ADR-0002], [#60]). So a long tool output costs its tokens again on every later call of the agent, and
grows the storage of the run's Durable Object. The loop keeps long outputs in R2, and the conversation keeps a preview.

**The size threshold.** A tool output whose text is above `output_limit`, 16 KiB by default, is stored under
`runs/<run_id>/context/output-<command>.txt` ([R2 Layout](#r2-layout)).

- 16 KiB, about 4,000 tokens, holds a source file of a few hundred lines, or the output of a short command, whole: the
  common reads need no second call.
- Every tool output of the sandbox is checked: `run_command`, `read_file`, `show_diff` and `write_file`. The result of
  `retrieve_context` never is.
- What is stored is what the control plane received. The sandbox agent keeps the first 64 KiB of each stream of a
  command by default, 4 MiB at most; the first 1 MiB of a file by default; and refuses a patch above 16 MiB by default
  ([#6]). A stream or a file that the agent cut keeps its note in the stored text.

**The preview.** The conversation holds the first and the last bytes of a stored output, `preview_limit` in all: 4 KiB
by default, a quarter of the threshold.

- The start of an output says what ran and how it ended. Its end usually holds the error: a compiler, a test runner and
  `git` print their summary last.
- A marker between them says what was cut, and names the id of the whole output:
  ``[krixis: <cut> of <size> bytes cut from this output. The whole output is stored as `context/output-<command>.txt`: read it with retrieve_context]``.
- The preview shrinks when its marker would take it above the threshold, so the conversation always keeps the marker
  whole.

**The reference.** The id that the model reads is the key of the output relative to `runs/<run_id>/`:
`context/output-<command>.txt` for a tool output, `logs/<command>-<gate>.log` for a hard gate log.

- `<command>` is the `CommandId` of the command that ran the tool call or the gate. A retry keeps it, so a crash replay
  writes the same key. A key is written once: a replay finds it written, and skips the write. The tool call id is not
  used: the model writes it.
- A replay finds the same job by its id, or reads the same workspace again, so the stored bytes are its own. When the
  container restarted between the two attempts, the retry runs on a new workspace: the key keeps the output of the first
  attempt, and the preview is the one of the retry.
- `retrieve_context` takes an id only in this exact form: 64 bytes at most, `<command>` a decimal number from 1, `<gate>`
  one of `format`, `lint` and `tests`. Any other id is refused, and its error never quotes it.
- The loop builds the key from the parsed id and the run of the call. So a call reads only the context of its own run,
  and never a path that the model wrote.

**`retrieve_context`.** Every agent has it: the Architect, the Coder and the Critic each read outputs that the loop
stored. It reads R2, never the sandbox, and costs nothing.

- Its input is `id`, `offset` in bytes, 0 by default, and `length` in bytes, 1 at least. Without `length`, it reads the
  most that one call may.
- The id and the range are checked three times: when the reply is read, so that the model gets an error it can act on;
  by the policy checks of the run, which deny a call that the first check would refuse; and when the call runs.
- One call reads the size threshold at most, whatever `length` asks. So its result fits in the conversation whole, and
  is never stored again.
- The loop reads only the range from R2: a `head` for the size, then a ranged `get`. It never reads a stored output
  whole again.
- The range is snapped to whole UTF-8 characters. Its result starts with a header:
  ``[krixis: bytes <start> to <end> of the <size> bytes of `<id>`. Read on from offset <end>.]``, or
  `This is the end of the output.` at the end.
- An id that names nothing in the run, or an offset at or past the end, is a failed tool call that the model reads. A
  read that R2 fails is a failed command, and the retry rule of the state machine applies
  ([Run Lifecycle](#6-run-lifecycle)).

**Hard gate logs.** The whole log of a hard gate that fails is stored under `runs/<run_id>/logs/<command>-<gate>.log`,
whatever its size. The Coder gets its first errors.

- An error is a line that holds one of the words `error`, `failed`, `fail` or `panicked`, whole and without case, and
  the lines that follow it up to the next blank line: 20 lines at most. 20 lines hold a compiler error with its snippet
  and its notes, or a panic with its assertion.
- The Coder gets the first line of the log, which says how the command ended, then the first 10 errors. The first errors
  cause most of the others: a compiler reports errors that follow from an earlier one, and a fix of the first ones
  changes the rest. 10 errors fit in a few kilobytes, and the whole log is one `retrieve_context` call away.
- The errors fit in the smaller of `output_limit` and `context_limit`, less 512 bytes for the header of the finding. A
  first error that is longer alone is cut.
- A log that names no error, such as the diff of `cargo fmt --check`, gives its start and its end instead.
- The finding names the whole log first, then counts the errors:
  ``The Format hard gate failed. Its whole log, <size> bytes, is stored as `logs/<command>-format.log`: read it with retrieve_context. The first 10 of its 15 errors follow.``

**A store that fails.** R2 can refuse a write. The output is never lost silently.

- The model reads the preview, with a marker that says that the whole output could not be stored and that
  `retrieve_context` cannot read the rest. A hard gate finding says that its whole log could not be stored, and still
  gives the first errors.
- The loop reports the key, the size and the error, and the run's Durable Object logs the alert
  `krixis.context.unstored` as one JSON line with them ([Alerts](#alerts)).
- The run goes on. The preview holds what the model needs most, and a fault of R2 should not spend the retries of the
  command or escalate the run.

**Memory.** An isolate has 128 MB, and several Durable Objects can share it ([ADR-0002]). The loop holds one large output
at a time: it builds the preview from a borrow, then moves the text into the body of the write. The streams of a job move
into its text with no copy, and `retrieve_context` reads one range. The patch of an iteration is bounded, not streamed
([Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker)).

**Logs.** No log line holds a stored byte. A log line names the key, the size and the error of the store
([Observability](#observability)).

**Local mode.** `krixis run --local` stores and reads the same keys under its output directory
([Local Mode](#local-mode)).

### Local Mode

Proposed and built in [#23]. The command is described in the [command-line reference](reference/cli.md).

- The loop of `krixis-orchestrator` is the loop of the run's Durable Object ([#60]). Its ports cover storage
  (`RunStore`, `ArtifactStore`), sandbox (`Sandbox`), decider (`Decider`), LLM (`ModelClient`) and clock (`Clock`). The
  local runner brings its own implementation of each, and changes nothing in the loop.
- The runner lives in the `krixis` crate, as a library and the binary, native only: the [Workspace](#workspace) table
  already gives it the local runner. The library lets the integration tests, and the evaluation harness
  ([#34](https://github.com/mechanema/krixis/issues/34)), drive a run without the binary.
- Local implementations:
  - Files instead of R2 and D1, under the output directory: the artifacts under `runs/<run_id>/` and the audit trail
    under `audit/<run_id>/`, in the [R2 Layout](#r2-layout), each key written once, with the same chain; the run index as `index/<run_id>.json`, the row of D1 with the same
    rule on the revision ([Run Index](#run-index)); and the storage of the
    run's Durable Object as `state/<run_id>.json`, one JSON file that each commit replaces, by a rename.
  - A local process: `krixis-sandbox-agent` runs inside the `krixis` process, on a temporary copy of the repository.
    `krixis-sandbox-client` calls its router through a transport with no socket, so nothing listens on the machine.
    It gives no isolation: the commands that the policy checks allow run on the host, as the user, with its files and
    its network, since the command allowlist checks no path in the arguments and allows `cargo build`, `test` and
    `run`. `--sandbox host` is required, the command warns before each run, and the reference says so. A Docker container of the sandbox image is
    not built: its agent must be reachable while the container has no network, as `enable_internet(false)` does on
    Cloudflare.
  - The mock decider, which answers each question as the question expects, at a confidence of 0.95.
  - Recorded Anthropic Messages responses, a JSON array that `ReplayClient` serves in the order of the model calls
    ([#33]).
- The workspace comes from a directory given on the command line, `--repo`, never from `intent.json`, which stays the
  production contract. The copy leaves out each entry named `.git`, as a tarball does ([#7]), and refuses symbolic links
  and special files. The loop records the baseline through the sandbox agent before the first sandbox call, as on
  Cloudflare.
- The limits of the run, its requester and the settings of the loop come from a local configuration file, which holds
  the `RunConfig` of `krixis-core` and the `Settings` of `krixis-orchestrator` unchanged.
- `krixis run --local <intent.json>` runs from triage to the patch. It stops when the run enters `HardGates`: the patch
  of the iteration is stored under `context/`, and the final diff gate has read it. No hard gate runs, so no toolchain
  and no gitleaks are needed. `patches/` stays empty: only `Publishing` writes there, after every gate.
- The secret scan stays as strict as [Secret Scan](#secret-scan) makes it: the local agent keeps the scanner, its
  configuration, their fixed paths and the check that root owns them. On a machine that does not install them that way,
  a scan gives no verdict and the gate fails closed.
- No gate file: the runner reads nothing from GitHub, so the hard gate commands are those of its settings
  ([Gate File](#gate-file), [#88]).
- No GitHub write. The local configuration must set `github_writes` to `false`: the state machine then sends no
  `WriteGitHub`, and the GitHub port of the runner, `NoGitHub`, would fail one before any request. The runner reads no
  credential and makes no network call; the
  commands of the agents run with the network of the host, as above.
- Integration tests run this pipeline in CI without network access, under `cargo test --workspace`: a fixture repository
  with no dependency, recorded responses, the mock decider and the agent in process. They need `git`, not Docker or
  gitleaks, and check that a denied tool call never reaches the sandbox. One case of the reference set of the
  evaluation harness runs `cargo build --offline` on the host, with the `cargo` of the `PATH` ([#34]).
- The evaluation harness ([#34]): `krixis replay --local <set>` runs each case of a reference set through the library,
  as the integration tests do, and writes a report ([command-line reference](reference/cli.md#krixis-replay---local)).
  It measures what a local run reaches: the policy checks of the tool calls and the final diff gate, on the attempt of
  each seeded bad patch and on the fix of each reference case, the layer that stopped each seeded bad patch, and the
  operational metrics of each run. It reports the rest as not measured, with its reason, never as 0: the hard gates
  after the final diff gate, the decision gates that the mock decider answers, the shares and the cost per pull
  request. It adds no live model client: local mode reads no credential.
- Native builds ([#23]): `krixis-decider` builds natively as it is. `krixis-sandbox-client` builds natively too, but its
  `container` module pulls the `worker` crate: it is behind a `container` feature, on by default, that the local runner
  turns off. The Wasm builds do not change.

## 12. Roadmap and Evaluation

The roadmap lives in [`docs/roadmap.md`][roadmap] ([#24]). It orders the work in phases, and each phase ends with
something that runs end to end. The first phase is a walking skeleton. A security phase and an evaluation harness follow.
The roadmap also states the MVP scope and what the evaluation harness measures.

The first slice of the evaluation harness is built in [#34]: `krixis replay --local` replays a reference set from a
local directory, in local mode ([Local Mode](#local-mode)). Its test set, in `crates/krixis/tests/fixtures/reference-set`,
holds one reference issue written for the tests and seeded bad patches. Where the reference set lives and who labels
its expected verdicts are open ([Undecided Issues](#undecided-issues)).

## 13. Open Questions

[ADR-0002] decided [#5], so the open questions start with its follow-ups.

### Follow-Ups of Accepted ADRs

These questions do not change the decisions. The issues named in each one answer them.

From [ADR-0002]:

1. If a hybrid design comes back: how a Rust Worker registers an outbound intercept. `workers-rs` has no API for it
   ([#51]). [#51] needs none: it chose the crate prefetch ([Sandbox Egress](#sandbox-egress)).
2. Which LLM provider, and whether calls go through AI Gateway or straight to the provider. Decided in [#33]: AI
   Gateway, to the Anthropic Messages API, with a stored key. See [Agents and LLM Access](#agents-and-llm-access).
3. Where the loop reads the usage of each model call. Decided in [#33]: from the `usage` field of each response, not
   from the gateway analytics. [Limits](#limits) proposes when the run checks and charges its budget, and a price table
   that turns usage into cost.
4. How `krixis-sandbox-agent` runs a long command. Answered by [#49]: the Durable Object starts a job, then polls its
   status, so that each step fits in one alarm.
5. Where the conversation lives between steps. Decided in [#60]: in the SQLite storage of the Durable Object, with the
   state. Decided in [#22]: a tool output above the size threshold lives in R2, and the conversation keeps its preview
   ([Agent Context](#agent-context)).
6. Which existing harness, if any, would justify reopening the decision.
7. How the sandbox fetches dependencies while `enable_internet(false)` is on. Decided in [#51]: the crate prefetch, for
   the crates of crates.io ([Sandbox Egress](#sandbox-egress)). The Rust toolchain of the image came with [#82]. Git
   dependencies are a follow-up.
8. Which crate holds the agent loop. Decided in [#33]: `krixis-agent`, which builds for Wasm and native, so the local
   mode reuses it ([#23]). The loop of the run's Durable Object, which drives `krixis-agent` and the run state machine,
   is in `krixis-orchestrator` ([#60]).

From [ADR-0003]:

1. Which `role_name` strings GitHub returns for Triage, Write and Maintain, and for collaborators on a repository owned
   by a personal account. If they are not stable, read the `user.permissions` flags instead.
2. Whether removing `krixis/run` cancels the run. [Removing the Label](#removing-the-label) proposes that it does,
   for the maintainer to confirm ([#16], [#19]).
3. How the command-line tool authenticates. This needs its own ADR.

### Undecided Issues

Every issue below is open. Its proposal is described in the sections above, and is not decided yet.

| Issue | Open points                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | Section                                                           |
| ----- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| [#7]  | Settled in [Git Flow](#git-flow): the tarball reaches the sandbox through the sandbox agent, streamed by the control plane under caps, not through R2; the patch is the output of `git diff --binary --full-index --no-renames`, stored as is, and the commit applies it in the control plane. To confirm on the first call to GitHub: whether a fork resolves a commit that only its upstream holds (the client syncs it when it does not); whether a non-recursive tree gives the `size` of a blob, optional in the schema (without it, each modified file fails the push); whether GitHub signs a commit of an App; what the `Location` of a tarball holds. Open: a base other than the default branch; the author `Krixis <noreply@krixis.invalid>`; files above 8 MiB; `export-ignore`, `export-subst`; a streamed body to a deployed container: the crate prefetch streamed one to a container under `wrangler dev` ([#51]).                                                  | [Git Flow](#git-flow)                                             |
| [#9]  | Settled: gitleaks v8.30.1 on the added lines of the stored patch ([Secret Scan](#secret-scan)). Open: a process left behind by code of the change, under the same `sandbox` user, could forge the verdict. A fresh container for the scan, two users, or a second check in the control plane would close it.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | [Hard Gates](#hard-gates)                                         |
| [#10] | The rules are implemented in `krixis-policy`, and wait for approval. [#7] must build the commit from the files that the gate read, or check the tree again.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | [Final Diff Gate](#final-diff-gate)                               |
| [#11] | How to complete the list: a manifest can name another build script, and add dependencies whose build scripts run, and `pyproject.toml` and `Cargo.toml` can hold a prek configuration. Who may set an override, and where the Durable Object logs it. Whether to also deny the names that HFS+ and NTFS map to `.git`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | [Forbidden Paths](#forbidden-paths)                               |
| [#12] | The first set of rules is proposed in the table. Which programs to add: deleting or moving a file needs a tool that the forbidden paths check, and `make` takes variables from its arguments, `SHELL` among them.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | [Command Allowlist](#command-allowlist)                           |
| [#14] | Settled in [Managed Repositories](#managed-repositories-and-daily-write-cap): a push is checked through the managed repository it derives from, its fork is derived again by the fixed rule and must not be managed, and it counts on the cap of that repository; the cap is 20 writes a UTC day by default, in the `github` settings of the loop; the alert is a JSON error log line with `"alert": "krixis.write_cap.reached"`, which [#16] should route. A marker that someone else plants is ignored: the client trusts only a comment whose `performed_via_github_app.client_id` is the App. Still open: GitHub grants a token on any installation of the public App, so the selection bounds only the operator's accounts, and pinning the installation of each managed owner would close it; the first call to GitHub must confirm that a comment of an installation token carries `performed_via_github_app.client_id`.                                                     | [Managed Repositories](#managed-repositories-and-daily-write-cap) |
| [#15] | Settled in [Pull Requests from a Fork](#pull-requests-from-a-fork): two tokens, one per write; a token per write that is never stored; a fork that the operator creates and the client checks. Still open: whether a token of the managed repository can open a pull request from a private fork, untested without a call to GitHub; a second App for the forks, so that no installation on a managed repository grants `contents: write`; a base branch whose name holds `/`, which the client refuses. The replies that the tests fake, to confirm on the first call to GitHub: `repository_selection` and the permissions of a token reply, `current_user_can_bypass` for an App token, rulesets of an organization read through the repository.                                                                                                                                                                                                                                 | [Pull Requests from a Fork](#pull-requests-from-a-fork)           |
| [#16] | Settled in [Kill Switch](#kill-switch) and [Operations](#audit-job-stuck-run-detector-and-kill-switch): the switch is the key `state` of one Workers KV namespace that both Workers bind, and fails closed; a suspended run checks it again every 60 seconds by default; the cron jobs run in `krixis-worker`, with its credentials only; the audit reads `GET /app/installations` and the issue comments of each managed repository, not the Events API; a run is stuck when its earliest timer is over 30 minutes late; the alerts are JSON log lines that one query on `alert` routes; the detector reads the D1 run index ([#74]). Still open: the listing of the App's comments, with a read-only token and a read route on the ledger; the audit of pushes and pull requests; Cloudflare documents no read-only KV binding, so the ingress could write the switch. Whether removing `krixis/run` cancels the run: see [Removing the Label](#removing-the-label) ([ADR-0003]). | [Operations](#10-operations)                                      |
| [#17] | Settled in [Audit Trail and Retention](#audit-trail-and-retention) and [Observability](#observability): both a hash chain per run, anchored in the run's Durable Object, and a bucket lock on `audit/`; one retention per data kind, in `krixis_core::retention`; no log line, span or error holds a prompt, a model response, a diff or file contents, and traces are off. Still open: the retention of the D1 run index and of the storage of a run's Durable Object; a verifier that runs on its own, such as a step of the audit job; the push and pull request audit against the ledger ([#16]).                                                                                                                                                                                                                                                                                                                                                                               | [Audit Trail](#audit-trail-and-retention)                         |
| [#18] | The calibrated thresholds of each provider, model and rubric version ([#50]). The full question list of each rubric, and how many questions one call may carry ([#8], [#34], [#50]). The maintainer's review of the departures listed in [Resolution of #18](#resolution-of-18).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | [Decision Gates](#decision-gates)                                 |
| [#19] | The maintainer's answer on [Removing the Label](#removing-the-label). The default budget and maximum duration. The number of command retries and their delays. How a resume comment or a label removal finds its run: the `run_id` digests the label's delivery id, and each of these events has its own.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | [Run Lifecycle](#6-run-lifecycle)                                 |
| [#20] | The digest and its inputs for each trigger kind. Retry, backoff and dead-letter settings. Where an issue-triggered intent gets its `allowed_paths`, `forbidden_paths` and budget.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | [`run_id`](#run_id)                                               |
| [#21] | Settled in [Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker) and [Rubrics](#rubrics): each artifact body streamed or bounded, with a patch cap of 16 MiB and an answer cap of 24 MiB; a Wasm budget of 3 MiB for `krixis-worker` and 1 MiB for the ingress, checked in CI; no regex engine, YAML parser or full HTTP client in a Wasm crate; the clock rule enforced by Clippy; the rubrics compiled to JSON by `krixis-rubrics`, and loaded by the Worker ([#86]). Still open: the peak of the push, about 64 MiB, when two runs of one isolate publish at once: a lower cap per file, or blobs streamed to GitHub; the checksums of the tools that `worker-build` downloads; the warning of wasm-bindgen 0.2.130 that `strip = true` in the release profile drops the `target_features` section.                                                                                                                                                                              | [Rust as Wasm in a Worker](#rust-as-wasm-in-a-worker)             |
| [#22] | Settled in [Agent Context](#agent-context): a threshold of 16 KiB, a preview of 4 KiB, its first and its last bytes; an id derived from the command, read back by range, from the run of the call only; the first 10 errors of a failed hard gate, with the whole log in R2; a failed store leaves the preview and the alert `krixis.context.unstored`. Still open: a summary of the old turns of a conversation, which keeps every turn with each output whole or as its preview; the first 64 KiB of each stream of a hard gate, which the sandbox agent keeps by default, so the stored log can miss its end.                                                                                                                                                                                                                                                                                                                                                                    | [Agent Context](#agent-context)                                   |
| [#23] | Settled: `krixis-decider` builds natively as it is, and `krixis-sandbox-client` too, with its `container` module and the `worker` crate behind a default feature that the local runner turns off. Open: a Docker container of the sandbox image, whose agent the runner reaches while the container has no network; the hard gates in a local run, which need the toolchain of the repository and gitleaks owned by root; scripted answers of the mock decider; the `limits` of `intent.json`, which the intent of the loop does not hold, so a local run reads them from its configuration.                                                                                                                                                                                                                                                                                                                                                                                        | [Local Mode](#local-mode)                                         |
| [#24] | The phases and the MVP, written in parallel in `docs/roadmap.md`. Where the evaluation harness reads which pull requests a human merged: the run index does not hold it ([Run Index](#run-index)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | [Roadmap and Evaluation](#12-roadmap-and-evaluation)              |
| [#34] | Where the reference set lives: in this repository, beside its test set, or in a fixture repository on GitHub. A comment on the issue (2026-12-11) sets Cloudflare Artifacts aside for now, in favor of a fixture repository on GitHub. `krixis replay --local` takes a local directory, so either works. Who labels the expected verdicts. How a reader of D1 for `IndexReader` reaches the run index from a native crate ([Run Index](#run-index)). Reference issues from real Rust repositories, with their base commit and the fix a human merged: the test set holds one written for the tests. The gates that a local replay does not measure: the format, lint, test and secret scan gates need the hard gates in a run, and the decision gates and the accepted share need a model, which local mode replaces with recorded responses and the mock decider ([Local Mode](#local-mode)). Where the merges are read stays with [#24].                                          | [Roadmap and Evaluation](#12-roadmap-and-evaluation)              |
| [#50] | Which provider comes first, after reading its contract. Which model the fallback decider uses: a setting since [#86]. The labelled set used for calibration.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | [Decision Providers](#decision-providers)                         |
| [#51] | Settled in [Sandbox Egress](#sandbox-egress): the crate prefetch. Between the seed and the baseline, the control plane reads the `Cargo.lock` of the root of the workspace through the agent, with a parser of its own for the versions 3 and 4, fetches each crate of crates.io from `static.crates.io`, and checks its SHA-256 on the way; the agent checks it again and unpacks it outside the workspace, and Cargo reads it offline. A Git source or another registry fails the command. Caps: 4 MiB of lockfile, 16 MiB per crate, 256 MiB per attempt, 2,000 crates. One JSON line per download. Still open: Git dependencies, for which the lockfile holds no checksum; a lockfile outside the root of the workspace; an R2 cache of crates; the path on a deployed container.                                                                                                                                                                                               | [Sandbox Egress](#sandbox-egress)                                 |
| [#82] | Settled in [Containers](#containers): Rust 1.100.1 in `/usr/local/rust`, the components of the minimal profile of rustup and rustfmt and Clippy, from archives whose SHA-256 the Dockerfile pins; owned by root, which the build of the image checks; no rustup, so a `rust-toolchain.toml` selects nothing; `gcc` and `libc6-dev` for the linker; the `bin` directory of the Cargo home last in `PATH`. Checked under `wrangler dev`: a fixture built, tested, formatted and linted offline and locked against the crate of the prefetch, then the HTTP probe got no answer. Still open: the instance type of a deployed sandbox, since the default `lite` gives 2 GB of disk, the image size limit, and 256 MiB of memory; a `config.toml` that code of the change writes in the Cargo home or the workspace, which changes what a later gate runs, as [#9]; a repository that needs another release, target or component.                                                        | [Containers](#containers)                                         |
| [#88] | Settled in [Gate File](#gate-file): `.krixis/hard-gates.json` at the root of the managed repository, in JSON, version 1, with the argv of `format`, `lint` and `tests` and no other key, so no secret scan; at most 16 KiB; read through the GitHub API at the commit of the seed, once the tarball is seeded, with the blob id of the reply checked so that a symbolic link is refused; each command allowed by the command allowlist when the file is read and before it runs, so `cargo clippy -- -D warnings` is refused; no file, the commands of the settings; an invalid file fails the command, then the run escalates; a built-in forbidden path. Still open: `Cargo.toml`, whose `[lints]` table a run can change; languages other than Rust.                                                                                                                                                                                                                             | [Hard Gates](#hard-gates)                                         |

## References

- Krixis: issues [#3] to [#24] and the tracking issue [#25]; [ADR-0001], [ADR-0002], [ADR-0003]
- Cloudflare:
  - [Workers: Web Crypto], [Workers: limits], [Wrangler: secrets configuration], [Secrets Store: manage secrets]
  - [Queues: batching and retries], [Queues: dead letter queues]
  - [Cron Triggers], [Workers Logs], [Workers: performance], [Rules of Durable Objects]
  - [D1: migrations], [D1: type conversion]
  - [Workers KV: how KV works], [Workers KV: read], [Wrangler: KV commands], [Wrangler: automatic provisioning]
  - [R2 bucket locks], [R2: Workers API], [Container snapshots]
  - [Containers local development], [Containers: start options], [Containers: outbound traffic], [Containers: limits]
  - [how-to: deploy]: the deployment of phase 2, and the results of its run ([#87])
  - [Workers: Worker size], [Workers: size changelog]
  - [Workers OpenTelemetry export], [Workers traces], [Observability datasets], [AI Gateway logging]
- `workers-rs` v0.9.0: [release](https://github.com/cloudflare/workers-rs/releases/tag/v0.9.0),
  [workers-rs `worker-macros`], [workers-rs `queue.rs`], [workers-rs `container.rs`], [workers-rs `secret_store.rs`]
- Signing: [W3C: Web Cryptography API], [RUSTSEC-2023-0071], [create-pull-request: push to a fork]
- Rubrics and dependencies: [serde-saphyr], [RUSTSEC-2024-0449], [RUSTSEC-2025-0067], [RUSTSEC-2025-0068],
  [RUSTSEC-2026-0543]
- GitHub:
  - [GitHub: installation tokens], [GitHub: create a pull request], [GitHub: App JWT], [GitHub: private keys]
  - [GitHub: create a fork], [GitHub: rules], [GitHub: permissions for GitHub Apps], [GitHub: API versions],
    [GitHub: troubleshooting the REST API]
  - [GitHub: blobs], [GitHub: trees], [GitHub: commits], [GitHub: references], [GitHub: repository contents]
  - [GitHub: secrets in Actions], [GitHub: pull_request event], [GitHub: about workflows]
  - [GitHub: code owners], [GitHub: required reviews]
  - [GitHub: list installations], [GitHub: issue comments], [GitHub: events]
- Git, Cargo and rustup: [gitattributes], [gitmodules], [gitrepository-layout], [Git 2.2.1 release notes],
  [Cargo configuration], [Cargo build scripts], [Cargo manifest: build], [Cargo manifest: lints], [Cargo: Cargo.lock],
  [Cargo: registry index], [Cargo: source replacement], [rustup overrides]
- The Rust toolchain of the sandbox, checked on 2026-12-10 ([#82]): [Rust 1.100.1 manifest], cargo 1.100.1 at commit
  `3acc79c` ([cargo `search_directories`], [cargo `expand_aliases`]), [docker-rust Dockerfile] at commit `767376b`
- GNU make 4.4.1, pre-commit v4.7.0 and prek v0.6.0: [GNU make: makefile names], [GNU make `read.c`],
  [pre-commit `constants.py`], [prek: configuration], [prek: workspace]
- Rust standard library, at commit `701bd4f`: [Rust std `time/mod.rs`], [Rust std `time/unsupported.rs`]
- Decision Model candidates, checked on 2026-12-02: [Jev on AI/ML API], [OpenAI API: decisions]

[ADR-0001]: adr/0001-orchestrator-durable-object.md
[ADR-0002]: adr/0002-agent-loop-in-control-plane.md
[ADR-0003]: adr/0003-authorize-triggers-at-ingress.md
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
[#24]: https://github.com/mechanema/krixis/issues/24
[#25]: https://github.com/mechanema/krixis/issues/25
[#33]: https://github.com/mechanema/krixis/issues/33
[#34]: https://github.com/mechanema/krixis/issues/34
[#40]: https://github.com/mechanema/krixis/issues/40
[#47]: https://github.com/mechanema/krixis/pull/47
[#49]: https://github.com/mechanema/krixis/pull/49
[#50]: https://github.com/mechanema/krixis/issues/50
[#51]: https://github.com/mechanema/krixis/issues/51
[#52]: https://github.com/mechanema/krixis/issues/52
[#60]: https://github.com/mechanema/krixis/issues/60
[#74]: https://github.com/mechanema/krixis/issues/74
[#82]: https://github.com/mechanema/krixis/issues/82
[#86]: https://github.com/mechanema/krixis/issues/86
[#87]: https://github.com/mechanema/krixis/issues/87
[#95]: https://github.com/mechanema/krixis/issues/95
[#88]: https://github.com/mechanema/krixis/issues/88
[Durable Objects: alarms]: https://developers.cloudflare.com/durable-objects/api/alarms/
[Durable Objects: `setAlarm`]: https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#setalarm
[octokit `issues.unlabeled` schema]: https://github.com/octokit/webhooks/blob/v7.6.1/payload-schemas/api.github.com/issues/unlabeled.schema.json
[Queues: batching and retries]: https://developers.cloudflare.com/queues/configuration/batching-retries/
[Queues: dead letter queues]: https://developers.cloudflare.com/queues/configuration/dead-letter-queues/
[Cron Triggers]: https://developers.cloudflare.com/workers/configuration/cron-triggers/
[D1: migrations]: https://developers.cloudflare.com/d1/reference/migrations/
[D1: type conversion]: https://developers.cloudflare.com/d1/worker-api/#type-conversion
[Workers: performance]: https://developers.cloudflare.com/workers/runtime-apis/performance/
[Workers KV: how KV works]: https://developers.cloudflare.com/kv/concepts/how-kv-works/
[Workers KV: read]: https://developers.cloudflare.com/kv/api/read-key-value-pairs/
[Wrangler: KV commands]: https://developers.cloudflare.com/kv/reference/kv-commands/
[Wrangler: automatic provisioning]: https://developers.cloudflare.com/workers/wrangler/configuration/#automatic-provisioning
[GitHub: list installations]: https://docs.github.com/en/rest/apps/apps#list-installations-for-the-authenticated-app
[GitHub: events]: https://docs.github.com/en/rest/activity/events
[how-to: audit trail]: how-to/lock-the-audit-trail.md
[how-to: shut off the factory]: how-to/shut-off-the-factory.md
[how-to: deploy]: how-to/deploy-the-factory.md
[how-to: sandbox container]: how-to/check-the-sandbox-container.md
[Containers local development]: https://developers.cloudflare.com/containers/guides/local-dev/
[Containers: start options]: https://developers.cloudflare.com/durable-objects/api/container/
[Containers: limits]: https://developers.cloudflare.com/containers/platform/limits/
[Containers: outbound traffic]: https://developers.cloudflare.com/containers/configuration/outbound-traffic/
[R2 bucket locks]: https://developers.cloudflare.com/r2/buckets/bucket-locks/
[Workers OpenTelemetry export]: https://developers.cloudflare.com/observability/export/opentelemetry/
[Workers traces]: https://developers.cloudflare.com/workers/observability/traces/
[Observability datasets]: https://developers.cloudflare.com/observability/logs/datasets/
[Container snapshots]: https://developers.cloudflare.com/containers/guides/snapshots/
[AI Gateway logging]: https://developers.cloudflare.com/ai-gateway/observability/logging/
[AI Gateway: provider native]: https://developers.cloudflare.com/ai-gateway/usage/providers/
[AI Gateway: Anthropic]: https://developers.cloudflare.com/ai-gateway/usage/providers/anthropic/
[Anthropic: structured outputs]: https://platform.claude.com/docs/en/build-with-claude/structured-outputs
[AI Gateway: Workers AI]: https://developers.cloudflare.com/ai-gateway/usage/providers/workersai/
[Workers AI: Clef]: https://developers.cloudflare.com/workers-ai/models/clef/
[Workers AI: Clef-flash]: https://developers.cloudflare.com/workers-ai/models/clef-flash/
[Workers AI: Clef launch]: https://developers.cloudflare.com/changelog/post/2026-10-01-clef-workers-ai/
[Workers AI: decision models]: https://developers.cloudflare.com/workers-ai/concepts/decision-models/
[Workers AI: pricing]: https://developers.cloudflare.com/workers-ai/platform/pricing/
[Workers AI: errors]: https://developers.cloudflare.com/workers-ai/platform/errors/
[Workers AI: bindings]: https://developers.cloudflare.com/workers-ai/configuration/bindings/
[Workers AI: REST API]: https://developers.cloudflare.com/workers-ai/get-started/rest-api/
[Anthropic: define tools]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools
[Anthropic: models overview]: https://platform.claude.com/docs/en/about-claude/models/overview
[workers-rs `worker-macros`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker-macros/src/lib.rs
[workers-rs `queue.rs`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/queue.rs
[workers-rs `container.rs`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/container.rs
[GitHub: installation tokens]: https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app
[GitHub: issue comments]: https://docs.github.com/en/rest/issues/comments
[Rules of Durable Objects]: https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/
[Durable Objects: exports]: https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/
[Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/
[workers-rs `durable.rs`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/durable.rs
[GitHub: App JWT]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app
[GitHub: private keys]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps
[GitHub: create a fork]: https://docs.github.com/en/rest/repos/forks#create-a-fork
[GitHub: rules]: https://docs.github.com/en/rest/repos/rules
[GitHub: permissions for GitHub Apps]: https://docs.github.com/en/rest/authentication/permissions-required-for-github-apps
[GitHub: repository contents]: https://docs.github.com/en/rest/repos/contents?apiVersion=2026-03-10#get-repository-content
[GitHub: API versions]: https://docs.github.com/en/rest/about-the-rest-api/api-versions
[GitHub: troubleshooting the REST API]: https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api
[how-to: GitHub App]: how-to/set-up-github-app-and-fork.md
[create-pull-request: push to a fork]: https://github.com/peter-evans/create-pull-request/blob/b7e12f4cd17744801df77793f3a957539f56fe2c/docs/concepts-guidelines.md#pushing-to-a-fork-with-fine-grained-permissions
[RUSTSEC-2023-0071]: https://rustsec.org/advisories/RUSTSEC-2023-0071.html
[RUSTSEC-2024-0449]: https://rustsec.org/advisories/RUSTSEC-2024-0449.html
[RUSTSEC-2025-0067]: https://rustsec.org/advisories/RUSTSEC-2025-0067.html
[RUSTSEC-2025-0068]: https://rustsec.org/advisories/RUSTSEC-2025-0068.html
[RUSTSEC-2026-0543]: https://rustsec.org/advisories/RUSTSEC-2026-0543.html
[serde-saphyr]: https://crates.io/crates/serde-saphyr/3.0.0
[W3C: Web Cryptography API]: https://www.w3.org/TR/WebCryptoAPI/#rsassa-pkcs1-operations-import-key
[Workers: Web Crypto]: https://developers.cloudflare.com/workers/runtime-apis/web-crypto/
[Workers: limits]: https://developers.cloudflare.com/workers/platform/limits/#environment-variables
[Workers: Worker size]: https://developers.cloudflare.com/workers/platform/limits/#worker-size
[Workers: size changelog]: https://developers.cloudflare.com/changelog/post/2026-09-04-increased-worker-size-limit/
[R2: Workers API]: https://developers.cloudflare.com/r2/api/workers/workers-api-reference/
[Wrangler: secrets configuration]: https://developers.cloudflare.com/workers/wrangler/configuration/#secrets-configuration-property
[Secrets Store: manage secrets]: https://developers.cloudflare.com/secrets-store/manage-secrets/
[workers-rs `secret_store.rs`]: https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/secret_store.rs
[GitHub: create a pull request]: https://docs.github.com/en/rest/pulls/pulls#create-a-pull-request
[GitHub: blobs]: https://docs.github.com/en/rest/git/blobs
[GitHub: trees]: https://docs.github.com/en/rest/git/trees
[GitHub: commits]: https://docs.github.com/en/rest/git/commits
[GitHub: references]: https://docs.github.com/en/rest/git/refs
[GitHub: secrets in Actions]: https://docs.github.com/en/actions/security-for-github-actions/security-guides/using-secrets-in-github-actions
[GitHub: pull_request event]: https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#pull_request
[GitHub: about workflows]: https://docs.github.com/en/actions/writing-workflows/about-workflows
[GitHub: code owners]: https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/customizing-your-repository/about-code-owners
[GitHub: required reviews]: https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/reviewing-changes-in-pull-requests/approving-a-pull-request-with-required-reviews
[gitattributes]: https://git-scm.com/docs/gitattributes
[Cargo configuration]: https://doc.rust-lang.org/cargo/reference/config.html
[Cargo build scripts]: https://doc.rust-lang.org/cargo/reference/build-scripts.html
[Cargo manifest: build]: https://doc.rust-lang.org/cargo/reference/manifest.html#the-build-field
[Cargo manifest: lints]: https://doc.rust-lang.org/cargo/reference/manifest.html#the-lints-section
[rustup overrides]: https://rust-lang.github.io/rustup/overrides.html
[Rust 1.100.1 manifest]: https://static.rust-lang.org/dist/channel-rust-1.100.1.toml
[cargo `search_directories`]: https://github.com/rust-lang/cargo/blob/3acc79c0c841844675bc53a605922dbfc441e750/src/bin/cargo/main.rs#L344-L367
[cargo `expand_aliases`]: https://github.com/rust-lang/cargo/blob/3acc79c0c841844675bc53a605922dbfc441e750/src/bin/cargo/cli.rs#L280-L340
[docker-rust Dockerfile]: https://github.com/rust-lang/docker-rust/blob/767376be756b6c70b811b0f306ad4bd921cce2fd/stable/debian/13/slim/Dockerfile
[gitmodules]: https://git-scm.com/docs/gitmodules
[gitrepository-layout]: https://git-scm.com/docs/gitrepository-layout
[Git 2.2.1 release notes]: https://github.com/git/git/blob/v2.56.1/Documentation/RelNotes/2.2.1.adoc
[Cargo: Cargo.lock]: https://doc.rust-lang.org/cargo/guide/cargo-toml-vs-cargo-lock.html
[Cargo: registry index]: https://doc.rust-lang.org/cargo/reference/registry-index.html
[Cargo: publishing]: https://doc.rust-lang.org/cargo/reference/publishing.html
[Cargo: source replacement]: https://doc.rust-lang.org/cargo/reference/source-replacement.html
[GNU make: makefile names]: https://www.gnu.org/software/make/manual/html_node/Makefile-Names.html
[GNU make `read.c`]: https://cgit.git.savannah.gnu.org/cgit/make.git/tree/src/read.c?h=4.4.1#n240
[pre-commit `constants.py`]: https://github.com/pre-commit/pre-commit/blob/v4.7.0/pre_commit/constants.py
[prek: configuration]: https://github.com/j178/prek/blob/v0.6.0/docs/configuration.md
[prek: workspace]: https://github.com/j178/prek/blob/v0.6.0/docs/reference/workspace.md
[find(1)]: https://manpages.debian.org/trixie/findutils/find.1.en.html
[rg(1)]: https://manpages.debian.org/trixie/ripgrep/rg.1.en.html
[git-diff(1)]: https://manpages.debian.org/trixie/git-man/git-diff.1.en.html
[git-config(1)]: https://manpages.debian.org/trixie/git-man/git-config.1.en.html
[Git `diff.c`]: https://github.com/git/git/blob/v2.47.3/diff.c
[Git `quote.c`]: https://github.com/git/git/blob/v2.47.3/quote.c
[sed(1)]: https://manpages.debian.org/trixie/sed/sed.1.en.html
[Cargo: cargo build]: https://doc.rust-lang.org/cargo/commands/cargo-build.html#manifest-options
[Cargo: cargo doc]: https://doc.rust-lang.org/cargo/commands/cargo-doc.html
[Cargo: unstable features]: https://doc.rust-lang.org/cargo/reference/unstable.html
[Clippy: usage]: https://doc.rust-lang.org/clippy/usage.html
[rustc: codegen options]: https://doc.rust-lang.org/rustc/codegen-options/index.html#linker
[rustc: command-line arguments]: https://doc.rust-lang.org/rustc/command-line-arguments.html#path-load-command-line-flags-from-a-path
[Rust std `time/mod.rs`]: https://github.com/rust-lang/rust/blob/701bd4f5996f63654abb452e6c2886580d2c552e/library/std/src/sys/time/mod.rs
[Rust std `time/unsupported.rs`]: https://github.com/rust-lang/rust/blob/701bd4f5996f63654abb452e6c2886580d2c552e/library/std/src/sys/time/unsupported.rs
[Guo et al. 2017]: https://proceedings.mlr.press/v70/guo17a.html
[Jev on AI/ML API]: https://docs.aimlapi.com/api-references/decision-models/typesafe/jev
[OpenAI API: decisions]: https://developers.openai.com/api/reference/resources/decisions
[roadmap]: https://github.com/mechanema/krixis/blob/main/docs/roadmap.md
