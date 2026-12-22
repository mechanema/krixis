---
adr: 0003
status: ✅ Accepted
deciders: Nicolas Lamirault
consulted:
informed:
date: 2026-12-02
spdx-license: Apache-2.0
---

# ADR-0003: Authorize Triggers at Ingress

## Context

Krixis turns an intent into a verified pull request. A GitHub issue is the main source of intents. Each run spends
budget (LLM, Decision Model and container time) and feeds the issue text to the agents.

The draft specification mentions "Auth/RBAC" but sets no rule. On a public repository anyone can open an issue or post a
comment. If every issue started a run, any stranger could spend the budget and put untrusted text in front of the
agents. The same holds for a run paused in `NEEDS_CLARIFICATION`: whoever answers resumes it and adds text that the
agents will read.

strands-factory authorizes every caller at ingress, outside the agent:

- Its GitHub mention poller checks the static allow-list (`allowed_authors`), then the people directory, then
  organization membership (`allowed_orgs`). Any one of them grants access, and every error denies.
- Empty lists grant nothing.
- Only the ingress functions can read the people directory, and its table name is not in the agent's configuration.
  Nothing the model runs can read or edit the allow-lists.
- It reads GitHub mentions by polling notifications, every five minutes by default, not through webhooks.

Krixis receives GitHub webhooks in a Worker. These facts shape the choice:

- GitHub signs each delivery with an HMAC hex digest of the payload, keyed with the webhook secret, in the
  `X-Hub-Signature-256` header. The value starts with `sha256=`. GitHub asks for a constant-time comparison. The
  `X-Hub-Signature` header uses SHA-1 and exists only for legacy purposes.
- `X-GitHub-Event` names the event. `X-GitHub-Delivery` is a GUID for the delivery. A manual redelivery keeps the same
  GUID, and GitHub suggests this header to protect against replays.
- The server should answer with a `2XX` within 10 seconds, or GitHub counts the delivery as failed. GitHub does not
  redeliver failed deliveries on its own.
- The `issues` event has a `labeled` action. Its payload carries `label`, `issue`, `repository` and `sender`. The
  `sender` is the account that triggered the event, and its `type` is `User`, `Bot` or `Organization`.
- In an organization, the Triage, Write, Maintain and Admin roles can apply labels, and the Read role cannot. The same
  page also lists a Moderate role that can. A repository owned by a personal account has only the owner and
  collaborators. Collaborators can manage labels, and there is no triage role.
- Issue templates can add labels to the issues they create. The documentation does not say which account then appears
  as the `sender` of the `labeled` event, nor whether the role of the person opening the issue matters.
- `GET /repos/{owner}/{repo}/collaborators/{username}/permission` returns `permission` and `role_name`. `permission`
  maps the maintain role to `write` and the triage role to `read`, so it cannot tell triage from read. `role_name` is a
  string that names the assigned role, custom roles included; GitHub's example shows `admin`. The response also carries
  `user.permissions` flags: `pull`, `triage`, `push`, `maintain` and `admin`. A GitHub App needs the "Metadata"
  repository permission (read) to call it.
- A binding grants a Worker a capability, such as access to a bucket. A Durable Object's `env` holds the bindings
  of the Worker that defines it.
- Any Worker with a producer binding can write to a queue. A queue can also be written over HTTP with a Cloudflare API
  token that has the "Queues Edit" permission.
- `workers-rs` v0.9.0 gives access to Worker secrets (`Env::secret`), variables (`Env::var`), KV (`Env::kv`), D1
  (`Env::d1`) and Secrets Store (`Env::secret_store`) bindings, and to the raw request body (`Request::bytes`). Secrets
  Store is in beta.

Related issues: the orchestrator runs in one Durable Object per run (#4). The agent loop may run in that Durable Object
(#5). The ingress Worker enqueues the intent, and the `run_id` is derived from the trigger (#20). Every GitHub write,
labels included, goes through one client limited to `managed_repositories` (#14). The factory acts through a GitHub App
and a fork (#15). A kill switch is checked at ingress (#16). The `NEEDS_CLARIFICATION` timeout belongs to the run state
machine (#19).

## Considered Options

1. **Trust GitHub roles alone.** A label starts the run. The ingress checks the signature and the label name, and relies
   on GitHub to let only triage and above apply labels.
2. **Comment command with allow-lists.** A comment such as `/krixis run`, or a mention of the bot, starts the run.
   The ingress authorizes the comment author with the strands-factory chain: static allow-list, people directory,
   organization membership.
3. **Label trigger, sender checked at ingress.** A label (`krixis/run`) starts the run. The ingress verifies the
   signature, then authorizes the sender of the label event: static allow-list, then the repository role read from the
   GitHub API. A comment from the requester or a maintainer resumes a paused run. The ingress is its own Worker, and
   only it holds the lists.
4. **Authorize in the run's Durable Object.** The ingress verifies the signature and enqueues every event. The run's
   Durable Object decides who may start or resume it.

## Pros and Cons

### 1. Trust GitHub roles alone

**Pros:**

- ✅ The simplest ingress: no API call and no list to maintain.
- ✅ GitHub enforces who can apply labels.

**Cons:**

- ❌ Anything holding a token that can apply labels also starts runs: GitHub Actions workflows, other GitHub Apps, and
  the factory's own App. The factory's App could trigger itself, and an injected agent could label other issues.
- ❌ Issue templates can add labels. If a template carries the trigger label, the documentation does not tell us who
  appears as the sender, so a stranger starting a run cannot be ruled out.
- ❌ "May triage" and "may spend the budget" become the same right, with no way to narrow it.
- ❌ No rule for resume: a comment carries no role guarantee.

### 2. Comment command with allow-lists

**Pros:**

- ✅ The strands-factory model, already used in production there.
- ✅ One surface for start and resume, and the command arrives with its context.

**Cons:**

- ❌ Every comment on every managed repository reaches the ingress, which must parse free text written by anyone to find
  a command.
- ❌ The people directory and organization membership add a store and API calls. Organization membership is wider than a
  role on one repository.
- ❌ An edited comment can change its text after it was accepted, unless edits are ignored.
- ❌ strands-factory polls notifications. Porting its chain to webhooks is new work, not reuse.

### 3. Label trigger, sender checked at ingress

**Pros:**

- ✅ Two independent checks: GitHub limits who can apply labels, and the ingress checks who did.
- ✅ The trigger is a structured event, not free text.
- ✅ A sender of type `Bot` passes only through the static allow-list, and the factory's own account never passes.
- ✅ A role on the repository is narrower than organization membership.
- ✅ The lists live in a Worker that the run code and the sandbox cannot reach.

**Cons:**

- ❌ One GitHub API call per trigger, inside GitHub's 10-second window. A GitHub error or a rate limit denies a
  legitimate trigger, and the person has to apply the label again.
- ❌ The ingress needs a GitHub credential to read roles.
- ❌ A second Worker to build and deploy.
- ❌ A repository owned by a personal account has no triage role. It relies on the static allow-list until the API
  answer there is confirmed.

### 4. Authorize in the run's Durable Object

**Pros:**

- ✅ The ingress stays trivial.
- ✅ The Durable Object already knows the requester and the phase of the run, which helps the resume rule.

**Cons:**

- ❌ Unauthorized events cross the queue and wake the orchestrator. A flood of issues fills the queue.
- ❌ If the agent loop runs in the Durable Object (#5), the code that runs agent tools has the bindings that hold the
  lists.
- ❌ It fails the acceptance criterion of #13: authorization runs in the ingress Worker.

## Decision

Accepted by the maintainer on 2026-12-02: option 3, a label trigger with the sender checked at ingress. The questions
that had a proposed default take it (see [Adopted defaults](#adopted-defaults)); the others stay open as
[follow-ups](#follow-ups).

The ingress Worker handles each GitHub delivery in this order. An error at any step denies, and nothing is enqueued.

1. Read the raw body as bytes. Verify `X-Hub-Signature-256` with the webhook secret, compared in constant time. Answer
   `401` to a missing or wrong signature, before any JSON parsing. Ignore the SHA-1 header.
2. Check the kill switch (#16).
3. Keep only the events Krixis uses, from `X-GitHub-Event` and `action`: `issues` with `labeled` and the label
   `krixis/run`, and `issue_comment` with `created`. Answer `2XX` and drop every other event.
4. Check that the repository is in `managed_repositories` (#14).
5. Deny when the sender is the factory's own GitHub App or bot account. The factory's GitHub client can apply labels and
   post comments, so an injected agent must never be able to start or resume a run.
6. Authorize the sender, as described below.
7. Enqueue the normalized intent with the requester's login, the rule that allowed it and the delivery id (#20). Answer
   `2XX`.

**Who may start a run.** The sender of the `labeled` event, checked in this order. Any one rule grants access.

1. The static allow-list of GitHub logins, in the ingress configuration. An empty list grants nothing.
2. The sender's role on the repository, from `GET /repos/{owner}/{repo}/collaborators/{username}/permission`. Read
   `role_name`, never `permission`. Accept the base roles Triage, Write, Maintain and Admin. Deny any other role, custom
   roles included. The exact `role_name` strings for these roles are not confirmed yet (see the follow-ups).

A sender whose `type` is `Bot` or `Organization` passes only through the static allow-list.

**Who may resume a paused run.** This ADR reads "intent author" as the requester: the person whose label started
the run. It is not the issue author, who can be anyone on a public repository. A `created` comment resumes the run when
its author is:

- the requester, or
- a maintainer: the Maintain or Admin role on the repository, or a login on the static maintainer list.

The ingress records the requester when it accepts a start, in a store bound only to the ingress Worker. At resume time,
the requester must still pass the rules that start a run, so a person who lost access cannot resume. Comments from
anyone else do not resume the run. Edited comments are ignored, so accepted text cannot change afterwards. The comment
body reaches the agents as untrusted input, like the issue body.

**Where the lists live.** The ingress runs as its own Worker, `krixis-ingress`. A Durable Object's `env` holds the
bindings of the Worker that defines it. An ingress inside the orchestrator Worker would give the run code the same
bindings. Only `krixis-ingress` binds:

- the webhook secret, as a Worker secret;
- the static allow-list and maintainer list, in its Worker configuration;
- the requester records, in a store of its own (D1);
- the GitHub credential that reads roles, with the "Metadata" permission (read) only;
- the producer side of the intake queue.

The orchestrator Worker, the run's Durable Object and the sandbox have none of these bindings. No Cloudflare API token
with "Queues Edit" reaches them, because such a token can publish to the queue over HTTP. The factory's GitHub App gets
no permission to change repository roles or collaborators, so an agent cannot grant a role to itself or to anyone.

**Schedules and commands.** A cron trigger has no outside caller. The operator defines it in the Worker configuration,
so it has no sender to check. How the command surface (CLI) authenticates is out of scope.

**Denied senders.** The ingress logs the denial and answers GitHub with `2XX`. It posts nothing on the issue, so a
denial costs no GitHub write and tells a stranger nothing.

### Adopted defaults

1. **Intent author** is the requester, not the issue author. A clarification from the issue author would reach the
   agents without review.
2. **Resume syntax:** any `created` comment by the requester or a maintainer resumes the run. There is no command
   syntax.
3. **Other roles:** the Moderate role and custom roles are denied.
4. **Repositories owned by a personal account** rely on the static allow-list until their `role_name` values are
   confirmed.
5. **Role lookup credential:** a separate GitHub App with only the "Metadata" permission (read), not a token minted
   from the factory's App (#15).
6. **Organization membership** is not a rule. The static allow-list and the repository role are enough.
7. **Denied senders** get no reaction and no comment.
8. **Issue templates** must not apply `krixis/run`, even though the sender check covers them.

### Follow-ups

These questions had no proposed default, or need a fact checked before implementation.

1. **Role values:** confirm the `role_name` strings GitHub returns for Triage, Write and Maintain, and for collaborators
   on a repository owned by a personal account. If they are not stable, read the `user.permissions` flags instead, with
   a missing flag counted as false.
2. **Label removal:** whether removing `krixis/run` cancels the run belongs to the run state machine (#19) and the
   kill switch (#16).
3. **Command surface:** how the CLI authenticates needs its own ADR.

Amended on 2026-12-02: the trigger label is `krixis/run`, and every factory label follows `krixis/<name>`.

## Consequences

### Positive

- ✅ A run starts only after two checks: GitHub's permission to apply labels, and the ingress check of the sender.
- ✅ Strangers, bots and the factory itself cannot start or resume a run, so they cannot spend the budget or add text to
  a paused run.
- ✅ The agents can neither read nor change who is allowed. The lists live in a Worker they cannot reach, and repository
  roles live on GitHub.
- ✅ The signature is checked before any parsing, so a forged payload never reaches the JSON parser.

### Negative

- ❌ A second Worker to build and deploy. The workspace table of #3 puts the ingress in `krixis-runs`; #3 must split
  it out as `krixis-ingress`.
- ❌ Each trigger costs one GitHub API call. When GitHub fails, new runs are denied.
- ❌ The ingress holds a GitHub credential and a store, which need rotation and backups.
- ❌ Repositories owned by a personal account depend on the static allow-list for now.

### Neutral

- ↔️ GitHub stays the source of truth for repository roles. The ingress reads them on each trigger and keeps no copy.
- ↔️ Deduplication and replay protection by delivery id belong to #20.
- ↔️ The kill switch (#16) is checked before authorization.

## References

- Krixis issues: [#3](https://github.com/mechanema/krixis/issues/3), [#4](https://github.com/mechanema/krixis/issues/4),
  [#5](https://github.com/mechanema/krixis/issues/5), [#13](https://github.com/mechanema/krixis/issues/13),
  [#14](https://github.com/mechanema/krixis/issues/14), [#15](https://github.com/mechanema/krixis/issues/15),
  [#16](https://github.com/mechanema/krixis/issues/16), [#19](https://github.com/mechanema/krixis/issues/19),
  [#20](https://github.com/mechanema/krixis/issues/20), [#25](https://github.com/mechanema/krixis/issues/25)
- strands-factory (commit `49a0576`):
  [architecture, trust boundaries](https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/docs/architecture.md#trust-boundaries),
  [security model](https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/docs/security.md),
  [decide who can use it](https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/docs/deploy.md#decide-who-can-use-it),
  [using strands-factory](https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/docs/using-strands-factory.md),
  [mention poller](https://github.com/strands-agents/devtools/blob/49a05764a8d3e55c4bb29694b454e8b0091f35aa/strands-factory/harness/src/strandly/ops/lambdas/mention_poller/handler.py)
- GitHub webhooks:
  [validating webhook deliveries](https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries),
  [delivery headers](https://docs.github.com/en/webhooks/webhook-events-and-payloads#delivery-headers),
  [`issues` event](https://docs.github.com/en/webhooks/webhook-events-and-payloads#issues),
  [`issue_comment` event](https://docs.github.com/en/webhooks/webhook-events-and-payloads#issue_comment),
  [respond within 10 seconds](https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks#respond-within-10-seconds),
  [use the `X-GitHub-Delivery` header](https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks#use-the-x-github-delivery-header),
  [handling failed deliveries](https://docs.github.com/en/webhooks/using-webhooks/handling-failed-webhook-deliveries)
- octokit/webhooks payload schema (not docs.github.com), `sender.type`:
  [v7.6.1 `user.schema.json`](https://github.com/octokit/webhooks/blob/v7.6.1/payload-schemas/api.github.com/common/user.schema.json)
- GitHub roles and permissions:
  [get repository permissions for a user](https://docs.github.com/en/rest/collaborators/collaborators#get-repository-permissions-for-a-user),
  [permissions required for GitHub Apps](https://docs.github.com/en/rest/authentication/permissions-required-for-github-apps),
  [repository roles for an organization](https://docs.github.com/en/organizations/managing-user-access-to-your-organizations-repositories/managing-repository-roles/repository-roles-for-an-organization),
  [permission levels for a personal account repository](https://docs.github.com/en/account-and-profile/setting-up-and-managing-your-personal-account-on-github/managing-user-account-settings/permission-levels-for-a-personal-account-repository),
  [syntax for issue forms](https://docs.github.com/en/communities/using-templates-to-encourage-useful-issues-and-pull-requests/syntax-for-issue-forms)
- Cloudflare: [bindings](https://developers.cloudflare.com/workers/runtime-apis/bindings/),
  [Durable Objects, get started](https://developers.cloudflare.com/durable-objects/get-started/),
  [configure Queues](https://developers.cloudflare.com/queues/configuration/configure-queues/),
  [publish to a queue via HTTP](https://developers.cloudflare.com/queues/examples/publish-to-a-queue-via-http/),
  [Worker secrets](https://developers.cloudflare.com/workers/configuration/secrets/),
  [Secrets Store with Workers](https://developers.cloudflare.com/secrets-store/integrations/workers/)
- workers-rs v0.9.0: [`env.rs`](https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/env.rs),
  [`request.rs`](https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/request.rs),
  [`durable.rs`](https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/durable.rs),
  [`secret_store.rs`](https://github.com/cloudflare/workers-rs/blob/v0.9.0/worker/src/secret_store.rs)
