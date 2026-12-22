# How to Set Up the GitHub App and the Fork

## Overview

Use this guide before Krixis runs on a repository on Cloudflare, even with GitHub writes off: each run reads the tarball
of its target commit through the App, and that read passes the check of `managed_repositories` (step 8). Krixis acts as
an outside contributor: it commits to a fork that it owns, and opens each pull request from that fork on the managed
repository. It authenticates as a GitHub App, with a token per write or read that reaches one repository. A human
approves every pull request: the App can neither approve nor bypass that approval.

This guide is the deployment checklist of issues [#15] and [#14]. Each step names the GitHub or Cloudflare documentation that its
settings come from. The design is in the specification, section
[Pull Requests from a Fork](../specification.md#pull-requests-from-a-fork).

Krixis checks every GitHub write against `managed_repositories` and a daily write cap per repository (issue [#14]),
which step 8 sets. It posts the question of a run and the notice of its end as comments on the issue. It reads the
tarball of the target commit of a run from the managed repository, commits the change to the fork, and opens the pull
request from the fork (issue [#7]). Its reads pass the same check of `managed_repositories`, and take no slot of the
cap.

## Prerequisites

- An account of the factory that owns the forks: an organization, such as `krixis-factory`. It must own no managed
  repository: Krixis refuses a fork owner that owns the managed repository.
- The owner or admin role on each managed repository, to install the App and create a ruleset.
- OpenSSL, to convert the private key.
- Wrangler 4.170.0, the version that the Makefile pins (`WRANGLER_VERSION`), logged in to the Cloudflare account of the
  `krixis-worker` Worker.

## Steps

### 1. Register the GitHub App

As an owner of the fork owner account, register a new GitHub App ([GitHub: registering a GitHub App]). Set:

| Setting                                   | Value          | Why                                                                                                                                                                        |
| ----------------------------------------- | -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Repository permission "Contents"          | Read and write | Write on the fork: the Git Data API and the sync of the fork. Read on the managed repositories: the base and the tarball of a run ([GitHub: permissions for GitHub Apps]). |
| Repository permission "Pull requests"     | Read and write | `POST /repos/{owner}/{repo}/pulls` on the managed repository, and the lookup of a pull request that a retry already opened.                                                |
| Repository permission "Issues"            | Read and write | The question and the notice, posted as issue comments, and the lookup of a comment that a retry already posted.                                                            |
| Repository permission "Metadata"          | Read-only      | Mandatory. It reads the fork and the rulesets of the base branch.                                                                                                          |
| Every other permission                    | No access      | Above all "Administration", which edits rulesets and branch protection, and "Workflows". Krixis needs no organization or account permission.                               |
| Webhook "Active"                          | Cleared        | The App only authenticates the factory. The webhook of the ingress has its own guide (see Related).                                                                        |
| "Where can this GitHub App be installed?" | Any account    | A private App installs only on the account that owns it ([GitHub: public or private App]), and the managed repositories belong to others.                                  |

A public App can be installed by anyone on their own repositories. Such an installation gives Krixis nothing to act on:
the ingress takes events from managed repositories only, and the client mints tokens only for the managed repository of
a run and its fork.

Note the **client ID** of the App, not its App ID: it is the `iss` claim of the App's JSON Web Token, and GitHub
recommends it ([GitHub: generating a JWT]).

The permissions of an App apply to every installation. The installation on the managed repositories also grants
"Contents" write, which Krixis never asks for there: it asks there for "Contents" read only, to read the base of a run,
the tarball of its target commit, and the gate file `.krixis/hard-gates.json` at that commit. Each token names the
permissions of its write or its read, and the client refuses a token that has more.

### 2. Convert the Private Key and Store It

1. In the settings of the App, generate a private key. GitHub downloads a PEM file in the PKCS#1 `RSAPrivateKey` format,
    and keeps only the public part ([GitHub: managing private keys]).

2. Check that the file matches the fingerprint that GitHub shows next to the key:

    ```shell
    openssl rsa -in app.private-key.pem -pubout -outform DER | openssl sha256 -binary | openssl base64
    ```

3. From `crates/krixis-worker`, convert the key to unencrypted PKCS#8 and store it as a Worker secret, in one pipe, so
    that no converted copy lands on disk:

    ```shell
    openssl pkcs8 -topk8 -nocrypt -in app.private-key.pem | npx wrangler@4.170.0 secret put GITHUB_APP_PRIVATE_KEY
    ```

    The Worker signs with the Web Crypto API of the Workers runtime, which supports RSASSA-PKCS1-v1_5
    ([Workers: Web Crypto]). Web Crypto imports an RSASSA-PKCS1-v1_5 private key as `pkcs8` or `jwk`, not as
    PKCS#1 ([W3C: Web Cryptography API]), and the Worker has no passphrase, hence `-nocrypt`. `wrangler secret put` reads a
    piped value ([Wrangler: secret put]).

4. Delete `app.private-key.pem`. If the secret is lost, generate a new key, store it, then delete the old key in the
    settings of the App.

A Worker secret is at most 5 KB ([Workers: limits]). A PKCS#8 PEM of a 2048-bit RSA key takes about 1.7 KB. To check
the size without storing the converted key, pipe the conversion to `wc -c`.

The key is a Worker secret, not a Secrets Store secret. A Worker secret reaches this Worker only, and `wrangler deploy`
fails when a secret of `secrets.required` is missing ([Wrangler: secrets configuration]). Secrets Store holds account
secrets, is in beta, and has one store per account ([Secrets Store: manage secrets]).

### 3. Set the Variables

Set two variables on the deployed `krixis-worker` Worker ([Workers: environment variables]):

| Variable               | Value                                                      |
| ---------------------- | ---------------------------------------------------------- |
| `GITHUB_APP_CLIENT_ID` | The client ID of the App, from step 1.                     |
| `KRIXIS_FORK_OWNER`    | The account that owns the forks, such as `krixis-factory`. |

The local `wrangler.jsonc` does not set them: their values belong to each deployment.

### 4. Create the Fork of Each Managed Repository

As an owner of the fork owner account, fork each managed repository ([GitHub: fork a repository]):

- **Owner**: the fork owner account.
- **Repository name**: keep the name of the managed repository. The client looks for `<fork owner>/<name>`.
- **Copy the DEFAULT branch only**: selected. The factory pushes its own branches. When the fork does not hold the
  target commit of a run, Krixis syncs this branch with the managed repository ([GitHub: sync a fork branch]) before it
  commits: a run that targets another branch fails its push.

Then, in the settings of the fork, under **Actions**, **General**, select **Disable actions**
([GitHub: Actions settings of a repository]). The factory pushes code that a model wrote to the fork: a workflow of the
fork would run it. Keep no secret, variable or deploy key in the fork.

You create the fork, not the App: creating a fork through the API needs the "Administration" permission (write) and an
installation on every repository of the destination account ([GitHub: create a fork]). Before each push, the client
reads the fork and checks that GitHub marks it as a fork of the managed repository.

### 5. Install the App on Both Accounts

Install the App twice ([GitHub: installing your own GitHub App]), each time with **Only select repositories**:

1. On the fork owner account: select the forks.
2. On each account that owns managed repositories: select the managed repositories.

A token reaches the repositories of one installation only. Krixis mints one per write, for one repository: the fork for
a commit, the managed repository for a pull request or a comment.

Select exactly the repositories of `managed_repositories` (step 8) on each account that owns managed repositories, and
exactly their forks on the fork owner account. GitHub grants a token only the repositories that its installation selects
([GitHub: installation tokens]), so a write that the check of Krixis misses fails at GitHub. When you add or remove a
managed repository, change the selection and the list together.

### 6. Require a Human Approval on Each Managed Repository

On each managed repository, under **Settings**, **Rules**, **Rulesets**, create a branch ruleset
([GitHub: creating rulesets for a repository]):

| Setting                                                          | Value                                                                    |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Enforcement status                                               | Active. A ruleset in Evaluate mode enforces nothing.                     |
| Bypass list                                                      | Empty, or human roles only. Never the App of Krixis.                     |
| Target branches                                                  | The default branch, and every branch that Krixis opens pull requests on. |
| Require a pull request before merging                            | Selected.                                                                |
| Required approvals                                               | 1 or more.                                                               |
| Dismiss stale pull request approvals when new commits are pushed | Selected.                                                                |
| Require approval of the most recent reviewable push              | Selected.                                                                |
| Require review from Code Owners                                  | Optional: selected when the repository has a `CODEOWNERS` file.          |

The rules come from [GitHub: available rules for rulesets], and a ruleset can let an App bypass it
([GitHub: about rulesets]). The App cannot give the approval: GitHub does not let the author of a pull request approve
it ([GitHub: required reviews]). It cannot remove the rule either: it has no "Administration" permission.

Use a ruleset, not classic branch protection. Before it opens a pull request, Krixis reads the active rules of the base
branch and the ruleset of each one ([GitHub: rules]), with the "Metadata" permission only. It opens the pull request only
when an active ruleset requires an approval and the App cannot bypass it. Reading classic branch protection needs the
"Administration" permission, which the App does not have, so Krixis cannot see it.

### 7. Hold the Workflows of Pull Requests from the Fork

On each managed repository, under **Settings**, **Actions**, **General**, set **Approval for running fork pull request
workflows from contributors** to **Require approval for all external contributors**
([GitHub: Actions settings of a repository], [GitHub: approving workflow runs from forks]).

A workflow triggered by a pull request from a fork gets no secret, and its `GITHUB_TOKEN` is read-only
([GitHub: secrets in Actions], [GitHub: pull_request event]). It still runs the code of the pull request: a human
approves the run first. Do not add a `pull_request_target` workflow that builds or runs the code of the pull request: it
runs in the context of the default branch of the base repository, with the secrets that its workflow uses
([GitHub: pull_request_target event]).

### 8. Set the Managed Repositories and the Daily Write Cap

The settings of the loop, the `KRIXIS_RUN_SETTINGS` variable of `krixis-worker`, hold them under `github`:

```json
{
  "github": {
    "managed_repositories": ["mechanema/krixis"],
    "daily_write_cap": 20
  }
}
```

| Field                  | Value                                                                                                                                                 |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `managed_repositories` | Each managed repository, as `owner/name`. Krixis compares them without case. Missing or empty, every write is denied.                                 |
| `daily_write_cap`      | The writes that each managed repository may take on one UTC day: comments, pushes to its fork and pull requests. 20 by default; 0 denies every write. |

Keep `managed_repositories` equal to the list of the ingress and to the selection of step 5.

The cap of each repository lives in the Durable Object of the `WRITE_CAP` binding, which `wrangler.jsonc` declares with
its SQLite storage. When a write takes the last slot of the day, or the cap denies one, Krixis logs a JSON line at error
level with `"alert": "krixis.write_cap.reached"`. Turn Workers Logs on for the Worker, and add a log-query alert on that
field to be notified by email, webhook or PagerDuty ([Workers Logs]).

## Verify It Works

- `npx wrangler@4.170.0 secret list`, from `crates/krixis-worker`, lists `GITHUB_APP_PRIVATE_KEY`, without its value.
- The page of each fork says that it is forked from its managed repository, and its Actions are disabled.
- In the settings of each account, the installation of the App lists only the selected repositories.
- On each managed repository, the ruleset is Active, its bypass list holds no App, and it requires at least one approval.
- Once the intent of a run names its repository and its issue, a run whose triage asks for a clarification posts its
  question as a comment on that issue, once, ending with a hidden `<!-- krixis-write run=... command=... -->` marker.
  The queue consumer of issue [#20] fills them; until then, deliver an intent with `repository` and `issue` through the
  development route `POST /dev/runs/<run_id>/events`.
- A write of a run on a repository outside `managed_repositories` fails with `CommandFailed`, and its error says
  `is not in managed_repositories`.
- A run that reaches `Publishing` pushes the branch `<run_id>` to the fork, with one commit on top of the target
  commit, and opens a pull request from `<fork owner>:<run_id>` on the managed repository. A retry finds both, and
  writes neither twice.

## Troubleshooting

**Problem**: A write fails with "the private key of the GitHub App is in PKCS#1, as GitHub hands it out".
**Solution**: The secret holds the file that GitHub downloaded. Store the converted key, as in step 2.

**Problem**: `wrangler deploy` fails and lists `GITHUB_APP_PRIVATE_KEY`.
**Solution**: The secret is not set on the Worker. `secrets.required` in `wrangler.jsonc` names it, so the deploy waits
for it. Follow step 2.

**Problem**: A push fails with "is not a fork" or "is a fork of".
**Solution**: The fork owner holds a repository of that name that is not the fork of the managed repository. Rename or
delete it, then fork again, as in step 4.

**Problem**: A write fails with GitHub answering HTTP 404 to the installation lookup.
**Solution**: The App is not installed on that repository. Add the repository to the installation, as in step 5.

**Problem**: A pull request stops with "no active ruleset on branch" or "can bypass every ruleset".
**Solution**: Create the ruleset of step 6, in Active mode, and remove the App from its bypass list.

**Problem**: A write fails with "managed_repositories is empty" or "is not in managed_repositories".
**Solution**: Add the repository to `managed_repositories`, as in step 8, and to the selection of step 5.

**Problem**: A write fails with "the daily write cap of ... is reached".
**Solution**: The repository took its writes of the day. Writes resume on the next UTC day. If the volume is expected,
raise `daily_write_cap`; if not, look for the run that writes too much.

**Problem**: A push fails with "does not hold commit ..., the base of the run, even after a sync".
**Solution**: The fork does not reach the target commit. Check that the default branch of the fork has not diverged from
the managed repository, and that the run targets the default branch.

**Problem**: A push fails with "points at commit ..., which does not hold the change of the run".
**Solution**: The fork has a branch named after the run that another change took. Krixis never moves it. Delete that
branch on the fork, or close the run.

**Problem**: A push fails with "the patch does not apply to the base commit".
**Solution**: A file of the change differs between the target commit and the tarball of the run, such as a file marked
`export-ignore` or `export-subst` in `.gitattributes`, or the base was set to another commit. The error names the
file.

**Problem**: A write fails with "cannot reach the daily write cap".
**Solution**: The `WRITE_CAP` binding or its class is missing from the deployed Worker. Deploy the `wrangler.jsonc` of
`crates/krixis-worker`, which declares both.

## Related

- [Specification: Pull Requests from a Fork](../specification.md#pull-requests-from-a-fork): why one token per write, who
  owns the fork, and how the private key is used.
- [Specification: Managed Repositories and Daily Write Cap](../specification.md#managed-repositories-and-daily-write-cap):
  the check point of every write, the cap, its alert, and what GitHub rejects.
- [Specification: Who Holds Which Credential](../specification.md#who-holds-which-credential).
- [Check your changes before a pull request](check-your-changes.md).

[#7]: https://github.com/mechanema/krixis/issues/7
[#14]: https://github.com/mechanema/krixis/issues/14
[#15]: https://github.com/mechanema/krixis/issues/15
[#20]: https://github.com/mechanema/krixis/issues/20
[GitHub: about rulesets]: https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets
[GitHub: Actions settings of a repository]: https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/managing-github-actions-settings-for-a-repository
[GitHub: approving workflow runs from forks]: https://docs.github.com/en/actions/how-tos/manage-workflow-runs/approve-runs-from-forks
[GitHub: available rules for rulesets]: https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets
[GitHub: create a fork]: https://docs.github.com/en/rest/repos/forks#create-a-fork
[GitHub: creating rulesets for a repository]: https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/creating-rulesets-for-a-repository
[GitHub: fork a repository]: https://docs.github.com/en/pull-requests/how-tos/work-with-forks/fork-a-repo
[GitHub: generating a JWT]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app
[GitHub: installation tokens]: https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app
[GitHub: installing your own GitHub App]: https://docs.github.com/en/apps/using-github-apps/installing-your-own-github-app
[GitHub: managing private keys]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps
[GitHub: permissions for GitHub Apps]: https://docs.github.com/en/rest/authentication/permissions-required-for-github-apps
[GitHub: public or private App]: https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/making-a-github-app-public-or-private
[GitHub: pull_request event]: https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#pull_request
[GitHub: pull_request_target event]: https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#pull_request_target
[GitHub: registering a GitHub App]: https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app
[GitHub: required reviews]: https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/reviewing-changes-in-pull-requests/approving-a-pull-request-with-required-reviews
[GitHub: rules]: https://docs.github.com/en/rest/repos/rules
[GitHub: secrets in Actions]: https://docs.github.com/en/actions/security-for-github-actions/security-guides/using-secrets-in-github-actions
[GitHub: sync a fork branch]: https://docs.github.com/en/rest/branches/branches#sync-a-fork-branch-with-the-upstream-repository
[Secrets Store: manage secrets]: https://developers.cloudflare.com/secrets-store/manage-secrets/
[W3C: Web Cryptography API]: https://www.w3.org/TR/WebCryptoAPI/#rsassa-pkcs1-operations-import-key
[Workers: environment variables]: https://developers.cloudflare.com/workers/configuration/environment-variables/
[Workers Logs]: https://developers.cloudflare.com/workers/observability/logs/workers-logs/
[Workers: limits]: https://developers.cloudflare.com/workers/platform/limits/#environment-variables
[Workers: Web Crypto]: https://developers.cloudflare.com/workers/runtime-apis/web-crypto/
[Wrangler: secret put]: https://developers.cloudflare.com/workers/wrangler/commands/workers/#secret-put
[Wrangler: secrets configuration]: https://developers.cloudflare.com/workers/wrangler/configuration/#secrets-configuration-property
