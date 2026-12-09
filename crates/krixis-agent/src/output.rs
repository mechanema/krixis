// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Tool outputs, and the size limits of the `tool_result` blocks made from them.
//!
//! The context strategy of issue #22: the run's Durable Object keeps a tool output above the size
//! threshold in R2, and the conversation holds a preview of it, cut by [`OutputLimit::cut_with`]
//! around a marker that names where the whole output is (section 11 of the specification, "Agent
//! Context").

use alloc::borrow::Cow;
use core::fmt;

use serde::{Deserialize, Serialize};

/// The output of one tool call, as the Durable Object hands it to
/// [`Conversation::record_output`](crate::Conversation::record_output).
///
/// The Durable Object turns the bytes of the sandbox into text first, for example with
/// [`String::from_utf8_lossy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    text: String,
    is_error: bool,
}

impl ToolOutput {
    /// The output of a tool call that worked.
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    /// The output of a tool call that failed, such as a file that does not exist. The model reads
    /// it as an error.
    pub fn failure(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }

    /// The output of a command: how it ended, then its standard output and standard error. It is an
    /// error unless the command exited with code 0.
    #[must_use]
    pub fn command(status: &CommandStatus, stdout: &str, stderr: &str) -> Self {
        Self {
            text: format!("{status}\n<stdout>\n{stdout}\n</stdout>\n<stderr>\n{stderr}\n</stderr>"),
            is_error: !matches!(status, CommandStatus::Exited(0)),
        }
    }

    /// The text of the output.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The text of the output, without a copy: the loop moves a large output into the body of its
    /// R2 write, so that it never holds two copies of it.
    #[must_use]
    pub fn into_text(self) -> String {
        self.text
    }

    /// Whether the model reads the output as an error.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }
}

/// How a command ended. It mirrors the `JobEnd` of the sandbox protocol.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    /// The process exited with this code.
    Exited(i32),
    /// A signal that the sandbox agent did not send ended the process.
    Signaled(i32),
    /// The command ran past its timeout, and the sandbox agent killed it.
    TimedOut,
    /// The command was killed on request.
    Killed,
    /// The sandbox agent lost track of the process.
    Failed(String),
}

impl fmt::Display for CommandStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(code) => write!(formatter, "The command exited with code {code}."),
            Self::Signaled(signal) => write!(formatter, "The command ended on signal {signal}."),
            Self::TimedOut => {
                formatter.write_str("The command ran past its timeout and was killed.")
            }
            Self::Killed => formatter.write_str("The command was killed."),
            Self::Failed(message) => write!(formatter, "The command failed: {message}"),
        }
    }
}

/// The largest tool output that a `tool_result` block holds, in bytes.
///
/// A longer output keeps its first and its last bytes, up to the limit, around a marker that says
/// how many bytes were cut. The start of a command output holds how the command ended, and its end
/// usually holds the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OutputLimit(usize);

impl OutputLimit {
    /// A limit of `max_bytes` bytes. The marker comes on top of them.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self(max_bytes)
    }

    /// The limit, in bytes.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        self.0
    }

    /// Whether `text` is longer than the limit.
    #[must_use]
    pub const fn exceeds(self, text: &str) -> bool {
        text.len() > self.0
    }

    /// `text`, cut to the limit around a marker when it is longer. The cut never splits a
    /// character.
    #[must_use]
    pub fn cut(self, text: &str) -> Cow<'_, str> {
        self.cut_with(text, "")
    }

    /// `text`, cut to the limit around a marker that ends with `note` when it is longer, such as
    /// where the whole output is stored. The cut never splits a character.
    #[must_use]
    pub fn cut_with<'text>(self, text: &'text str, note: &str) -> Cow<'text, str> {
        if !self.exceeds(text) {
            return Cow::Borrowed(text);
        }
        let head_end = floor_char_boundary(text, self.0 / 2);
        let tail_start = ceil_char_boundary(text, text.len().saturating_sub(self.0 - self.0 / 2));
        let (head, rest) = text.split_at(head_end);
        let (cut, tail) = rest.split_at(tail_start.saturating_sub(head_end));
        Cow::Owned(format!(
            "{head}\n[krixis: {} of {} bytes cut from this output{note}]\n{tail}",
            cut.len(),
            text.len()
        ))
    }
}

/// The largest character boundary of `text` at or before `index`.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index = index.saturating_sub(1);
    }
    index
}

/// The smallest character boundary of `text` at or after `index`.
fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index = index.saturating_add(1);
    }
    index
}

#[cfg(test)]
mod tests {
    use alloc::borrow::Cow;

    use similar_asserts::assert_eq;

    use super::{CommandStatus, OutputLimit, ToolOutput};

    #[test]
    fn an_output_within_the_limit_is_kept_whole() {
        let limit = OutputLimit::new(5);

        assert_eq!(limit.cut("hello"), Cow::Borrowed("hello"));
    }

    #[test]
    fn a_longer_output_keeps_its_head_and_its_tail_around_a_marker() {
        let limit = OutputLimit::new(4);

        let cut = limit.cut("abcdefghij");

        assert_eq!(cut, "ab\n[krixis: 6 of 10 bytes cut from this output]\nij");
    }

    #[test]
    fn the_cut_never_splits_a_character() {
        let text = "ééééé";
        let limit = OutputLimit::new(5);

        let cut = limit.cut(text);

        assert_eq!(cut, "é\n[krixis: 6 of 10 bytes cut from this output]\né");
    }

    #[test]
    fn a_note_ends_the_marker_of_a_cut_output() {
        let limit = OutputLimit::new(4);

        let cut = limit.cut_with("abcdefghij", ". Read the rest elsewhere.");
        let kept = limit.cut_with("abcd", ". Never shown.");

        assert_eq!(
            cut,
            "ab\n[krixis: 6 of 10 bytes cut from this output. Read the rest elsewhere.]\nij"
        );
        assert_eq!(kept, Cow::Borrowed("abcd"));
    }

    #[test]
    fn a_zero_limit_keeps_only_the_marker() {
        let limit = OutputLimit::new(0);

        assert_eq!(
            limit.cut("abc"),
            "\n[krixis: 3 of 3 bytes cut from this output]\n"
        );
    }

    #[test]
    fn a_command_is_an_error_unless_it_exits_with_zero() {
        let ok = ToolOutput::command(&CommandStatus::Exited(0), "built", "");
        let failed = ToolOutput::command(&CommandStatus::Exited(101), "", "error[E0425]");
        let timed_out = ToolOutput::command(&CommandStatus::TimedOut, "", "");

        assert!(!ok.is_error(), "exit code 0 should not be an error");
        assert!(failed.is_error(), "exit code 101 should be an error");
        assert!(timed_out.is_error(), "a timeout should be an error");
        assert_eq!(
            failed.text(),
            "The command exited with code 101.\n<stdout>\n\n</stdout>\n<stderr>\nerror[E0425]\n</stderr>"
        );
    }
}
