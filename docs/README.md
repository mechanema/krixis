# Krixis Documentation

Krixis is an agentic software factory in Rust on Cloudflare that turns an intent into a verified pull request. This
documentation follows the [Diátaxis framework](https://diataxis.fr/), which organizes content by what you need right
now.

Krixis requires a Rust toolchain (1.91 or later, which workers-rs 0.9.0 needs) to build it. The factory on Cloudflare is
not complete yet: today `krixis run --local` takes an intent from triage to the patch on your machine, with recorded
model responses, and `krixis replay --local` replays a reference set that way and reports the metrics it measures. The
[specification](specification.md) describes the target design, and the [roadmap](roadmap.md) orders the work.

## Where to Start

| I want to...                      | Go to                       |
| --------------------------------- | --------------------------- |
| Learn Krixis from scratch         | [Tutorials](tutorials/)     |
| Accomplish a specific task        | [How-to Guides](how-to/)    |
| Look up commands, fields or rules | [Reference](reference/)     |
| Understand how and why it works   | [Explanation](explanation/) |

## Tutorials

Step-by-step lessons for learning Krixis.

- [Build and run Krixis](tutorials/getting-started.md) ← start here

## How-to Guides

Task-oriented guides for specific goals.

- [Check your changes before a pull request](how-to/check-your-changes.md)
- [Run an intent locally](how-to/run-an-intent-locally.md): one run from triage to the patch with `krixis run --local`,
  with no Cloudflare and no network
- [Replay the reference set](how-to/replay-the-reference-set.md): replay a reference set with `krixis replay --local`,
  read the metrics of the evaluation harness, and add a case
- [Set up the GitHub App and the fork](how-to/set-up-github-app-and-fork.md): the deployment checklist of the factory's
  GitHub App, its private key, its forks and the rulesets that require a human approval
- [Lock the audit trail](how-to/lock-the-audit-trail.md): the bucket lock and the lifecycle rules of the R2 bucket,
  one retention per data kind, and what keeps logs and traces short
- [Set up the ingress and the intake queue](how-to/set-up-the-ingress-and-the-intake-queue.md): the deployment
  checklist of the `krixis-ingress` Worker, its role lookup App, its webhook and the queue that starts each run
- [Shut off the factory](how-to/shut-off-the-factory.md): turn the global kill switch on, wait until every run is
  suspended, cut the credentials of the factory, and turn it back on
- [Check the sandbox Container under wrangler dev](how-to/check-the-sandbox-container.md): start the sandbox in a
  local Docker engine, run the smoke probes through the agent, build a Rust fixture offline with the toolchain of the
  image, and see that a request to the internet gets no answer
- [Deploy the factory](how-to/deploy-the-factory.md): the order of the deployment on one Cloudflare account, from the
  plan to the label on a test repository, the checks of phase 2, and the results of the run of issue #87

## Reference

Complete technical descriptions.

- [Command-line interface](reference/cli.md)
- [Specification](specification.md)

## Explanation

Concepts, architecture, and design decisions.

- [Architecture](explanation/architecture.md)
- [Roadmap](roadmap.md)

## Architecture Decision Records

- [Index of the records](adr/README.md)
- [ADR-0001: Host the Orchestrator in a Rust Durable Object](adr/0001-orchestrator-durable-object.md)
- [ADR-0002: Run the Agent Loop in the Control Plane and Keep LLM Keys Out of the Sandbox](adr/0002-agent-loop-in-control-plane.md)
- [ADR-0003: Authorize Triggers at Ingress](adr/0003-authorize-triggers-at-ingress.md)

---

*Documentation structured with [Diátaxis](https://diataxis.fr/)*
