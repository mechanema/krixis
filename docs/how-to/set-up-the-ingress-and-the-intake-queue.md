# How to Set Up the Ingress and the Intake Queue

## Overview

Use this guide to let a label start a run. GitHub sends each `issues` and `issue_comment` event of a managed repository
to the `krixis-ingress` Worker. The ingress checks the signature, the kill switch, the event, the repository and the
sender, then puts the intent on the `krixis-intake` queue and answers GitHub at once. The queue consumer of
`krixis-worker` starts the run in its Durable Object.

This guide is the deployment checklist of issue [#20]. The design is in the specification, sections
[Ingress Worker and Queue](../specification.md#ingress-worker-and-queue) and
[Triggers and Authorization](../specification.md#triggers-and-authorization).

The ingress holds the webhook secret, the lists of who may start a run, and the key of the role lookup App: a GitHub App
of its own that can only read who has which role. It never holds the key of the factory's GitHub App, an LLM key or a
Decision Model key.

## Prerequisites

- The factory's GitHub App and its forks, set up with [Set up the GitHub App and the fork][how-to: GitHub App], and the
  `krixis-worker` Worker deployed with its `KRIXIS_RUN_SETTINGS`.
- The owner or admin role on each account that owns managed repositories, to install the role lookup App and to add a
  webhook.
- OpenSSL, to convert the private key.
- Wrangler 4.170.0, the version that the Makefile pins (`WRANGLER_VERSION`), logged in to the Cloudflare account of the Workers.

## Steps

### 1. Register the Role Lookup App

Register a new GitHub App ([GitHub: registering a GitHub App]). It is not the factory's App: the ingress must not hold
a key that can write.

| Setting                                   | Value       | Why                                                                                                                       |
| ----------------------------------------- | ----------- | ------------------------------------------------------------------------------------------------------------------------- |
| Repository permission "Metadata"          | Read-only   | `GET /repos/{owner}/{repo}/collaborators/{username}/permission` needs it, and nothing more ([GitHub: collaborators]).     |
| Every other permission                    | No access   | The App only reads roles. It never writes, and needs no organization or account permission.                               |
| Webhook "Active"                          | Cleared     | The App receives no event: the webhook of step 7 sends them.                                                              |
| "Where can this GitHub App be installed?" | Any account | When the managed repositories belong to another account than the one that owns the App ([GitHub: public or private App]). |

Note the **client ID** of the App: it is the `iss` claim of its JWT ([GitHub: generating a JWT]).

Install the App on each account that owns managed repositories, with **Only select repositories**, and select the
managed repositories ([GitHub: installing your own GitHub App]). The ingress asks for a token for one repository, with
`metadata: read` only, and refuses a token that reaches more.

Repositories owned by a personal account have no Triage role, and the ingress reads no role there: only the static
allow-list of step 4 lets someone start a run on them.

### 2. Store the Key of the Role Lookup App

In the settings of the App, generate a private key. GitHub downloads a PEM file in the PKCS#1 format
([GitHub: managing private keys]). From `crates/krixis-ingress`, convert it to unencrypted PKCS#8 and store it as a
Worker secret, in one pipe, so that no converted copy lands on disk:

```shell
openssl pkcs8 -topk8 -nocrypt -in role-lookup.private-key.pem | npx wrangler@4.170.0 secret put ROLE_LOOKUP_APP_PRIVATE_KEY
```

The Worker signs with the Web Crypto API of the Workers runtime, which imports a private key as `pkcs8` or `jwk`, not as
PKCS#1 ([Workers: Web Crypto]). `wrangler secret put` reads a piped value ([Wrangler: secret put]). Then delete the PEM
file.

### 3. Store the Webhook Secret

Generate a random secret, for example with `openssl rand -hex 32`, and keep it in your password manager: step 7 needs it
too. From `crates/krixis-ingress`, store it, and paste it at the prompt:

```shell
npx wrangler@4.170.0 secret put GITHUB_WEBHOOK_SECRET
```

`wrangler.jsonc` lists `GITHUB_WEBHOOK_SECRET` and `ROLE_LOOKUP_APP_PRIVATE_KEY` under `secrets.required`, so
`wrangler deploy` fails while one is missing ([Wrangler: secrets configuration]).

### 4. Set the Variables of the Ingress

Set two variables on the `krixis-ingress` Worker ([Workers: environment variables]):

| Variable                    | Value                                              |
| --------------------------- | -------------------------------------------------- |
| `ROLE_LOOKUP_APP_CLIENT_ID` | The client ID of the role lookup App, from step 1. |
| `KRIXIS_INGRESS_SETTINGS`   | The lists, as JSON text: see below.                |

The kill switch is not a variable: step 8 creates it.

`KRIXIS_INGRESS_SETTINGS` holds:

```json
{
  "managed_repositories": ["mechanema/krixis"],
  "allow_list": ["octocat"],
  "maintainers": ["octocat"],
  "factory_logins": ["krixis-factory[bot]"]
}
```

| Field                  | Value                                                                                                                                       |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `managed_repositories` | Each managed repository, as `owner/name`, compared without case. It must equal the list of `krixis-worker`. Missing or empty, nothing runs. |
| `allow_list`           | Logins that may start a run whatever their role, bots included. Empty, it grants nothing.                                                   |
| `maintainers`          | Logins that count as maintainers for a resume, whatever their role.                                                                         |
| `factory_logins`       | The bot of the factory's GitHub App, `<slug>[bot]`, and any account the factory acts as. Required: the ingress denies their events.         |

The ingress refuses settings with an unknown field, so a misspelt list is an error, not an empty list. A variable holds
5 KB at most ([Workers: limits]).

### 5. Create the Queues and Set the Consumer

Create the intake queue and its dead-letter queue ([Wrangler: queues]):

```shell
npx wrangler@4.170.0 queues create krixis-intake
npx wrangler@4.170.0 queues create krixis-intake-dlq
```

The `wrangler.jsonc` of `krixis-ingress` binds the producer side, `INTAKE`, and the one of `krixis-worker` the consumer,
with its retries: 8 retries, from 15 seconds up to 15 minutes, then `krixis-intake-dlq`
([Configure Queues], [Dead letter queues]). Each deployment keeps these bindings, and sets its own variables: the local
files hold only values for `wrangler dev`.

Set `KRIXIS_INTAKE_SETTINGS` on the `krixis-worker` Worker, as JSON text. It gives each run its limits and the scope
of its change:

```json
{
  "run": {
    "limits": {"budget": 1000000000000, "max_duration": 3600000, "plan_attempts": 2, "remediation_rounds": 3},
    "retries": {"max": 2, "delay": 1000},
    "kill_switch_interval": 60000,
    "clarification_deadline": 604800000,
    "github_writes": true
  },
  "repositories": [
    {"repository": "mechanema/krixis", "allowed_paths": ["crates/**", "docs/**"], "forbidden_paths": []}
  ]
}
```

| Field                            | Value                                                                                                        |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `run`                            | The `RunConfig` of `krixis-core`: the limits of a run, its command retries, and whether it writes to GitHub. |
| `repositories[].repository`      | A managed repository, as `owner/name`, compared without case.                                                |
| `repositories[].allowed_paths`   | The paths that a change may touch. Never empty: every change would be denied.                                |
| `repositories[].forbidden_paths` | The paths that a change must not touch, on top of the built-in list.                                         |
| `repositories[].run`             | Optional: a `RunConfig` for this repository instead of `run`.                                                |

A message of a repository with no entry is retried, then lands in the dead-letter queue: add the entry, then redeliver
the webhook (see Troubleshooting).

`kill_switch_interval` is how often a suspended run reads the kill switch again, in milliseconds: 60,000 is the default
of the specification, since Workers KV shows a change only after 60 seconds or more.

### 6. Give the Ingress a Public URL

GitHub must reach `POST /github/webhook` of `krixis-ingress`, its only route. The local `wrangler.jsonc` keeps
`workers_dev` off: on the deployed Worker, add a Custom Domain ([Workers: custom domains]), or turn on its workers.dev
URL. Only the ingress is public: `krixis-worker` keeps neither.

### 7. Add the Webhook

On each managed repository, or once on the organization that owns them, add a webhook
([GitHub: creating webhooks]):

| Setting                                              | Value                                                                                                                  |
| ---------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Payload URL                                          | `https://<the URL of step 6>/github/webhook`                                                                           |
| Content type                                         | `application/json`. With `application/x-www-form-urlencoded`, the JSON is a form field, and the ingress answers `400`. |
| Secret                                               | The secret of step 3.                                                                                                  |
| SSL verification                                     | Enabled.                                                                                                               |
| Which events would you like to trigger this webhook? | Let me select individual events: **Issues** and **Issue comments** only.                                               |
| Active                                               | Selected.                                                                                                              |

Then create the label `krixis/run` on each managed repository, and keep it out of every issue template.

### 8. Create the Kill Switch and Turn It Off

The global kill switch is the key `state` of one Workers KV namespace, which both Workers bind as `KILL_SWITCH`
(issue [#16]). Only the value `off` lets work through: until you write it, the ingress drops every delivery, and each
run holds its calls.

Create the namespace once ([Wrangler: KV commands]):

```shell
npx wrangler@4.170.0 kv namespace create krixis-kill-switch
```

Set the `id` of the new namespace on the `KILL_SWITCH` binding of the `wrangler.jsonc` of both Workers, in your
deployment, then deploy them. Both must name the same namespace: without an `id`, Wrangler provisions one namespace per Worker,
and each Worker reads a switch of its own ([Wrangler: automatic provisioning]).

Then, from `crates/krixis-ingress` or `crates/krixis-worker`, turn the switch off:

```shell
npx wrangler@4.170.0 kv key put state off --binding KILL_SWITCH --remote
```

Pass `--remote`: without it, Wrangler may write to the local simulation of the namespace. For `wrangler dev`, the same
command with `--local` writes the local one. To turn the switch on again, follow
[Shut off the factory][how-to: shut off].

### 9. Create the Run Index

The run index is one D1 database, `krixis-run-index`, that only `krixis-worker` binds, as `RUN_INDEX` (issue [#74]).
The run's Durable Object writes the row of each run to it on each state change, and the stuck-run detector reads it.
Its table comes from the SQL migrations under `crates/krixis-worker/migrations`.

From `crates/krixis-worker`, create the database once ([Wrangler: D1 commands]):

```shell
npx wrangler@4.170.0 d1 create krixis-run-index
```

Set the `database_id` that it prints on the `RUN_INDEX` binding of the `wrangler.jsonc` of `krixis-worker`, in your
deployment. If an earlier deployment of `krixis-worker` already created a database of that name
([Wrangler: automatic provisioning]), take its id from `npx wrangler@4.170.0 d1 list` instead.

Then create its table:

```shell
npx wrangler@4.170.0 d1 migrations apply krixis-run-index --remote
```

Pass `--remote`: without it, Wrangler applies the migrations to the local simulation of the database. Wrangler records
each migration that it applied, so the same command applies only the new ones ([D1: migrations]). Then deploy
`krixis-worker`. For `wrangler dev`, the same command with `--local` creates the table of the local database.

## Verify It Works

- In the **Recent Deliveries** of the webhook, the `ping` that GitHub sends when the webhook is created got `200`, with
  the body `dropped`: the ingress kept no `ping` event, after checking its signature.
- Apply `krixis/run` to an issue, as a login of the allow-list. The delivery got `202`, with the body
  `enqueued krixis-<32 hexadecimal digits>`.
- **Redeliver** that delivery: it gets `202` with the same run id, and the run starts once.
- In Workers Logs of `krixis-ingress`, each delivery logs one JSON line, `"krixis": "ingress"`, with its outcome, its
  status and its reason ([Workers Logs]). In those of `krixis-worker`, each message logs `"krixis": "intake"` with
  `"outcome": "delivered"`.
- Apply the label as an account with the Read role only: the delivery gets `200`, with the body `denied`, and nothing
  is posted on the issue.
- After a run starts, its row is in the run index, in the state that the last log line of the run names. Read it from
  `crates/krixis-worker` with the command below.

```shell
npx wrangler@4.170.0 d1 execute krixis-run-index --remote --command "SELECT run_id, state, revision FROM run_index"
```

## Troubleshooting

**Problem**: Every delivery gets `401`.
**Solution**: The secret of the webhook is not `GITHUB_WEBHOOK_SECRET`, or the content type is not `application/json`.
Store the secret again (step 3), or fix the webhook (step 7), then redeliver.

**Problem**: A delivery gets `500`.
**Solution**: The log line names what is missing: a secret, `KRIXIS_INGRESS_SETTINGS` or its `factory_logins`,
`ROLE_LOOKUP_APP_CLIENT_ID`, or the `INTAKE` binding. Fix it, then redeliver: the redelivery names the same run.

**Problem**: A delivery gets `502`, and the log says "GitHub answered HTTP 404 to the installation lookup".
**Solution**: The role lookup App is not installed on that repository. Add it to the installation (step 1), then
redeliver.

**Problem**: Every delivery gets `200` with `dropped`, and the log says "the kill switch is on".
**Solution**: The key `state` is not `off`, or is missing. Turn the switch off (step 8), then redeliver: the ingress
did not keep the deliveries that it dropped.

**Problem**: A delivery gets `503`, and its log line has `"alert": "krixis.kill_switch.unreadable"`.
**Solution**: The ingress cannot read the kill switch: its `KILL_SWITCH` binding is missing, or names another namespace
(step 8). Fix it, then redeliver.

**Problem**: A delivery gets `200` with `dropped`, and the log says "is not in managed_repositories".
**Solution**: Add the repository to `managed_repositories` (step 4), and to the list of `krixis-worker`.

**Problem**: A delivery gets `413`.
**Solution**: The issue is too long for one queue message: the ingress sends 63,000 bytes at most. Shorten the issue,
or move the detail to a linked document, then apply the label again.

**Problem**: A log line of `krixis-worker` has `"krixis": "run_index"`, and its `error` names
`no such table: run_index`.
**Solution**: The migrations of the run index are not applied. Apply them (step 9). The run goes on: the next state
change of each run writes its row again.

**Problem**: Each tick of the stuck-run detector logs "the run index cannot be read".
**Solution**: The `RUN_INDEX` binding of `krixis-worker` is missing, or names no database. Set its `database_id`
(step 9), then deploy `krixis-worker`.

**Problem**: Messages land in `krixis-intake-dlq`.
**Solution**: Look for the log lines of `krixis-worker` with `"dead_letter": true`: the reason says what failed, such
as a repository with no entry in `KRIXIS_INTAKE_SETTINGS`. Fix it, then redeliver the webhook delivery from GitHub
rather than the message: it names the same run, and a run that already started drops it. A dead-letter queue with no
consumer keeps a message 4 days ([Dead letter queues]).

## Related

- [Specification: Ingress Worker and Queue](../specification.md#ingress-worker-and-queue): the queue, the consumer, its
  retries and where a run gets its scope.
- [Specification: Triggers and Authorization](../specification.md#triggers-and-authorization): the order of the
  checks, who may start a run, and the statuses.
- [Specification: `run_id`](../specification.md#run_id): how a trigger names its run.
- [Set up the GitHub App and the fork][how-to: GitHub App].
- [Shut off the factory][how-to: shut off]: turn the kill switch on, and back off.
- [Specification: Run Index](../specification.md#run-index): the fields of the row, and how the Worker writes it.

[#16]: https://github.com/mechanema/krixis/issues/16
[#20]: https://github.com/mechanema/krixis/issues/20
[#74]: https://github.com/mechanema/krixis/issues/74
[how-to: GitHub App]: set-up-github-app-and-fork.md
[how-to: shut off]: shut-off-the-factory.md
[Configure Queues]: https://developers.cloudflare.com/queues/configuration/configure-queues/
[D1: migrations]: https://developers.cloudflare.com/d1/reference/migrations/
[Dead letter queues]: https://developers.cloudflare.com/queues/configuration/dead-letter-queues/
[GitHub: collaborators]: https://docs.github.com/en/rest/collaborators/collaborators#get-repository-permissions-for-a-user
[GitHub: creating webhooks]: https://docs.github.com/en/webhooks/using-webhooks/creating-webhooks
[GitHub: generating a JWT]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app
[GitHub: installing your own GitHub App]: https://docs.github.com/en/apps/using-github-apps/installing-your-own-github-app
[GitHub: managing private keys]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps
[GitHub: public or private App]: https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/making-a-github-app-public-or-private
[GitHub: registering a GitHub App]: https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app
[Workers: custom domains]: https://developers.cloudflare.com/workers/configuration/routing/custom-domains/
[Workers: environment variables]: https://developers.cloudflare.com/workers/configuration/environment-variables/
[Workers: limits]: https://developers.cloudflare.com/workers/platform/limits/#environment-variables
[Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/
[Workers: Web Crypto]: https://developers.cloudflare.com/workers/runtime-apis/web-crypto/
[Wrangler: automatic provisioning]: https://developers.cloudflare.com/workers/wrangler/configuration/#automatic-provisioning
[Wrangler: D1 commands]: https://developers.cloudflare.com/d1/wrangler-commands/
[Wrangler: KV commands]: https://developers.cloudflare.com/kv/reference/kv-commands/
[Wrangler: queues]: https://developers.cloudflare.com/workers/wrangler/commands/queues/
[Wrangler: secret put]: https://developers.cloudflare.com/workers/wrangler/commands/workers/#secret-put
[Wrangler: secrets configuration]: https://developers.cloudflare.com/workers/wrangler/configuration/#secrets-configuration-property
