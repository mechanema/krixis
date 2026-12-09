// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The ids of the context that the run keeps outside the conversation (issue #22).
//!
//! A tool output above the size threshold, and the log of a failed hard gate, are stored under the
//! prefix of the run, `runs/<run_id>/`. The model sees the id of each one, its key relative to that
//! prefix, and reads it back with `retrieve_context`:
//!
//! | Id                             | What it names                                      |
//! | ------------------------------ | -------------------------------------------------- |
//! | `context/output-<command>.txt` | The whole output of the tool call of `<command>`.  |
//! | `logs/<command>-<gate>.log`    | The whole log of the hard gate run by `<command>`. |
//!
//! `<command>` is the [`CommandId`] of the command that ran the tool call or the gate: the state
//! machine numbers the commands of a run from 1, and a retry keeps the id. So the id is derived
//! from the run and the call, and a crash replay of the call finds the same one.
//!
//! An id is model input. [`ContextRef::parse`] accepts only these two forms, written exactly as the
//! loop writes them, and the loop builds the key from the parsed parts and the run id: a model can
//! name no other key, and no key of another run.

use core::fmt;

use krixis_core::gate::HardGate;
use krixis_core::id::CommandId;

/// The longest id that [`ContextRef::parse`] reads, in bytes. The longest id the loop writes,
/// `logs/<u64::MAX>-format.log`, has 35.
pub const CONTEXT_ID_MAX_LEN: usize = 64;

/// The prefix of the id of a stored tool output.
const OUTPUT_PREFIX: &str = "context/output-";
/// The suffix of the id of a stored tool output.
const OUTPUT_SUFFIX: &str = ".txt";
/// The prefix of the id of a hard gate log.
const LOG_PREFIX: &str = "logs/";
/// The suffix of the id of a hard gate log.
const LOG_SUFFIX: &str = ".log";

/// A part of the context of a run that is stored outside the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextRef {
    /// The whole output of a tool call: `context/output-<command>.txt`.
    Output(CommandId),
    /// The whole log of a hard gate that failed: `logs/<command>-<gate>.log`.
    GateLog {
        /// The command that ran the gate.
        command: CommandId,
        /// The gate: [`HardGate::Format`], [`HardGate::Lint`] or [`HardGate::Tests`].
        gate: HardGate,
    },
}

/// An id that names no stored context. The text is the `tool_result` that the model reads: it
/// never quotes the id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "The id names no stored output. Copy it from the marker of a preview: \
     `context/output-<n>.txt` for a tool output, `logs/<n>-<gate>.log` for a hard gate log."
)]
pub struct ContextRefError;

impl ContextRef {
    /// The command that ran the tool call or the gate.
    #[must_use]
    pub const fn command(&self) -> CommandId {
        match self {
            Self::Output(command) | Self::GateLog { command, .. } => *command,
        }
    }

    /// Reads `id`, as the loop writes it and as a preview names it.
    ///
    /// # Errors
    ///
    /// Returns [`ContextRefError`] unless `id` is one of the two forms, written exactly as
    /// [`Display`](fmt::Display) writes it: a command id from 1 with no sign and no leading zero,
    /// and a gate that keeps a log, `format`, `lint` or `tests`.
    pub fn parse(id: &str) -> Result<Self, ContextRefError> {
        if id.len() > CONTEXT_ID_MAX_LEN {
            return Err(ContextRefError);
        }
        let reference = if let Some(rest) = id.strip_prefix(OUTPUT_PREFIX) {
            let digits = rest.strip_suffix(OUTPUT_SUFFIX).ok_or(ContextRefError)?;
            Self::Output(command(digits)?)
        } else if let Some(rest) = id.strip_prefix(LOG_PREFIX) {
            let stem = rest.strip_suffix(LOG_SUFFIX).ok_or(ContextRefError)?;
            let (digits, gate) = stem.split_once('-').ok_or(ContextRefError)?;
            Self::GateLog {
                command: command(digits)?,
                gate: logged_gate(gate)?,
            }
        } else {
            return Err(ContextRefError);
        };
        // The canonical form only: no sign, no leading zero, nothing that reads two ways.
        if reference.to_string() == id {
            Ok(reference)
        } else {
            Err(ContextRefError)
        }
    }
}

impl fmt::Display for ContextRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Output(command) => {
                write!(formatter, "{OUTPUT_PREFIX}{}{OUTPUT_SUFFIX}", command.0)
            }
            Self::GateLog { command, gate } => write!(
                formatter,
                "{LOG_PREFIX}{}-{}{LOG_SUFFIX}",
                command.0,
                gate_name(*gate)
            ),
        }
    }
}

/// A command id from 1, in decimal.
fn command(digits: &str) -> Result<CommandId, ContextRefError> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ContextRefError);
    }
    match digits.parse::<u64>() {
        Ok(0) | Err(_) => Err(ContextRefError),
        Ok(id) => Ok(CommandId(id)),
    }
}

/// The gate of a log: only the gates that run a command keep one.
fn logged_gate(name: &str) -> Result<HardGate, ContextRefError> {
    [HardGate::Format, HardGate::Lint, HardGate::Tests]
        .into_iter()
        .find(|gate| gate_name(*gate) == name)
        .ok_or(ContextRefError)
}

/// The name of `gate` in an id, as it serializes.
const fn gate_name(gate: HardGate) -> &'static str {
    match gate {
        HardGate::Format => "format",
        HardGate::Lint => "lint",
        HardGate::Tests => "tests",
        HardGate::SecretScan => "secret_scan",
        HardGate::FinalDiff => "final_diff",
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::gate::HardGate;
    use krixis_core::id::CommandId;
    use similar_asserts::assert_eq;

    use super::{CONTEXT_ID_MAX_LEN, ContextRef, ContextRefError, gate_name};

    #[test]
    fn each_id_reads_back_as_it_is_written() {
        let references = [
            ContextRef::Output(CommandId(1)),
            ContextRef::Output(CommandId(u64::MAX)),
            ContextRef::GateLog {
                command: CommandId(17),
                gate: HardGate::Tests,
            },
            ContextRef::GateLog {
                command: CommandId(u64::MAX),
                gate: HardGate::Format,
            },
        ];

        for reference in references {
            let id = reference.to_string();
            assert!(id.len() <= CONTEXT_ID_MAX_LEN, "{id} should fit the limit");
            assert_eq!(ContextRef::parse(&id), Ok(reference));
        }
        assert_eq!(
            ContextRef::Output(CommandId(12)).to_string(),
            "context/output-12.txt"
        );
        assert_eq!(
            ContextRef::GateLog {
                command: CommandId(9),
                gate: HardGate::Lint
            }
            .to_string(),
            "logs/9-lint.log"
        );
    }

    #[test]
    fn ids_that_are_not_written_exactly_as_the_loop_writes_them_are_refused() {
        for id in [
            "",
            "context/output-.txt",
            "context/output-0.txt",
            "context/output-012.txt",
            "context/output-+12.txt",
            "context/output--12.txt",
            "context/output-12",
            "context/output-12.txt ",
            " context/output-12.txt",
            "context/output-12.txt/../../audit/x",
            "../context/output-12.txt",
            "context/patch-1.patch",
            "context/output-18446744073709551616.txt",
            "runs/krixis-a/context/output-12.txt",
            "logs/12-secret_scan.log",
            "logs/12-final_diff.log",
            "logs/12-Tests.log",
            "logs/12-tests",
            "logs/12tests.log",
            "logs/-tests.log",
            "logs/12-tests-tests.log",
            "audit/krixis-a/decisions/1-triage.json",
            "CONTEXT/OUTPUT-12.TXT",
        ] {
            assert_eq!(
                ContextRef::parse(id),
                Err(ContextRefError),
                "{id:?} should be refused"
            );
        }
        let long = format!("context/output-1{}.txt", "0".repeat(CONTEXT_ID_MAX_LEN));
        assert_eq!(ContextRef::parse(&long), Err(ContextRefError));
    }

    #[test]
    fn the_error_never_quotes_the_id() {
        let id = "context/output-AKIA-a-secret.txt";

        let error = ContextRef::parse(id).expect_err("the id should be refused");

        assert!(!error.to_string().contains("AKIA"), "{error}");
    }

    #[test]
    fn gate_names_are_their_serialized_names() {
        for gate in HardGate::SANDBOX.into_iter().chain([HardGate::FinalDiff]) {
            let json = serde_json::to_string(&gate).expect("a gate should serialize");
            assert_eq!(json, format!("\"{}\"", gate_name(gate)));
        }
    }
}
