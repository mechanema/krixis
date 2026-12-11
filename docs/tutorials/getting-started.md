# Tutorial: Build and Run Krixis

## What You'll Learn

- Get the Krixis source code.
- Build the `krixis` binary.
- Run the binary and its tests.

## What You'll Build

A local build of the `krixis` command-line tool, with its tests passing.

Krixis is at its start: the factory that turns an intent into a pull request is not complete yet. This tutorial gets
your machine ready for the work that follows.

## Prerequisites

- A Rust toolchain, 1.91 or later: workers-rs 0.9.0 needs it.
- Git, Make and Bash. The Makefile runs its recipes with Bash.
- Estimated time: 10 minutes.

## Step 1: Get the Source Code

Clone the repository into a `krixis` directory and enter it:

```shell
git clone https://github.com/mechanema/krixis.git krixis
cd krixis
```

Every command of this tutorial runs from this directory.

## Step 2: Build the Binary

Build Krixis with the Makefile:

```shell
make build
```

The `build` target runs `cargo build --workspace`. Cargo compiles every crate of the workspace and writes the
`krixis` binary to `target/debug/krixis`. The build ends with a line that starts with `Finished`.

## Step 3: Run the Binary

Run the binary you just built:

```shell
./target/debug/krixis
```

You should see its name and version:

```text
krixis 0.1.0
```

The version comes from `Cargo.toml`, so yours can be newer. With no command, the binary prints this line. Its commands,
`krixis run --local` and `krixis replay --local`, run an intent or a reference set on your machine: see
[Next Steps](#next-steps).

## Step 4: Run the Tests

Run the test suite:

```shell
make test
```

The `test` target runs `cargo test --workspace --all-features`. Each test target prints its tests, then a line that
starts with `test result: ok.`. Among them, the tests of the binary start it: `prints_name_and_version` checks the line
it prints, and the others run `krixis run --local` and `krixis replay --local` on fixtures. Their results show:

```text
running 9 tests
test prints_name_and_version ... ok
test run_needs_local ... ok
test replay_needs_local ... ok
test run_local_needs_an_explicit_sandbox ... ok
test run_local_refuses_github_writes ... ok
test run_local_stops_at_the_patch_and_writes_the_artifacts ... ok
test replay_local_exits_2_and_runs_nothing_when_the_output_holds_a_report ... ok
test replay_local_exits_1_when_a_measured_verdict_disagrees_with_its_label ... ok
test replay_local_writes_the_report_and_exits_0_when_every_label_agrees ... ok

test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.26s
```

The tests run in parallel, so their order and the time on the last line change from one run to the next.

## What You've Accomplished

You built Krixis from source, ran the binary and saw its tests pass. You have a clone that builds, and a Rust
toolchain that Krixis accepts.

## Next Steps

- [Check your changes before a pull request](../how-to/check-your-changes.md), to contribute.
- [Command-line interface](../reference/cli.md), for what the command does today and what is planned.
- [Architecture](../explanation/architecture.md), to understand what Krixis will become.
- [Run an intent locally](../how-to/run-an-intent-locally.md), to turn a fixture intent into a patch with
  `krixis run --local` ([#23]).
- [Replay the reference set](../how-to/replay-the-reference-set.md), to measure the gates on a reference set with
  `krixis replay --local` ([#34]).

## Troubleshooting

**Problem**: The build fails because the Rust toolchain is too old.
**Solution**: Check your version with `rustc --version`. Krixis needs 1.91 or later. If you installed Rust with
rustup, update it with `rustup update stable`.

**Problem**: `make` prints the list of targets and builds nothing.
**Solution**: Run `make` with a target, such as `make build`. With no target, the Makefile prints its help.

[#23]: https://github.com/mechanema/krixis/issues/23
[#34]: https://github.com/mechanema/krixis/issues/34
