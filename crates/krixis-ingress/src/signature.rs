// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The signature of a webhook delivery, checked before anything reads the body.
//!
//! Checked against GitHub's "Validating webhook deliveries" on 2026-12-04: `X-Hub-Signature-256`
//! holds `sha256=` and the hexadecimal HMAC-SHA256 of the payload, keyed with the webhook secret;
//! GitHub asks for a constant-time comparison, and publishes a test vector (the secret
//! `It's a Secret to Everybody`, the payload `Hello, World!`), which the tests pin. The SHA-1
//! header, `X-Hub-Signature`, is legacy and ignored.
//!
//! The comparison is `Mac::verify_slice` of `digest` 0.11, which compares the tags with
//! `ctutils::CtEq`. The length of a tag is not secret: a header of another length fails before it.
//!
//! The signature covers the body only. The headers of a delivery, `X-GitHub-Event` and
//! `X-GitHub-Delivery` among them, are not signed.

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use thiserror::Error;

/// The prefix of the value of `X-Hub-Signature-256`.
const PREFIX: &str = "sha256=";
/// The length of an HMAC-SHA256 tag, in bytes.
const TAG_BYTES: usize = 32;

/// The webhook secret. It never shows in a `Debug` output, and has no `Display`.
pub struct WebhookSecret(Vec<u8>);

impl WebhookSecret {
    /// The secret, as the Worker secret holds it.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::NoSecret`] when the secret is empty: anyone could sign with an
    /// empty key.
    pub fn new(secret: &str) -> Result<Self, SignatureError> {
        if secret.is_empty() {
            return Err(SignatureError::NoSecret);
        }
        Ok(Self(secret.as_bytes().to_vec()))
    }
}

impl core::fmt::Debug for WebhookSecret {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("WebhookSecret(<redacted>)")
    }
}

/// Why a delivery is not signed with the secret. No variant quotes the header or the secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SignatureError {
    /// The configured secret is empty.
    #[error("the webhook secret is empty")]
    NoSecret,
    /// The delivery has no `X-Hub-Signature-256` header.
    #[error("the delivery has no X-Hub-Signature-256 header")]
    Missing,
    /// The header is not `sha256=` and 64 hexadecimal digits.
    #[error("the X-Hub-Signature-256 header is not sha256= and 64 hexadecimal digits")]
    Malformed,
    /// The header is well formed, and the HMAC of the body is another one.
    #[error("the X-Hub-Signature-256 header does not match the body")]
    Mismatch,
}

/// Checks that `header`, the value of `X-Hub-Signature-256`, is the HMAC-SHA256 of `body` keyed
/// with `secret`, in constant time.
///
/// # Errors
///
/// Returns [`SignatureError::Missing`], [`SignatureError::Malformed`] or
/// [`SignatureError::Mismatch`]: the ingress answers `401` to each.
pub fn verify(
    secret: &WebhookSecret,
    header: Option<&str>,
    body: &[u8],
) -> Result<(), SignatureError> {
    let header = header.ok_or(SignatureError::Missing)?;
    let tag = header
        .strip_prefix(PREFIX)
        .and_then(decode_hex)
        .ok_or(SignatureError::Malformed)?;
    // A key of any length is valid for HMAC: the error cannot happen with a slice.
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&secret.0).map_err(|_| SignatureError::NoSecret)?;
    mac.update(body);
    mac.verify_slice(&tag).map_err(|_| SignatureError::Mismatch)
}

/// The 32 bytes of 64 hexadecimal digits, of either case.
fn decode_hex(digits: &str) -> Option<[u8; TAG_BYTES]> {
    let digits = digits.as_bytes();
    if digits.len() != TAG_BYTES * 2 {
        return None;
    }
    let mut tag = [0_u8; TAG_BYTES];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[high, low]) in tag.iter_mut().zip(pairs) {
        *byte = (hex_value(high)? << 4) | hex_value(low)?;
    }
    Some(tag)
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

#[cfg(test)]
pub(crate) mod tests {
    use hmac::{Hmac, KeyInit as _, Mac as _};
    use sha2::Sha256;
    use similar_asserts::assert_eq;

    use super::{SignatureError, WebhookSecret, verify};

    /// The test vector of GitHub's "Validating webhook deliveries".
    const GITHUB_SECRET: &str = "It's a Secret to Everybody";
    const GITHUB_PAYLOAD: &[u8] = b"Hello, World!";
    const GITHUB_HEADER: &str =
        "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

    /// The `X-Hub-Signature-256` header of `body` signed with `secret`, as GitHub sends it.
    pub(crate) fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("should take any key");
        mac.update(body);
        let tag = mac.finalize().into_bytes();
        let hex: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("sha256={hex}")
    }

    fn secret() -> WebhookSecret {
        WebhookSecret::new(GITHUB_SECRET).expect("should accept a secret")
    }

    #[test]
    fn the_test_vector_of_github_verifies() {
        assert_eq!(
            verify(&secret(), Some(GITHUB_HEADER), GITHUB_PAYLOAD),
            Ok(())
        );
        assert_eq!(sign(GITHUB_SECRET, GITHUB_PAYLOAD), GITHUB_HEADER);
    }

    #[test]
    fn uppercase_hexadecimal_digits_verify_too() {
        let header = format!("sha256={}", GITHUB_HEADER["sha256=".len()..].to_uppercase());

        assert_eq!(verify(&secret(), Some(&header), GITHUB_PAYLOAD), Ok(()));
    }

    #[test]
    fn a_missing_signature_is_refused() {
        assert_eq!(
            verify(&secret(), None, GITHUB_PAYLOAD),
            Err(SignatureError::Missing)
        );
    }

    #[test]
    fn a_signature_with_another_secret_is_refused() {
        let header = sign("another secret", GITHUB_PAYLOAD);

        assert_eq!(
            verify(&secret(), Some(&header), GITHUB_PAYLOAD),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn a_tampered_body_is_refused() {
        assert_eq!(
            verify(&secret(), Some(GITHUB_HEADER), b"Hello, World?"),
            Err(SignatureError::Mismatch)
        );
        assert_eq!(
            verify(&secret(), Some(GITHUB_HEADER), b"Hello, World! "),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn a_tampered_signature_is_refused() {
        let mut header = GITHUB_HEADER.to_owned();
        header.replace_range(10..11, "f");

        assert_eq!(
            verify(&secret(), Some(&header), GITHUB_PAYLOAD),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn a_malformed_header_is_refused_without_a_parse() {
        let digits = &GITHUB_HEADER["sha256=".len()..];
        for header in [
            String::new(),
            digits.to_owned(),
            format!("sha1={digits}"),
            format!("SHA256={digits}"),
            format!("sha256={}", &digits[..62]),
            format!("sha256={digits}00"),
            format!("sha256={}zz", &digits[..62]),
            format!("sha256= {}", &digits[1..]),
        ] {
            assert_eq!(
                verify(&secret(), Some(&header), GITHUB_PAYLOAD),
                Err(SignatureError::Malformed),
                "{header:?} should be malformed"
            );
        }
    }

    #[test]
    fn an_empty_secret_is_refused() {
        assert_eq!(WebhookSecret::new("").err(), Some(SignatureError::NoSecret));
        assert_eq!(format!("{:?}", secret()), "WebhookSecret(<redacted>)");
    }
}
