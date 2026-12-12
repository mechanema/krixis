# How-to Guides

How-to guides are **task-oriented**: they show you how to accomplish specific goals with Krixis. They assume you
already know the basics from the [tutorial](../tutorials/getting-started.md).

## Available Guides

- [Check your changes before a pull request](check-your-changes.md)
- [Run an intent locally](run-an-intent-locally.md): one run from triage to the patch with `krixis run --local`, with
  no Cloudflare and no network
- [Replay the reference set](replay-the-reference-set.md): replay a reference set with `krixis replay --local`, read the
  metrics of the evaluation harness, and add a case
- [Set up the GitHub App and the fork](set-up-github-app-and-fork.md): the deployment checklist of the factory's GitHub
  App, its private key, its forks and the rulesets that require a human approval
- [Set up the ingress and the intake queue](set-up-the-ingress-and-the-intake-queue.md): the deployment checklist of
  the `krixis-ingress` Worker, its role lookup App, its webhook and the queue that starts each run
- [Lock the audit trail](lock-the-audit-trail.md): the bucket lock and the lifecycle rules of the R2 bucket, one
  retention per data kind, and what keeps logs and traces short
- [Shut off the factory](shut-off-the-factory.md): turn the global kill switch on, wait until every run is suspended,
  cut the credentials of the factory, and turn it back on
- [Check the sandbox Container under wrangler dev](check-the-sandbox-container.md): start the sandbox in a local Docker
  engine, run the smoke probes through the agent, build a Rust fixture offline with the toolchain of the image, and see
  that a request to the internet gets no answer
- [Deploy the factory](deploy-the-factory.md): the order of the deployment on one Cloudflare account, from the plan to
  the label on a test repository, the checks of phase 2, and the results of the run of issue #87

## What's a How-to Guide?

How-to guides solve a specific real-world problem. Unlike tutorials, which teach, how-to guides assume you know what
you want to do and only need the steps.
