// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The context of the agents (issue #22): section 11 of the specification, "Agent Context".
//!
//! - A tool output above the size threshold, [`Settings::output_limit`], is stored under
//!   `runs/<run_id>/context/output-<command>.txt`. The conversation holds its preview,
//!   [`Settings::preview_limit`] bytes around a marker that names its id.
//! - The log of a hard gate that fails is stored under `runs/<run_id>/logs/<command>-<gate>.log`.
//!   The Coder gets its first [`FIRST_ERRORS`] errors, and the id of the whole log.
//! - `retrieve_context` reads a byte range of either one back, through
//!   [`ArtifactStore::get_range`]: the loop never reads a whole stored output again.
//!
//! What is stored is what the control plane received: the sandbox agent keeps the first
//! `stdout_limit` and `stderr_limit` bytes of each stream of a command, the first
//! `read_max_bytes` of a file, and refuses a patch above `diff_max_bytes`. A stream or a file that
//! the agent cut keeps its note in the stored text.
//!
//! The loop holds one large output at a time: it cuts the preview from a borrow, then moves the
//! text into the body of the write. Nothing here logs or traces a stored byte: a log line names
//! the key, the size and the error of the store, never the content (section 10, "Observability").
//!
//! [`Settings::output_limit`]: crate::Settings::output_limit
//! [`Settings::preview_limit`]: crate::Settings::preview_limit

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::{String, ToString};
use core::str;

use krixis_agent::tool::RetrieveContext;
use krixis_agent::{ContextRef, OutputLimit, ToolOutput};
use krixis_core::gate::HardGate;
use krixis_core::id::{CommandId, RunId};

use crate::layout;
use crate::orchestrator::Orchestrator;
use crate::ports::{ArtifactError, ArtifactStore, Stored};

/// The alert that the loop logs when R2 does not take a tool output or a hard gate log. The
/// model then reads the preview, and a marker that says that the rest is not stored.
pub const CONTEXT_ALERT: &str = "krixis.context.unstored";

/// How many errors of a failed hard gate the Coder gets: the first 10.
///
/// The first errors cause most of the rest: a compiler reports the errors that follow from an
/// earlier one, and a fix of the first ones changes the others. Ten errors fit in a few kilobytes,
/// and the whole log is one `retrieve_context` call away.
pub const FIRST_ERRORS: usize = 10;

/// The most lines of one error: the line that names it and the lines that follow, up to the next
/// blank line. 20 lines hold a compiler error with its code snippet and its notes, or a panic
/// with its assertion.
pub const ERROR_LINES: usize = 20;

/// The words that make a line of a gate log an error, compared without ASCII case as whole words:
/// `error` (a compiler, a linter), `failed` and `fail` (a test runner), `panicked` (a Rust test).
const ERROR_WORDS: [&str; 4] = ["error", "failed", "fail", "panicked"];

/// The longest header of a `retrieve_context` result, in bytes. The conversation keeps a range of
/// at most the threshold with its header whole: [`range_limit`].
pub(crate) const RANGE_HEADER_ROOM: usize = 256;

/// The bytes of a finding that its header takes, at most: the excerpt of a gate log gets the rest.
const FINDING_HEADER_ROOM: usize = 512;

/// A tool output or a hard gate log that R2 did not take. The loop reports it, and the host logs
/// [`CONTEXT_ALERT`] for it: its key, its size and the error, never its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unstored {
    /// The key that was not written, under `runs/<run_id>/`.
    pub key: String,
    /// The size of the output or the log, in bytes.
    pub bytes: usize,
    /// Why R2 did not take it: an [`ArtifactError`], which names the key and never the content.
    pub error: String,
}

/// The first errors of a gate log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Excerpt {
    /// The first line of the log, how the command ended, then the errors shown.
    pub(crate) text: String,
    /// How many errors are shown.
    pub(crate) shown: usize,
    /// How many errors the log names.
    pub(crate) total: usize,
}

impl<S, M, X, D, A, C, G, K, T, R, H> Orchestrator<'_, S, M, X, D, A, C, G, K, T, R, H>
where
    A: ArtifactStore,
{
    /// What the conversation holds of `output`, the output of the tool call that `command` ran:
    /// the output itself within the size threshold; otherwise its preview, once the whole output
    /// is stored under its key.
    ///
    /// A key that exists holds the output of an earlier attempt of the same command, which a crash
    /// cut before its result was stored. The write is skipped: a key is written once. A job is
    /// found again by its id, and a read or a diff runs again on the same workspace, so the bytes
    /// are the same. When the container restarted between the two attempts, the retry runs again
    /// on a new workspace: the key keeps the output of the first attempt, and the preview is the one
    /// of the retry.
    ///
    /// A store that fails loses no output silently: the model reads the preview, with a marker
    /// that says that the rest is not stored, and the loop reports it as [`Unstored`].
    pub(crate) async fn keep_or_store(
        &self,
        run: &RunId,
        command: CommandId,
        output: ToolOutput,
    ) -> (ToolOutput, Option<Unstored>) {
        if !self.settings.output_limit.exceeds(output.text()) {
            return (output, None);
        }
        let reference = ContextRef::Output(command);
        let size = output.text().len();
        let is_error = output.is_error();
        let stored = self.preview(
            output.text(),
            &format!(
                ". The whole output is stored as `{reference}`: read it with retrieve_context"
            ),
        );
        let unstored = self.preview(
            output.text(),
            ". The whole output could not be stored: only this preview is kept, and \
             retrieve_context cannot read the rest. Run a narrower command or read a smaller part \
             if you need it",
        );
        let (kept, failed) = match self.store(run, &reference, output.into_text(), size).await {
            Ok(()) => (stored, None),
            Err(failed) => (unstored, Some(failed)),
        };
        let output = if is_error {
            ToolOutput::failure(kept)
        } else {
            ToolOutput::success(kept)
        };
        (output, failed)
    }

    /// What the Coder reads of `gate`, a hard gate that failed with `log`: the first errors of the
    /// log, once the whole log is stored under its key. The key is written whatever the size of the
    /// log, so that the whole log of each failure stays with the run. A log that R2 does not take
    /// is reported as [`Unstored`].
    pub(crate) async fn gate_finding(
        &self,
        run: &RunId,
        command: CommandId,
        gate: HardGate,
        log: ToolOutput,
    ) -> (String, Option<Unstored>) {
        let reference = ContextRef::GateLog { command, gate };
        let size = log.text().len();
        let budget = self
            .settings
            .output_limit
            .max_bytes()
            .min(self.settings.context_limit.max_bytes())
            .saturating_sub(FINDING_HEADER_ROOM);
        let excerpt = first_errors(log.text(), budget);
        let (whole, failed) = match self.store(run, &reference, log.into_text(), size).await {
            Ok(()) => (
                format!(
                    "Its whole log, {size} bytes, is stored as `{reference}`: read it with \
                     retrieve_context."
                ),
                None,
            ),
            Err(failed) => (
                "Its whole log could not be stored: only what follows is kept.".to_owned(),
                Some(failed),
            ),
        };
        let shown = match (excerpt.shown, excerpt.total) {
            (_, 0) => "No line of the log names an error: its start and its end follow.".to_owned(),
            (shown, total) if shown == total => format!("Its {total} errors follow."),
            (shown, total) => format!("The first {shown} of its {total} errors follow."),
        };
        let finding = format!(
            "The {gate:?} hard gate failed. {whole} {shown}\n{}",
            excerpt.text
        );
        (finding, failed)
    }

    /// The preview of `text`, a text above the threshold: its first and last bytes around a marker
    /// that ends with `note`. It holds [`Settings::preview_limit`] bytes of `text` at most, and
    /// fewer when the marker would take it over the threshold, so that the conversation keeps the
    /// marker whole.
    ///
    /// [`Settings::preview_limit`]: crate::Settings::preview_limit
    fn preview(&self, text: &str, note: &str) -> String {
        let marker = format!(
            "\n[krixis: {0} of {0} bytes cut from this output{note}]\n",
            text.len()
        )
        .len();
        let room = self
            .settings
            .output_limit
            .max_bytes()
            .saturating_sub(marker);
        OutputLimit::new(self.settings.preview_limit.max_bytes().min(room))
            .cut_with(text, note)
            .into_owned()
    }

    /// Writes `text` under the key of `reference`, once.
    ///
    /// # Errors
    ///
    /// Returns the [`Unstored`] of a write that R2 refuses: the key, the size and the error only.
    async fn store(
        &self,
        run: &RunId,
        reference: &ContextRef,
        text: String,
        size: usize,
    ) -> Result<(), Unstored> {
        let key = layout::context(run, reference);
        match self.ports.artifacts.put(&key, text.into_bytes()).await {
            Ok(Stored::Created) => Ok(()),
            Ok(Stored::Existing) => {
                tracing::info!(%key, bytes = size, "the context of this call is already stored");
                Ok(())
            }
            Err(error) => {
                tracing::error!(alert = CONTEXT_ALERT, %key, bytes = size, %error,
                    "a tool output or a hard gate log was not stored");
                Err(Unstored {
                    key,
                    bytes: size,
                    error: error.to_string(),
                })
            }
        }
    }

    /// The result of `retrieve_context`: a range of a stored output of the run, at most the size
    /// threshold, after a header that says the range, the size and where to read on. The result is
    /// never stored again: the conversation keeps it whole, within [`range_limit`].
    ///
    /// The key is built from the parsed id and the run: the call reads nothing outside the context
    /// of its own run.
    ///
    /// # Errors
    ///
    /// Returns the [`ArtifactError`] of a store that fails: the attempt fails, and the retry rule
    /// of the state machine reads again. An id that names nothing, or an offset past the end, is a
    /// failed tool call that the model reads.
    pub(crate) async fn retrieve(
        &self,
        run: &RunId,
        read: &RetrieveContext,
    ) -> Result<ToolOutput, ArtifactError> {
        let reference = match read.reference() {
            Ok(reference) => reference,
            Err(error) => return Ok(ToolOutput::failure(error.to_string())),
        };
        let max = u64::try_from(self.settings.output_limit.max_bytes().max(1)).unwrap_or(u64::MAX);
        let length = read.length.unwrap_or(max).clamp(1, max);
        let key = layout::context(run, &reference);
        let Some(range) = self
            .ports
            .artifacts
            .get_range(&key, read.offset, length)
            .await?
        else {
            return Ok(ToolOutput::failure(format!(
                "`{reference}` is not stored in this run."
            )));
        };
        if range.bytes.is_empty() {
            return Ok(ToolOutput::failure(format!(
                "The offset {} is at or past the end of `{reference}`, which has {} bytes.",
                read.offset, range.size
            )));
        }
        let (skipped, text) = snap_to_characters(&range.bytes);
        let start = range.offset.saturating_add(skipped.0);
        let end = start.saturating_add(skipped.1);
        let next = if end >= range.size {
            "This is the end of the output.".to_owned()
        } else {
            format!("Read on from offset {end}.")
        };
        Ok(ToolOutput::success(format!(
            "[krixis: bytes {start} to {end} of the {} bytes of `{reference}`. {next}]\n{text}",
            range.size
        )))
    }
}

/// What the conversation keeps of a `retrieve_context` result: a range of the threshold at most,
/// and its header. Nothing is cut from it.
pub(crate) fn range_limit(threshold: OutputLimit) -> OutputLimit {
    OutputLimit::new(
        threshold
            .max_bytes()
            .max(1)
            .saturating_add(RANGE_HEADER_ROOM),
    )
}

/// The text of a range of stored UTF-8, snapped to whole characters: the continuation bytes at
/// its start and the cut character at its end are left out. Returns how many bytes were left out
/// at the start and how many are kept, with the text.
///
/// A range too short to hold a whole character keeps its bytes, with replacement characters, so
/// that each call moves the next offset on.
fn snap_to_characters(bytes: &[u8]) -> ((u64, u64), String) {
    let start = bytes
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0xC0) == 0x80)
        .count();
    let rest = bytes.get(start..).unwrap_or_default();
    let end = match str::from_utf8(rest) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => rest.len(),
    };
    let (start, end) = if end == 0 {
        (0, bytes.len())
    } else {
        (start, start + end)
    };
    let kept = bytes.get(start..end).unwrap_or_default();
    let count = |bytes: usize| u64::try_from(bytes).unwrap_or(u64::MAX);
    (
        (count(start), count(kept.len())),
        String::from_utf8_lossy(kept).into_owned(),
    )
}

/// The first errors of `log`, within `budget` bytes.
///
/// - The first line of the log says how the command ended: it comes first.
/// - An error is a line that holds one of [`ERROR_WORDS`], and the lines that follow it up to the
///   next blank line, [`ERROR_LINES`] lines at most. The next error starts after it.
/// - The first [`FIRST_ERRORS`] errors that fit the budget are shown, in order. The first one is
///   cut to the budget when it is longer.
/// - A log that names no error, such as the diff of a formatter in check mode, gives its start and
///   its end within the budget.
pub(crate) fn first_errors(log: &str, budget: usize) -> Excerpt {
    let mut lines = log.lines();
    let mut excerpt = Excerpt {
        text: lines.next().unwrap_or_default().to_owned(),
        shown: 0,
        total: 0,
    };
    // The error being read, and its number of lines.
    let mut current: Option<(String, usize)> = None;
    for line in lines {
        if let Some((error, count)) = current.as_mut()
            && !line.trim().is_empty()
            && *count < ERROR_LINES
        {
            error.push('\n');
            error.push_str(line);
            *count += 1;
            continue;
        }
        if let Some((error, _)) = current.take() {
            excerpt.push(&error, budget);
        }
        if is_error_line(line) {
            current = Some((line.to_owned(), 1));
        }
    }
    if let Some((error, _)) = current.take() {
        excerpt.push(&error, budget);
    }
    if excerpt.total == 0 {
        excerpt.text = OutputLimit::new(budget).cut(log).into_owned();
    }
    excerpt
}

impl Excerpt {
    /// Counts `error`, and shows it when it is one of the first and fits `budget`. The first
    /// error shown is cut to the budget when it is longer.
    fn push(&mut self, error: &str, budget: usize) {
        self.total += 1;
        if self.shown >= FIRST_ERRORS {
            return;
        }
        let room = budget.saturating_sub(self.text.len() + 2);
        if error.len() <= room {
            self.text.push_str("\n\n");
            self.text.push_str(error);
            self.shown += 1;
        } else if self.shown == 0 && room > 0 {
            self.text.push_str("\n\n");
            self.text.push_str(&OutputLimit::new(room).cut(error));
            self.shown += 1;
        }
    }
}

/// Whether `line` holds one of [`ERROR_WORDS`] as a whole word, without ASCII case.
fn is_error_line(line: &str) -> bool {
    line.split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .any(|word| {
            ERROR_WORDS
                .iter()
                .any(|error| word.eq_ignore_ascii_case(error))
        })
}

#[cfg(test)]
mod tests {
    use krixis_agent::OutputLimit;
    use similar_asserts::assert_eq;

    use krixis_agent::ContextRef;
    use krixis_core::gate::HardGate;
    use krixis_core::id::CommandId;

    use super::{
        ERROR_LINES, FIRST_ERRORS, RANGE_HEADER_ROOM, first_errors, is_error_line,
        snap_to_characters,
    };

    /// The log of `cargo test` with a compile error and a failed test, as the loop writes it.
    const CARGO_LOG: &str = "The command exited with code 101.
<stdout>
running 2 tests
test tests::greet_names_the_person ... FAILED
test tests::other ... ok

failures:

---- tests::greet_names_the_person stdout ----

thread 'tests::greet_names_the_person' panicked at src/lib.rs:10:5:
assertion `left == right` failed
  left: \"Hello\"
 right: \"Hello, Ada!\"

test result: FAILED. 1 passed; 1 failed; 0 ignored
</stdout>
<stderr>
warning: unused variable: `x`
 --> src/lib.rs:3:9

error[E0425]: cannot find value `y` in this scope
 --> src/lib.rs:4:5
  |
4 |     y
  |     ^ not found in this scope

</stderr>";

    #[test]
    fn error_words_match_whole_words_without_case() {
        for line in [
            "error[E0425]: cannot find value",
            "error: unused variable",
            "test tests::a ... FAILED",
            "thread 'a' panicked at src/lib.rs:1:1:",
            "--- FAIL: TestGreet (0.00s)",
            "  12:5  Error  'x' is never used",
        ] {
            assert!(is_error_line(line), "{line:?} should be an error");
        }
        for line in [
            "warning: unused variable",
            "test result: ok. 0 errors",
            "failures:",
            "AssertionError raised",
            "fn error_handling() {}",
            "Diff in src/lib.rs:1:",
        ] {
            assert!(!is_error_line(line), "{line:?} should not be an error");
        }
    }

    #[test]
    fn the_coder_gets_how_the_command_ended_then_each_error_with_its_lines() {
        let excerpt = first_errors(CARGO_LOG, 4_096);

        assert_eq!(excerpt.total, 4);
        assert_eq!(excerpt.shown, 4);
        assert_eq!(
            excerpt.text,
            "The command exited with code 101.

test tests::greet_names_the_person ... FAILED
test tests::other ... ok

thread 'tests::greet_names_the_person' panicked at src/lib.rs:10:5:
assertion `left == right` failed
  left: \"Hello\"
 right: \"Hello, Ada!\"

test result: FAILED. 1 passed; 1 failed; 0 ignored
</stdout>
<stderr>
warning: unused variable: `x`
 --> src/lib.rs:3:9

error[E0425]: cannot find value `y` in this scope
 --> src/lib.rs:4:5
  |
4 |     y
  |     ^ not found in this scope"
        );
    }

    #[test]
    fn only_the_first_errors_are_shown_and_all_are_counted() {
        let errors: Vec<String> = (1..=25)
            .map(|index| {
                format!("error[E{index:04}]: error number {index}\n --> src/lib.rs:{index}:1")
            })
            .collect();
        let log = format!("The command exited with code 101.\n{}", errors.join("\n\n"));

        let excerpt = first_errors(&log, 64 * 1_024);

        assert_eq!(excerpt.total, 25);
        assert_eq!(excerpt.shown, FIRST_ERRORS);
        assert!(
            excerpt.text.contains("error number 10\n"),
            "{}",
            excerpt.text
        );
        assert!(
            !excerpt.text.contains("error number 11\n"),
            "{}",
            excerpt.text
        );
    }

    #[test]
    fn an_error_keeps_at_most_its_first_lines() {
        let notes: Vec<String> = (1..=50).map(|index| format!("  = note {index}")).collect();
        let log = format!("status\nerror: long\n{}", notes.join("\n"));

        let excerpt = first_errors(&log, 64 * 1_024);

        assert_eq!(excerpt.total, 1);
        assert_eq!(excerpt.text.lines().count(), 2 + ERROR_LINES);
        assert!(
            excerpt.text.ends_with(&format!("note {}", ERROR_LINES - 1)),
            "{}",
            excerpt.text
        );
    }

    #[test]
    fn errors_stop_at_the_budget_and_a_long_first_one_is_cut() {
        let long = format!("error: {}", "x".repeat(1_000));
        let log = format!("status\n{long}\n\nerror: second");

        let excerpt = first_errors(&log, 200);

        assert_eq!(excerpt.total, 2);
        assert_eq!(excerpt.shown, 1);
        assert!(excerpt.text.len() <= 200 + 64, "{}", excerpt.text.len());
        assert!(
            excerpt.text.contains("bytes cut from this output"),
            "{}",
            excerpt.text
        );
        assert!(!excerpt.text.contains("second"), "{}", excerpt.text);
    }

    #[test]
    fn a_log_with_no_error_gives_its_start_and_its_end() {
        let diff: String = (1..=500)
            .map(|index| format!("-fn f{index}(){{}}\n+fn f{index}() {{}}\n"))
            .collect();
        let log = format!(
            "The command exited with code 1.\n<stdout>\nDiff in src/lib.rs:1:\n{diff}</stdout>"
        );

        let excerpt = first_errors(&log, 1_024);

        assert_eq!((excerpt.shown, excerpt.total), (0, 0));
        assert_eq!(excerpt.text, OutputLimit::new(1_024).cut(&log));
        assert!(excerpt.text.starts_with("The command exited with code 1."));
    }

    #[test]
    fn a_range_is_snapped_to_whole_characters() {
        let text = "aé€😀b";
        let bytes = text.as_bytes();

        // From inside `é` to inside `😀`: the start skips the end of `é`, the end drops the start
        // of `😀`.
        let ((skipped, kept), snapped) = snap_to_characters(&bytes[2..8]);

        assert_eq!(snapped, "€");
        assert_eq!((skipped, kept), (1, 3));
        assert_eq!(snap_to_characters(bytes), ((0, 11), text.to_owned()));
    }

    #[test]
    fn a_range_shorter_than_a_character_still_moves_on() {
        let bytes = "😀".as_bytes();

        let ((skipped, kept), snapped) = snap_to_characters(&bytes[..2]);

        assert_eq!((skipped, kept), (0, 2));
        assert_eq!(snapped, "\u{fffd}");
    }

    #[test]
    fn the_longest_header_of_a_range_fits_its_room() {
        let reference = ContextRef::GateLog {
            command: CommandId(u64::MAX),
            gate: HardGate::Format,
        };
        let size = u64::MAX;

        let header = format!(
            "[krixis: bytes {size} to {size} of the {size} bytes of `{reference}`. Read on from \
             offset {size}.]\n"
        );

        assert!(
            header.len() <= RANGE_HEADER_ROOM,
            "{} bytes: {header}",
            header.len()
        );
    }
}
