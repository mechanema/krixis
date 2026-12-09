# How to Check Your Changes Before a Pull Request

## Overview

Use this guide before you open a pull request on Krixis. It runs on your machine the checks that CI runs on the pull
request: the Git hooks of `.pre-commit-config.yaml` on every kind of file, and format, lint and tests on the Rust code.
Fixing a failure on your machine is faster than waiting for CI to report it.

## Prerequisites

- A clone of Krixis that builds. See the [tutorial](../tutorials/getting-started.md).
- [prek](https://prek.j178.dev/), 0.5.6 or later. The `minimum_prek_version` field of `.pre-commit-config.yaml` sets
  this version.
- hawkeye, for the license header hook. CI installs hawkeye 7.1.0.
- cargo-audit, for the dependency audit hook. This hook runs only when `Cargo.lock` changes.

## Steps

### 1. Install the Git Hooks

Install the hooks once per clone:

```shell
prek install --prepare-hooks
```

prek installs the `pre-commit` and `commit-msg` hooks, and prepares the environment of each hook. From now on, each
commit runs the checks on the staged files. The `commit-msg` hooks check the `Signed-off-by` trailer and the
[Conventional Commits](https://www.conventionalcommits.org/) format of the message.

### 2. Run the Hooks on Your Files

Run every hook on the files you changed:

```shell
prek run --files <file>...
```

To run them on every file of the repository, as the Prek workflow of CI does, use `make prek`. It runs `prek run -a`.

Some hooks fix the files they check: whitespace, end of file, line endings, license headers, TOML, YAML, Markdown, shell
scripts and Rust format. When one of them changes a file, it fails. Read the change with `git diff`, then run the same
command again until every hook passes.

### 3. Check the Rust Code

Check the format, run Clippy with warnings as errors, run the tests, then check the Wasm crates and their dependencies:

```shell
make lint
make test
make wasm-check
make wasm-deps
```

`make lint` runs `cargo fmt --all -- --check`, then
`cargo clippy --workspace --all-targets --all-features -- -D warnings`. If the format check fails, run `make fmt` to
format the code, then run `make lint` again.

`make lint` also applies the `clippy.toml` of `krixis-core` and `krixis-policy`: these crates read no clock, so a call to
`SystemTime::now` or `Instant::now` there fails it.

`make wasm-check` runs `cargo check --target wasm32-unknown-unknown` on the crates that the specification targets at
Wasm. It needs the target: install it once with `rustup target add wasm32-unknown-unknown`.

`make wasm-deps` fails when one of these crates depends, on `wasm32-unknown-unknown`, on a regex engine, a YAML parser
or a full HTTP client. The specification keeps them out of the Workers ("Rust as Wasm in a Worker").

### 4. Rebuild the Rubrics

If you changed a file under `rubrics/`, compile the rubrics again:

```shell
make rubrics
```

It validates each `rubrics/<gate>.yaml` and writes `rubrics/<gate>.json`, which the Workers embed. Commit both files.
`make test` fails when a JSON is not its compiled YAML, and names the files to rebuild. Never edit a JSON by hand.

### 5. Measure the Workers

If you changed a dependency or the code of a Worker, measure the size of the Workers:

```shell
make wasm-size
```

It builds `krixis-worker` and `krixis-ingress` with the build command of their `wrangler.jsonc` (`worker-build` 0.9.0,
`--release`), prints the size of each Wasm module and JavaScript shim, raw and gzip, and fails when a Wasm module is
above its budget. The specification sets the budgets ("Bundle size"). The first run installs `worker-build` 0.9.0 with
`cargo install`, and `worker-build` downloads wasm-bindgen, wasm-opt and esbuild into its cache. It runs no wrangler
command and calls no Cloudflare API.

### 6. Verify It Works

Every command above ends without an error:

- `prek run` shows `Passed` or `Skipped` for each hook. A hook is skipped when none of your files matches it.
- `make lint` prints no diff and no Clippy warning.
- `make test` ends with `test result: ok.` for each test target.
- `make wasm-check` ends with a line that starts with `Finished`.
- `make wasm-deps` prints one line per Wasm crate, and no error.
- `make rubrics` leaves `git status` with no change to a JSON you did not mean to change.
- `make wasm-size` prints a table of the Workers, and no error.

CI runs these checks on the pull request. The Prek workflow runs every hook on all files, except the three Rust hooks:
`cargo-fmt`, `cargo-clippy` and `cargo-audit`. The Rust CI workflow runs the format check, Clippy, the tests, the Wasm
check and the dependency check. Its job `Worker Bundle Size` runs `make wasm-size`, and writes the table to its job
summary.

## Troubleshooting

**Problem**: prek stops before it runs any hook, with an error that a newer version of prek is required.
**Solution**: Update prek to 0.5.6 or later, then run the command again.

**Problem**: The `commit-msg` hook rejects the commit because the `Signed-off-by` trailer is missing.
**Solution**: Commit with `git commit -s`. [CONTRIBUTING](../../CONTRIBUTING.md) explains the sign-off.

**Problem**: The license header hook fails because `hawkeye` is not found.
**Solution**: Install hawkeye. The hook calls the `hawkeye` command from your `PATH`.

**Problem**: `make test` fails in `krixis-rubrics` with "these compiled rubrics are not their compiled YAML".
**Solution**: Run `make rubrics`, read the change with `git diff rubrics/`, and commit the JSON with its YAML.

**Problem**: `make wasm-size` fails with "above its budget".
**Solution**: Find the dependency that grew the module with `cargo tree --target wasm32-unknown-unknown`. A budget
changes only with the specification, and its reason.

## Related

- [CONTRIBUTING](../../CONTRIBUTING.md): how to sign off your work and submit a pull request.
- [Build and run Krixis](../tutorials/getting-started.md): the Makefile targets used above.
