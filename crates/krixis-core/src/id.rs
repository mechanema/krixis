// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Identifiers of a run and of what happens in it.

use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// The error returned when a string is not a valid identifier.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdError {
    /// The string is not a valid [`RunId`].
    #[error("a run id starts with `krixis-` and uses only `[a-z0-9-]`, got {0:?}")]
    RunId(String),
    /// The string is not a valid [`PatchHash`].
    #[error("a patch hash is 64 hexadecimal digits, got {0:?}")]
    PatchHash(String),
}

/// The identifier of a run. It names the run's Durable Object.
///
/// A run id starts with `krixis-` and uses only `[a-z0-9-]`, so it is safe in R2 keys.
/// `krixis-ingress` derives the run id of a label trigger from a digest of the repository, the issue
/// and the delivery id (issue #20); schedules and commands have none yet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunId(String);

impl RunId {
    /// The prefix of every run id.
    pub const PREFIX: &'static str = "krixis-";

    /// Checks `value` and returns it as a run id.
    ///
    /// # Errors
    ///
    /// Returns [`IdError::RunId`] when `value` does not start with [`RunId::PREFIX`], or holds a
    /// character outside `[a-z0-9-]`.
    pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
        let value = value.into();
        let valid = value.starts_with(Self::PREFIX)
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(value))
        } else {
            Err(IdError::RunId(value))
        }
    }

    /// The run id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RunId {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<RunId> for String {
    fn from(id: RunId) -> Self {
        id.0
    }
}

impl FromStr for RunId {
    type Err = IdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Declares a newtype over a `String` that needs no validation.
macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Wraps `value`.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// The value as a string.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

string_id! {
    /// The identifier of an event. The id of a webhook event is its delivery id, the
    /// `X-GitHub-Delivery` header. The run's Durable Object drops an event whose id it already
    /// applied (ADR-0001).
    EventId
}

string_id! {
    /// A GitHub login, such as the requester of a run or the author of a comment.
    Login
}

string_id! {
    /// The identifier of one tool call, as the model named it in its reply.
    ToolCallId
}

/// The identifier of a command that waits for a result, unique in its run.
///
/// The state machine numbers the commands of a run from 1. With the run id, it forms the
/// idempotency key of the command. A retry sends the command again with the same id, so the same
/// key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandId(pub u64);

impl fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{}", self.0)
    }
}

/// The SHA-256 hash of a patch against the base commit.
///
/// The run keeps the hash of every patch, to stop a sterile loop. It serializes as 64 lowercase
/// hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatchHash([u8; 32]);

impl PatchHash {
    /// The hash of the empty patch: the SHA-256 hash of no bytes.
    pub const EMPTY: Self = Self([
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ]);

    /// Wraps the 32 bytes of a SHA-256 digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The 32 bytes of the digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Whether this is the hash of the empty patch.
    #[must_use]
    pub fn is_empty_patch(&self) -> bool {
        *self == Self::EMPTY
    }
}

impl fmt::Display for PatchHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl FromStr for PatchHash {
    type Err = IdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || IdError::PatchHash(value.to_owned());
        let digits = value.as_bytes();
        if digits.len() != 64 {
            return Err(invalid());
        }
        let mut bytes = [0_u8; 32];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
            let high = hex_value(high).ok_or_else(invalid)?;
            let low = hex_value(low).ok_or_else(invalid)?;
            *byte = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

/// The value of one hexadecimal digit.
const fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

impl Serialize for PatchHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PatchHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{IdError, PatchHash, RunId};

    #[test]
    fn a_run_id_starts_with_the_prefix_and_uses_lowercase_digits_and_hyphens() {
        assert_eq!(
            RunId::new("krixis-3f2a-9").map(String::from),
            Ok("krixis-3f2a-9".to_owned())
        );
        for invalid in [
            "3f2a",
            "Krixis-3f2a",
            "krixis-3F2A",
            "krixis-a_b",
            "krixis-a/b",
            "krixis-é",
        ] {
            assert_eq!(
                RunId::new(invalid),
                Err(IdError::RunId(invalid.to_owned())),
                "{invalid} should be rejected"
            );
        }
    }

    #[test]
    fn a_run_id_is_checked_when_deserialized() {
        let parsed: Result<RunId, _> = serde_json::from_str("\"krixis-../x\"");
        assert!(parsed.is_err(), "an invalid run id should not deserialize");
    }

    #[test]
    fn the_empty_patch_hash_is_the_sha256_of_no_bytes() {
        assert_eq!(
            PatchHash::EMPTY.to_string(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(
            PatchHash::EMPTY.is_empty_patch(),
            "EMPTY should be the empty patch"
        );
    }

    #[test]
    fn a_patch_hash_round_trips_through_json() {
        let hash = PatchHash::from_bytes([0xab; 32]);
        let json = serde_json::to_string(&hash).expect("a patch hash should serialize");
        assert_eq!(json, format!("\"{}\"", "ab".repeat(32)));
        let back: PatchHash = serde_json::from_str(&json).expect("a patch hash should deserialize");
        assert_eq!(back, hash);
    }

    #[test]
    fn a_patch_hash_needs_64_hexadecimal_digits() {
        for invalid in ["", "ab", &"g".repeat(64), &"a".repeat(63), &"a".repeat(65)] {
            assert!(
                invalid.parse::<PatchHash>().is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }
}
