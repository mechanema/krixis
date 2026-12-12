// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Krixis command-line entry point.
//!
//! ```text
//! krixis                      prints the name and the version
//! krixis run --local <intent.json> --repo <dir> --config <config.json>
//!            --responses <responses.json> --sandbox host --out <dir>
//! krixis replay --local <set-dir> --sandbox host --out <dir>
//! ```
//!
//! Exit status of `krixis run`: 0 when the run stops at a patch that passes the final diff gate,
//! 1 when it stops otherwise (escalated, closed, or a patch that fails the gate), 2 when it cannot
//! run (command line, inputs, files).
//!
//! Exit status of `krixis replay`: 0 when every measured verdict agrees with its label and every
//! audit trail verifies, 1 otherwise, 2 when the replay cannot run (command line, reference set,
//! output directory, a case that cannot run).

use core::error::Error;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use krixis::eval::{EvalError, REPORT_FILE, ReferenceSet, Report, replay};
use krixis::local::{HostSandbox, Inputs, LocalError, Outcome, OutputDir, Stop, run_local};

/// The command line.
#[derive(Debug, Parser)]
#[command(
    name = "krixis",
    version,
    about = "Krixis, an agentic software factory"
)]
struct Cli {
    /// What to do. With none, print the name and the version.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run one intent from triage to the patch.
    Run(RunArgs),
    /// Replay a reference set, each case from triage to the patch, and report the metrics of the
    /// evaluation harness.
    Replay(ReplayArgs),
}

/// The arguments of `krixis run`.
#[derive(Debug, Args)]
struct RunArgs {
    /// Run on this machine, without Cloudflare: recorded model responses, the mock decider and the
    /// sandbox agent in process. The only mode that exists.
    #[arg(long, required = true)]
    local: bool,
    /// The intent of the run.
    #[arg(value_name = "INTENT_JSON")]
    intent: PathBuf,
    /// The repository to copy into the workspace. It is never changed.
    #[arg(long, value_name = "DIR")]
    repo: PathBuf,
    /// The local configuration: the requester, the run config and the settings of the loop.
    #[arg(long, value_name = "CONFIG_JSON")]
    config: PathBuf,
    /// The recorded Anthropic Messages responses, a JSON array, in the order of the model calls.
    #[arg(long, value_name = "RESPONSES_JSON")]
    responses: PathBuf,
    /// Where the commands of the agents run. `host`: on this machine, with no isolation.
    #[arg(long, value_enum)]
    sandbox: SandboxKind,
    /// The output directory: the artifacts, the run storage and the run index.
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
}

/// The arguments of `krixis replay`.
#[derive(Debug, Args)]
struct ReplayArgs {
    /// Replay on this machine, without Cloudflare: the recorded responses of each case, the mock
    /// decider and the sandbox agent in process. The only mode that exists.
    #[arg(long, required = true)]
    local: bool,
    /// The reference set: a directory that holds set.json.
    #[arg(value_name = "SET_DIR")]
    set: PathBuf,
    /// Where the commands of the agents run. `host`: on this machine, with no isolation.
    #[arg(long, value_enum)]
    sandbox: SandboxKind,
    /// The output directory: the runs of the set, in the layout of `krixis run --local`, and the
    /// report.
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
}

/// Where the commands of the agents run.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum SandboxKind {
    /// The sandbox agent in the krixis process, on a temporary copy of the repository. No
    /// isolation: the allowed commands run on this machine, as you.
    Host,
}

/// The warning of `--sandbox host`, on standard error before the run starts.
const NO_ISOLATION: &str = "\
warning: --sandbox host gives no isolation. The commands of the agents that the policy checks
allow run on this machine, as your user, with your PATH, HOME, CARGO_HOME and RUSTUP_HOME. They
start in a temporary copy of the repository, but they can read any file your user can, reach the
network, and run the code of the repository: cargo build, test and run do. What they print is
kept in the run storage. The recorded responses decide which commands run: use only responses
you trust.
";

fn main() -> ExitCode {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        print(&format!(
            "{} {}\n",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION")
        ));
        return ExitCode::SUCCESS;
    };
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .init();
    match command {
        Command::Run(args) => match run(&args) {
            Ok(outcome) => {
                print(&summary(&outcome, &OutputDir::new(&args.out)));
                if outcome.passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprint(&format!("error: {}\n", chain(&error)));
                ExitCode::from(2)
            }
        },
        Command::Replay(args) => match replay_set(&args) {
            Ok(report) => {
                print(&report.summary());
                print(&format!(
                    "report: {}\n",
                    args.out.join(REPORT_FILE).display()
                ));
                if report.agrees() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprint(&format!("error: {}\n", chain(&error)));
                ExitCode::from(2)
            }
        },
    }
}

/// Reads the reference set and checks every case, then replays it.
fn replay_set(args: &ReplayArgs) -> Result<Report, EvalError> {
    let set = ReferenceSet::read(&args.set)?;
    match args.sandbox {
        SandboxKind::Host => eprint(NO_ISOLATION),
    }
    replay(&set, &OutputDir::new(&args.out))
}

/// Reads the inputs, starts the sandbox and runs.
fn run(args: &RunArgs) -> Result<Outcome, LocalError> {
    let inputs = Inputs::read(&args.intent, &args.config, &args.responses)?;
    match args.sandbox {
        SandboxKind::Host => eprint(NO_ISOLATION),
    }
    let sandbox = HostSandbox::start(&args.repo)?;
    run_local(&inputs, &sandbox, &OutputDir::new(&args.out))
}

/// What the run did, for standard output.
fn summary(outcome: &Outcome, out: &OutputDir) -> String {
    let run = &outcome.run_id;
    let mut lines = Vec::new();
    match &outcome.stop {
        Stop::Patch {
            iteration,
            key,
            final_diff,
        } => {
            lines.push(format!(
                "run {run} stopped after the patch of iteration {iteration}, before the hard gates"
            ));
            lines.push(format!("final diff gate: {:?}", final_diff.outcome));
            if let Some(reason) = &final_diff.reason {
                lines.push(format!("  {reason}"));
            }
            lines.push(format!("patch: {}", out.artifact(key).display()));
        }
        Stop::Ended => lines.push(format!(
            "run {run} ended in {:?} before a patch",
            outcome.phase
        )),
        Stop::Waiting => lines.push(format!(
            "run {run} waits in {:?}, for an event that a local run never sends",
            outcome.phase
        )),
    }
    for failure in &outcome.failures {
        lines.push(format!(
            "failed: command {} attempt {}: {}",
            failure.command, failure.attempt, failure.message
        ));
    }
    lines.push(format!("artifacts: {}", out.run_dir(run).display()));
    let trail = &outcome.trail;
    let status = if trail.is_intact() {
        "intact"
    } else {
        "broken"
    };
    lines.push(format!(
        "audit trail: {} ({} records, {status})",
        out.audit_dir(run).display(),
        trail.head.length
    ));
    if !trail.gaps.is_empty() {
        lines.push(format!("  decision seq with no record: {:?}", trail.gaps));
    }
    for finding in &trail.findings {
        lines.push(format!("  {finding:?}"));
    }
    lines.push(format!("run storage: {}", out.state(run).display()));
    lines.push(format!("run index: {}", out.index().path(run).display()));
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// The message of `error` and of each of its sources.
fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Writes to standard output. A closed standard output is ignored.
fn print(text: &str) {
    let _ignored = io::stdout().lock().write_all(text.as_bytes());
}

/// Writes to standard error. A closed standard error is ignored.
fn eprint(text: &str) {
    let _ignored = io::stderr().lock().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::Cli;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }
}
