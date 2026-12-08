// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The run id of a trigger (issue #20, docs/specification.md, "`run_id`").
//!
//! The run id of a label trigger is `krixis-` and the first 32 lowercase hexadecimal digits (128
//! bits) of the SHA-256 digest of these lines, joined by `\n`:
//!
//! ```text
//! krixis-run-id/v1
//! label
//! <owner>/<name>      in lowercase
//! <issue number>      in decimal
//! <delivery id>       the X-GitHub-Delivery header, in lowercase
//! ```
//!
//! - The first line versions the digest, and the second names the kind of trigger, so that a
//!   schedule or a command never shares the id of a label.
//! - No field can hold `\n`: the repository and the delivery id are checked first, and the issue
//!   number is a number. So two different triggers never digest the same lines.
//! - GitHub compares owners and names without case, and a delivery id is a GUID: lowercase makes
//!   each one a single value.
//! - A redelivery keeps its `X-GitHub-Delivery` header, so it gets the same run id and reaches the
//!   same run's Durable Object, which drops the start it already applied. Applying the label again
//!   is a new delivery, so a new run.
//! - 128 bits: among a billion runs, the chance that two share an id is about 10^-21.
//!
//! The id uses only `[a-z0-9-]` and starts with `krixis-`, so it is safe in R2 keys and names the
//! Durable Object through `id_from_name`.

use krixis_core::id::{EventId, IdError, RunId};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::names::Repository;

/// The first line of the digest.
const DIGEST_VERSION: &str = "krixis-run-id/v1";
/// The kind of a label trigger.
const LABEL: &str = "label";
/// How many bytes of the digest the run id keeps: 16 bytes, 32 hexadecimal digits.
const KEPT_BYTES: usize = 16;
/// The longest delivery id that the ingress accepts.
const MAX_DELIVERY_ID: usize = 64;

/// The `X-GitHub-Delivery` header of a delivery, in lowercase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryId(String);

/// A delivery id that the ingress refuses: it cannot name a run.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DeliveryIdError {
    /// The delivery has no `X-GitHub-Delivery` header.
    #[error("the delivery has no X-GitHub-Delivery header")]
    Missing,
    /// The header is not a GUID: 1 to 64 hexadecimal digits and hyphens.
    #[error("the X-GitHub-Delivery header is not a GUID")]
    Invalid,
}

impl DeliveryId {
    /// Checks the `X-GitHub-Delivery` header, and keeps it in lowercase.
    ///
    /// # Errors
    ///
    /// Returns a [`DeliveryIdError`] when the header is missing, or is not 1 to 64 hexadecimal
    /// digits and hyphens.
    pub fn new(header: Option<&str>) -> Result<Self, DeliveryIdError> {
        let header = header.ok_or(DeliveryIdError::Missing)?;
        let valid = !header.is_empty()
            && header.len() <= MAX_DELIVERY_ID
            && header
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
        if valid {
            Ok(Self(header.to_ascii_lowercase()))
        } else {
            Err(DeliveryIdError::Invalid)
        }
    }

    /// The delivery id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The event id of the start of the run: the delivery id (ADR-0001).
    #[must_use]
    pub fn event_id(&self) -> EventId {
        EventId::new(self.0.clone())
    }
}

/// The run id of a label trigger on issue `issue` of `repository`, delivered as `delivery`.
///
/// # Errors
///
/// Never in practice: `krixis-` and hexadecimal digits always form a valid [`RunId`]. The check
/// of [`RunId::new`] runs all the same, and its error denies the trigger.
pub fn label_run_id(
    repository: &Repository,
    issue: u64,
    delivery: &DeliveryId,
) -> Result<RunId, IdError> {
    let lines = format!(
        "{DIGEST_VERSION}\n{LABEL}\n{}/{}\n{issue}\n{}",
        repository.owner().to_ascii_lowercase(),
        repository.name().to_ascii_lowercase(),
        delivery.as_str()
    );
    let digest = Sha256::digest(lines.as_bytes());
    let mut id = String::from(RunId::PREFIX);
    for byte in &digest[..KEPT_BYTES] {
        id.push(hex_digit(byte >> 4));
        id.push(hex_digit(byte & 0x0f));
    }
    RunId::new(id)
}

/// The lowercase hexadecimal digit of a nibble.
const fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'a' + nibble - 10) as char,
    }
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use krixis_core::id::RunId;

    use super::{DeliveryId, DeliveryIdError, label_run_id};
    use crate::names::Repository;

    const DELIVERY: &str = "72d3162e-cc78-11e3-81ab-4c9367dc0958";

    fn repository(value: &str) -> Repository {
        Repository::parse(value).expect("valid")
    }

    fn delivery(value: &str) -> DeliveryId {
        DeliveryId::new(Some(value)).expect("should be a delivery id")
    }

    fn run_id(repository_name: &str, issue: u64, delivery_id: &str) -> RunId {
        label_run_id(&repository(repository_name), issue, &delivery(delivery_id))
            .expect("should be a valid run id")
    }

    #[test]
    fn the_run_id_is_the_prefix_and_32_lowercase_hexadecimal_digits() {
        let id = run_id("mechanema/krixis", 42, DELIVERY);

        let digits = id
            .as_str()
            .strip_prefix("krixis-")
            .expect("should start with krixis-");
        assert_eq!(digits.len(), 32);
        assert!(
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{id}"
        );
    }

    #[test]
    fn the_digest_is_pinned() {
        // sha256("krixis-run-id/v1\nlabel\nmechanema/krixis\n42\n72d3162e-cc78-11e3-81ab-4c9367dc0958"),
        // first 16 bytes. Changing the inputs or their form changes every run id: bump the version.
        let id = run_id("mechanema/krixis", 42, DELIVERY);

        assert_eq!(id.as_str(), "krixis-9081e9644185d1153ebede846efaad8f");
    }

    #[test]
    fn a_redelivery_gets_the_same_run_id() {
        let first = run_id("mechanema/krixis", 42, DELIVERY);
        let again = run_id("Mechanema/Krixis", 42, &DELIVERY.to_uppercase());

        assert_eq!(first, again);
    }

    #[test]
    fn another_delivery_issue_or_repository_gets_another_run_id() {
        let first = run_id("mechanema/krixis", 42, DELIVERY);

        for other in [
            run_id(
                "mechanema/krixis",
                42,
                "72d3162e-cc78-11e3-81ab-4c9367dc0959",
            ),
            run_id("mechanema/krixis", 43, DELIVERY),
            run_id("mechanema/krixis2", 42, DELIVERY),
            run_id("mechanem/akrixis", 42, DELIVERY),
        ] {
            assert!(other != first, "{other} should differ from {first}");
        }
    }

    #[test]
    fn a_delivery_id_is_a_guid() {
        assert_eq!(DeliveryId::new(None), Err(DeliveryIdError::Missing));
        for invalid in [
            "",
            "72d3162e cc78",
            "72d3162e\ncc78",
            "../x",
            "g",
            &"a".repeat(65),
        ] {
            assert_eq!(
                DeliveryId::new(Some(invalid)),
                Err(DeliveryIdError::Invalid),
                "{invalid:?}"
            );
        }
        assert_eq!(delivery("ABC-def").as_str(), "abc-def");
        assert_eq!(delivery(DELIVERY).event_id().as_str(), DELIVERY);
    }
}
