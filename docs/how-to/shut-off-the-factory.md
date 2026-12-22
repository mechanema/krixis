# How to Shut Off the Factory

## Overview

Use this guide to stop every run of Krixis at once: when a run misbehaves, when a credential may have leaked, or when
an alert of the factory fires and you need time to look. It turns on the global kill switch, waits until every run is
`Suspended`, then cuts the credentials of the factory. It ends with how to turn the factory back on.

The kill switch is the key `state` of one Workers KV namespace, which both Workers bind as `KILL_SWITCH`
(issue [#16]). Only the value `off` lets work through: any other value, a missing key, or a namespace that cannot be
read stops it. While the switch is on:

- `krixis-ingress` drops every delivery, so no run starts and no comment resumes a run;
- each run holds its next model, Decision Model and GitHub call, and moves to `Suspended`;
- the cron jobs keep running: they only read, and report.

The design is in the specification, sections [Kill Switch](../specification.md#kill-switch) and
[Audit Job, Stuck-Run Detector and Kill Switch](../specification.md#audit-job-stuck-run-detector-and-kill-switch).

## Prerequisites

- Wrangler 4.170.0, the version that the Makefile pins (`WRANGLER_VERSION`), logged in to the Cloudflare account of the Workers,
  and a deployment whose `wrangler.jsonc` files set the `id` of the kill switch namespace
  ([Set up the ingress and the intake queue][how-to: ingress], step 8).
- The owner of the factory's GitHub App, to suspend its installations and replace its private key.
- Access to the AI Gateway of the factory and to the account of each LLM provider.

## Steps

The order matters: stop the runs first, then cut the credentials. A run whose credential is cut while it still runs
fails its calls and escalates; a suspended run waits, and resumes where it stopped.

### 1. Turn the Kill Switch On

From `crates/krixis-worker`, write any value but `off` to the key:

```shell
npx wrangler@4.170.0 kv key put state on --binding KILL_SWITCH --remote
```

Always pass `--remote`: without it, Wrangler may write to the local simulation of the namespace
([Wrangler: KV commands]).

### 2. Wait Until Every Run Is Suspended

A change of a KV key takes 60 seconds or more to reach every location ([Workers KV: how KV works]), and each Worker
caches a read for 60 seconds. Wait two minutes, then check Workers Logs ([Workers Logs]):

- each delivery of `krixis-ingress` logs `"outcome": "dropped"` with the reason `the kill switch is on`;
- each run that was active logs `the run is now Suspended` from `krixis-worker`.

A run that waits for a human stays in `AwaitingHuman`: it sends nothing. If its deadline passes while the switch is on,
it moves to `Suspended` instead of closing.

### 3. Suspend the Installations of the GitHub App

With the JWT of the factory's GitHub App ([GitHub: App JWT]), list its installations, then suspend each one
([GitHub: suspend an installation]):

```shell
curl --header "Authorization: Bearer $JWT" --header "Accept: application/vnd.github+json" \
  https://api.github.com/app/installations
curl --request PUT --header "Authorization: Bearer $JWT" --header "Accept: application/vnd.github+json" \
  https://api.github.com/app/installations/<installation_id>/suspended
```

A suspended App cannot reach the resources of that account. The write audit job logs each suspended installation and
raises no alert for it.

If the private key of the App may have leaked, generate a new key, then delete the old one, under **Developer
settings**, **GitHub Apps**, the App, **Edit**, then **Key pairs** ([GitHub: managing private keys]). GitHub asks for a
new key before it deletes the last one, and a key never expires on its own.

### 4. Cut the Model Credentials

- **The AI Gateway token**, the `AI_GATEWAY_TOKEN` secret of `krixis-worker`: a Cloudflare API token with the AI
  Gateway `Run` permission ([AI Gateway: authentication]). Delete it where the API tokens of the account are managed.
  The AI Gateway documentation says nothing on revoking it, so check that a request with it now fails.
- **The LLM provider keys** that AI Gateway stores (BYOK): revoke each one at its provider.
- **The Decision Model keys**, once a provider is set (issue [#50]): revoke each one at its provider.

### 5. Replace Every Secret Before Turning the Factory Back On

Treat every secret as leaked. Generate new values, and store each one with `wrangler secret put`, from the directory of
its Worker. These are the entries of `secrets.required` in the two `wrangler.jsonc` files:

| Worker           | Secret                        | New value                                                                     |
| ---------------- | ----------------------------- | ----------------------------------------------------------------------------- |
| `krixis-worker`  | `AI_GATEWAY_TOKEN`            | A new token of the AI Gateway (step 4).                                       |
| `krixis-worker`  | `GITHUB_APP_PRIVATE_KEY`      | The new key of the factory's App (step 3), converted to PKCS#8.               |
| `krixis-ingress` | `GITHUB_WEBHOOK_SECRET`       | A new random secret, set on the webhook of each managed repository too.       |
| `krixis-ingress` | `ROLE_LOOKUP_APP_PRIVATE_KEY` | A new key of the role lookup App, converted to PKCS#8, the old key deleted.   |

The conversions are in [Set up the GitHub App and the fork][how-to: GitHub App] and
[Set up the ingress and the intake queue][how-to: ingress].

## Turn the Factory Back On

1. Make sure step 5 is done: a secret that leaked must not come back.

2. Unsuspend each installation that step 3 suspended, the same way:

    ```shell
    curl --request DELETE --header "Authorization: Bearer $JWT" --header "Accept: application/vnd.github+json" \
      https://api.github.com/app/installations/<installation_id>/suspended
    ```

3. From `crates/krixis-worker`, turn the switch off:

    ```shell
    npx wrangler@4.170.0 kv key put state off --binding KILL_SWITCH --remote
    ```

Within about two minutes, each suspended run reads the switch again (every 60 seconds by default, its
`kill_switch_interval`), returns to the state it left and sends the call it held. A run that was waiting for a human
before its deadline passed gets a new deadline.

The ingress dropped every delivery while the switch was on. To start a run that someone asked for then, redeliver its
delivery from the **Recent Deliveries** of the webhook: it names the same run.

## Verify It Works

- In Workers Logs, query the `alert` field: no line with `krixis.kill_switch.unreadable` since you turned the switch
  off, and none with `krixis.audit.installation` for the installations you unsuspended.
- Apply `krixis/run` to an issue, as a login of the allow-list: the delivery gets `202`, as in
  [Set up the ingress and the intake queue][how-to: ingress].

## Troubleshooting

**Problem**: Deliveries still get `202` minutes after step 1.
**Solution**: The switch you wrote is not the one the Workers read. Check that both `wrangler.jsonc` files of the
deployment set the same `id` for `KILL_SWITCH`, and that you passed `--remote`. Read the key back with
`npx wrangler@4.170.0 kv key get state --binding KILL_SWITCH --remote`.

**Problem**: Deliveries get `503`, and their log line has `"alert": "krixis.kill_switch.unreadable"`.
**Solution**: The Worker cannot read the namespace: its binding is missing, or names another namespace. The switch
counts as on, so nothing runs. Fix the binding, then redeliver the deliveries you need.

**Problem**: A run stays `Suspended` after the switch is off.
**Solution**: Wait for its next check, `kill_switch_interval` after it was suspended. If its alarm was lost, post any
event to the run: each event sets the alarm again. The stuck-run detector also does it on its own: it reports each run
whose state has not changed for 30 minutes, every 15 minutes, and the report sets the alarm again (issue [#16]).

## Related

- [Specification: Kill Switch](../specification.md#kill-switch): where the switch lives, where it is read, and why.
- [Specification: Alerts](../specification.md#alerts): the alerts of the factory, and the query that routes them.
- [Set up the ingress and the intake queue][how-to: ingress]: where the kill switch namespace is created.
- [Set up the GitHub App and the fork][how-to: GitHub App].

[#16]: https://github.com/mechanema/krixis/issues/16
[#50]: https://github.com/mechanema/krixis/issues/50
[how-to: GitHub App]: set-up-github-app-and-fork.md
[how-to: ingress]: set-up-the-ingress-and-the-intake-queue.md
[AI Gateway: authentication]: https://developers.cloudflare.com/ai-gateway/configuration/authentication/
[GitHub: App JWT]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app
[GitHub: managing private keys]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps
[GitHub: suspend an installation]: https://docs.github.com/en/rest/apps/apps#suspend-an-app-installation
[Workers KV: how KV works]: https://developers.cloudflare.com/kv/concepts/how-kv-works/
[Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/
[Wrangler: KV commands]: https://developers.cloudflare.com/kv/reference/kv-commands/
