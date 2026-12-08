// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The JSON Web Token of the GitHub App, signed with `RS256` by the host.
//!
//! Checked against GitHub's "Generating a JSON Web Token (JWT) for a GitHub App" on 2026-12-03:
//! the JWT is signed with `RS256`; `iat` should be 60 seconds in the past, against clock drift;
//! `exp` must be no more than 10 minutes in the future; `iss` is the client ID or the App ID, and
//! GitHub recommends the client ID.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use krixis_core::units::Timestamp;
use serde::{Deserialize, Serialize};

/// How far `iat` lies in the past, in seconds: GitHub recommends 60, against clock drift.
pub const ISSUED_BEFORE_S: u64 = 60;
/// How far `exp` lies in the future, in seconds. GitHub accepts at most 10 minutes: 9 leaves a
/// minute for a clock that runs behind GitHub's.
pub const EXPIRES_AFTER_S: u64 = 9 * 60;

/// The header of every JWT of the App.
const HEADER: &str = r#"{"alg":"RS256","typ":"JWT"}"#;

/// The claims of the App JWT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// Issued at, in seconds since the Unix epoch.
    pub iat: u64,
    /// Expires at, in seconds since the Unix epoch.
    pub exp: u64,
    /// The client ID of the App.
    pub iss: String,
}

impl Claims {
    /// The claims of a JWT that `client_id` issues at `now`.
    #[must_use]
    pub fn new(client_id: &str, now: Timestamp) -> Self {
        let seconds = now.0 / 1_000;
        Self {
            iat: seconds.saturating_sub(ISSUED_BEFORE_S),
            exp: seconds.saturating_add(EXPIRES_AFTER_S),
            iss: client_id.into(),
        }
    }
}

/// The JWT of the App. It authenticates as the App itself, so it is a credential for up to 10
/// minutes: it never shows in a `Debug` output, and has no `Display`.
pub struct AppJwt(String);

impl AppJwt {
    /// The value of the `Authorization` header. It holds the JWT: never log it.
    #[must_use]
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for AppJwt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AppJwt(<redacted>)")
    }
}

/// Signs with the private key of the App: RSASSA-PKCS1-v1_5 with SHA-256 (`RS256`).
///
/// The run's Durable Object signs with the Web Crypto API of the Workers runtime, over a key it
/// imported as non-extractable. The tests bring a fake signer.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of Web Crypto are not Send, and both hosts \
              await on one thread"
)]
pub trait Signer {
    /// The `RS256` signature of `message`.
    ///
    /// # Errors
    ///
    /// Returns a [`SignError`] when the key cannot be loaded or the signature fails. Its message
    /// holds no key material.
    async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignError>;
}

/// A signature that failed. Its message holds no key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SignError(pub String);

/// The part of a JWT that is signed: the encoded header and claims, joined by a dot.
///
/// # Errors
///
/// Returns a [`SignError`] when the claims cannot be encoded.
pub fn signing_input(claims: &Claims) -> Result<String, SignError> {
    let claims = serde_json::to_vec(claims)
        .map_err(|error| SignError(format!("cannot encode the JWT claims: {error}")))?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(HEADER),
        URL_SAFE_NO_PAD.encode(claims)
    ))
}

/// The JWT of the App `client_id`, issued at `now` and signed by `signer`.
///
/// # Errors
///
/// Returns a [`SignError`] when the claims cannot be encoded or the signature fails.
pub async fn app_jwt<K: Signer>(
    signer: &K,
    client_id: &str,
    now: Timestamp,
) -> Result<AppJwt, SignError> {
    let input = signing_input(&Claims::new(client_id, now))?;
    let signature = signer.sign_rs256(input.as_bytes()).await?;
    if signature.is_empty() {
        return Err(SignError("the signer returned an empty signature".into()));
    }
    Ok(AppJwt(format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    )))
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::String;
    use alloc::vec::Vec;

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use krixis_core::units::Timestamp;
    use serde_json::Value;
    use similar_asserts::assert_eq;

    use super::{AppJwt, Claims, SignError, Signer, app_jwt};

    /// Signs with a fixed signature, and keeps the message it signed.
    #[derive(Debug, Default)]
    struct FakeSigner {
        signed: core::cell::RefCell<Vec<Vec<u8>>>,
    }

    impl Signer for FakeSigner {
        async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignError> {
            self.signed.borrow_mut().push(message.to_vec());
            Ok(b"fake-signature".to_vec())
        }
    }

    /// 2026-12-03T00:00:00Z, in milliseconds.
    const NOW: Timestamp = Timestamp(1_796_256_000_000);

    fn decode(part: &str) -> Value {
        let bytes = URL_SAFE_NO_PAD.decode(part).expect("base64url");
        serde_json::from_slice(&bytes).expect("JSON")
    }

    fn token_of(jwt: &AppJwt) -> String {
        jwt.authorization()
            .strip_prefix("Bearer ")
            .expect("a bearer token")
            .to_owned()
    }

    #[test]
    fn the_claims_follow_the_rules_of_github() {
        let claims = Claims::new("Iv23liTEST", NOW);

        let now = NOW.0 / 1_000;
        assert_eq!(claims.iat, now - 60, "60 seconds in the past");
        assert!(claims.exp > now, "not expired at issue");
        assert!(
            claims.exp - now < 10 * 60,
            "less than 10 minutes in the future"
        );
        assert!(claims.exp - claims.iat <= 10 * 60);
        assert_eq!(claims.iss, "Iv23liTEST");
    }

    #[test]
    fn the_jwt_is_rs256_with_the_claims_and_the_signature() {
        let signer = FakeSigner::default();

        let jwt = pollster::block_on(app_jwt(&signer, "Iv23liTEST", NOW)).expect("a JWT");

        let token = token_of(&jwt);
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            decode(parts[0]),
            serde_json::json!({"alg": "RS256", "typ": "JWT"})
        );
        let claims = decode(parts[1]);
        assert_eq!(claims["iss"], "Iv23liTEST");
        assert_eq!(claims["iat"], NOW.0 / 1_000 - 60);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(parts[2]).expect("base64url"),
            b"fake-signature"
        );
        let signed = signer.signed.borrow();
        assert_eq!(
            signed[0],
            alloc::format!("{}.{}", parts[0], parts[1]).into_bytes(),
            "the signer signs the header and the claims"
        );
        assert!(!token.contains('='), "base64url without padding");
    }

    #[test]
    fn the_jwt_never_shows_in_debug_output() {
        let signer = FakeSigner::default();
        let jwt = pollster::block_on(app_jwt(&signer, "Iv23liTEST", NOW)).expect("a JWT");

        let debug = alloc::format!("{jwt:?}");

        assert_eq!(debug, "AppJwt(<redacted>)");
        assert!(!debug.contains(&token_of(&jwt)));
    }

    #[test]
    fn an_empty_signature_fails() {
        struct Empty;
        impl Signer for Empty {
            async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignError> {
                Ok(Vec::new())
            }
        }

        assert!(pollster::block_on(app_jwt(&Empty, "Iv23liTEST", NOW)).is_err());
    }
}
