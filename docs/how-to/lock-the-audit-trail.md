# How to Lock the Audit Trail

## Overview

Use this guide to apply the retention of Krixis to its R2 bucket, `krixis-artifacts`. It adds one bucket lock that keeps
the audit trail for 365 days, and two lifecycle rules: one deletes the run artifacts after 90 days, the other deletes
the audit trail once its lock ends. It ends with what keeps logs and traces short.

The audit trail is the decision records and the transition records of each run, under `audit/<run_id>/`. Each record
holds the hash of the record before it, one chain per run, and the run's Durable Object keeps the head of that chain.
The lock adds what the chain cannot: nobody can delete or overwrite a record, even with the credentials of the bucket.
The design is in the specification, section [Audit Trail and Retention][spec: audit trail] (issue [#17]).

Each value is a constant of `krixis-core`, in `crates/krixis-core/src/retention.rs`. Its tests read the commands of
this guide and fail when a value differs from the code.

| Data kind                                            | Where                    | Kept     | Applied by                                                         |
| ---------------------------------------------------- | ------------------------ | -------- | ------------------------------------------------------------------ |
| Run artifacts                                        | R2, `runs/<run_id>/`     | 90 days  | Lifecycle rule `run-artifacts` (step 2)                            |
| Audit trail: decision records and transition records | R2, `audit/<run_id>/`    | 365 days | Lock `audit-trail` (step 1), lifecycle rule `audit-trail` (step 3) |
| Logs: Workers Logs, container logs, AI Gateway logs  | Cloudflare Observability | 7 days   | The platform, or by hand for an older gateway (step 4)             |
| Traces                                               | Not recorded             | 7 days   | Turned off in `wrangler.jsonc` (step 4)                            |
| Sandbox snapshots                                    | Not taken                | Not kept | The default scheduling policy (step 4)                             |

## Prerequisites

- Wrangler 4.170.0, the version that the Makefile pins (`WRANGLER_VERSION`), logged in to the Cloudflare account of the bucket,
  with the permission to edit the configuration of an R2 bucket ([R2 bucket locks]).
- The bucket `krixis-artifacts`, which `crates/krixis-worker/wrangler.jsonc` binds as `ARTIFACTS`.

## Steps

The order matters: lock the audit trail before you add any lifecycle rule to its prefix. Lock rules take precedence over
lifecycle rules, so the lock holds each record until its 365 days end, whatever the lifecycle says ([R2 bucket locks]).

### 1. Lock the Audit Trail

```shell
npx wrangler@4.170.0 r2 bucket lock add krixis-artifacts --name audit-trail --prefix audit/ --retention-days 365
```

From then on, R2 refuses to delete or overwrite an object under `audit/` until it is 365 days old, and so does a
lifecycle rule. A lock does not prevent new objects, so each run keeps appending its records. A write to a key that
exists fails with HTTP `409` and `ObjectLockedByBucketPolicy` ([R2 bucket locks]): the run reads the key back, and
counts the same bytes as written.

Do not lock `runs/`. A run artifact, such as a patch or a tool output, may hold a secret that leaked: it must stay
deletable. The tests of `krixis-core` refuse a lock rule that covers `runs/`.

### 2. Expire the Run Artifacts

```shell
npx wrangler@4.170.0 r2 bucket lifecycle add krixis-artifacts --name run-artifacts --prefix runs/ --expire-days 90
```

### 3. Expire the Audit Trail

```shell
npx wrangler@4.170.0 r2 bucket lifecycle add krixis-artifacts --name audit-trail --prefix audit/ --expire-days 365
```

The rule expires a record on the day its lock ends, never before. A lifecycle rule shorter than the lock would not
delete a record any sooner: the tests of `krixis-core` refuse one, so the documented value is the real one. R2 removes
an expired object within 24 hours, and a new rule can take longer to reach the objects that exist ([R2 object
lifecycles]).

The run's Durable Object keeps the head of the chain after the records expire. A run whose records are gone no longer
verifies: verify a run within its 365 days.

### 4. Keep Logs and Traces Short

Nothing to apply: check that each of these still holds.

- **Logs.** Workers Logs keeps 7 days for logs at most ([Workers Logs]), and so do the logs of the sandbox containers
  ([Observability datasets]). Krixis logs no prompt, no model response, no diff and no file contents: an error keeps
  the HTTP status of a reply and the length of its body, never the body.
- **AI Gateway logs.** AI Gateway stores the metadata of each model call, without its request and response bodies:
  the Worker sends `cf-aig-collect-log-payload: false` ([AI Gateway logging]). A gateway that its account created on
  or after September 24, 2026 stores its logs in Workers Logs, so 7 days. An older gateway uses Legacy Logs, which keep
  each log until someone deletes it ([AI Gateway Legacy Logs]): delete them from the **Logs** tab of the gateway, or
  turn on **Automatic Log Deletion**, which deletes the oldest logs only when the gateway reaches its storage limit.
- **Traces.** Off. Workers traces would keep 7 days for traces ([Workers traces]), but both `wrangler.jsonc` files
  set `"traces": {"enabled": false}`: `observability.enabled` turns on logs only for now, and Cloudflare plans to turn
  on traces with it on a later compatibility date. A test of `krixis-worker` checks the setting.
- **OpenTelemetry export.** No destination is set. If you add one in the dashboard for the logs of the Workers
  ([Workers OpenTelemetry export]), set the retention of the destination to 7 days at most: its retention is the
  destination's, not Cloudflare's.
- **Sandbox snapshots.** Not taken. Only a Container application with the `durable_object` scheduling policy can take
  a snapshot ([Container snapshots]). `crates/krixis-worker/wrangler.jsonc` keeps the default policy, and a test checks
  it.

## Verify It Works

List the rules of the bucket:

```shell
npx wrangler@4.170.0 r2 bucket lock list krixis-artifacts
npx wrangler@4.170.0 r2 bucket lifecycle list krixis-artifacts
```

- The lock rules: `audit-trail` alone, on the prefix `audit/`, for 365 days.
- The lifecycle rules: `run-artifacts` on `runs/` at 90 days, `audit-trail` on `audit/` at 365 days, and the default
  rule of R2 that aborts multipart uploads after 7 days.

Then check that the runs append their records: in Workers Logs, query the `alert` field. No line should have
`krixis.audit_trail.unwritten`.

## Troubleshooting

**Problem**: A run logs `"alert": "krixis.audit_trail.unwritten"`, with an `error` that starts with
`the audit trail failed`.
**Solution**: R2 refused or lost a write. The record stays in the outbox of the run's Durable Object, and the run
appends it again at its next wake, at most 60 seconds later. Nothing to do unless the alert repeats for a long time.

**Problem**: A run logs `"alert": "krixis.audit_trail.unwritten"`, with the `error`
`the audit trail holds another record under <key>`.
**Solution**: The key of a record holds an object that the run did not write. Treat it as tampering: turn the kill
switch on ([Shut off the factory][how-to: shut off]), then read the object and keep a copy. The lock keeps it, and the
run alerts again every 60 seconds until someone looks.

**Problem**: An object under `runs/` is older than 90 days and still there.
**Solution**: R2 removes an expired object within 24 hours of its expiration, and a new rule can take longer to reach
the objects that existed before it ([R2 object lifecycles]). Check that `lifecycle list` shows `run-artifacts`.

## Related

- [Specification: Audit Trail and Retention][spec: audit trail]: the chain, the lock, the verifier and the value of
  each retention.
- [Specification: Observability](../specification.md#observability): what the Workers export, and the redaction rule.
- [Specification: R2 Layout](../specification.md#r2-layout): the keys under `runs/` and `audit/`.
- [Shut off the factory][how-to: shut off].
- [Run an intent locally](run-an-intent-locally.md): a local run writes the same audit trail to files, and verifies it.

[#17]: https://github.com/mechanema/krixis/issues/17
[how-to: shut off]: shut-off-the-factory.md
[spec: audit trail]: ../specification.md#audit-trail-and-retention
[AI Gateway logging]: https://developers.cloudflare.com/ai-gateway/observability/logging/
[AI Gateway Legacy Logs]: https://developers.cloudflare.com/ai-gateway/observability/logging/legacy-logs/
[Container snapshots]: https://developers.cloudflare.com/containers/guides/snapshots/
[Observability datasets]: https://developers.cloudflare.com/observability/logs/datasets/
[R2 bucket locks]: https://developers.cloudflare.com/r2/buckets/bucket-locks/
[R2 object lifecycles]: https://developers.cloudflare.com/r2/buckets/object-lifecycles/
[Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/
[Workers OpenTelemetry export]: https://developers.cloudflare.com/observability/export/opentelemetry/
[Workers traces]: https://developers.cloudflare.com/workers/observability/traces/
