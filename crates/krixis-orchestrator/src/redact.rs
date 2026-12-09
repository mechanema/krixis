// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What an error keeps of a reply: never its body (section 10 of the specification,
//! "Observability", issue #17).
//!
//! An error message reaches `context.last_error`, the log line of a failed attempt and Workers
//! Logs. A reply can hold a prompt, a model reply, a diff or the content of a file, so an error
//! keeps only its status and its length. A message of `serde_json` quotes the values it read, so a
//! [`JsonError`] keeps only the kind of the error and its position.

use serde_json::error::Category;

/// A JSON error without its message: its kind and its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{kind} at line {line}, column {column}")]
pub struct JsonError {
    kind: &'static str,
    line: usize,
    column: usize,
}

impl From<serde_json::Error> for JsonError {
    fn from(error: serde_json::Error) -> Self {
        Self::of(&error)
    }
}

impl JsonError {
    /// The kind and position of `error`.
    #[must_use]
    pub fn of(error: &serde_json::Error) -> Self {
        let kind = match error.classify() {
            Category::Io => "an I/O error",
            Category::Syntax => "invalid JSON",
            Category::Data => "JSON of another shape",
            Category::Eof => "truncated JSON",
        };
        Self {
            kind,
            line: error.line(),
            column: error.column(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use similar_asserts::assert_eq;

    use super::JsonError;

    /// A secret that a reply could hold, such as a line of a file or of a prompt.
    const SECRET: &str = "AKIA-the-content-of-a-private-file";

    #[derive(Debug, Deserialize)]
    struct Reply {
        #[expect(dead_code, reason = "the test only decodes the reply")]
        count: u64,
    }

    #[test]
    fn a_json_error_keeps_its_kind_and_position_but_not_the_value_it_read() {
        let body = format!(r#"{{"count": "{SECRET}"}}"#);
        let error = serde_json::from_str::<Reply>(&body).expect_err("a string is not a count");
        assert!(
            error.to_string().contains(SECRET),
            "serde_json quotes the value"
        );

        let redacted = JsonError::from(error);

        assert_eq!(
            redacted.to_string(),
            format!("JSON of another shape at line 1, column {}", body.len() - 1)
        );
        assert!(!format!("{redacted:?}").contains(SECRET));
    }
}
