// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The `krixis-sandbox-agent` binary: the HTTP server of the sandbox Container.

use std::io::{self, Write as _};
use std::process::ExitCode;

use krixis_sandbox_agent::cli::{self, Invocation};
use krixis_sandbox_agent::server;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .init();
    let invocation = match cli::parse(std::env::args().skip(1)) {
        Ok(invocation) => invocation,
        Err(err) => {
            tracing::error!(%err, "invalid command line");
            print(&format!("{err}\n\n{}", cli::USAGE));
            return ExitCode::from(2);
        }
    };
    match invocation {
        Invocation::Help => {
            print(cli::USAGE);
            ExitCode::SUCCESS
        }
        Invocation::Version => {
            print(&format!(
                "krixis-sandbox-agent {}\n",
                krixis_sandbox_agent::VERSION
            ));
            ExitCode::SUCCESS
        }
        Invocation::Probe {
            probe,
            address,
            timeout,
        } => {
            let report = probe.run(address, timeout);
            print(&format!("{report}\n"));
            ExitCode::from(report.exit_code())
        }
        Invocation::Serve(config) => {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::error!(%err, "cannot start the async runtime");
                    return ExitCode::FAILURE;
                }
            };
            match runtime.block_on(server::serve(*config)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!(%err, "sandbox agent failed");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Writes the output of a command to standard output. A closed standard output is ignored.
fn print(text: &str) {
    let _ignored = io::stdout().lock().write_all(text.as_bytes());
}
