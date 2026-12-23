// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The GitHub port of the Worker (issues #15 and #14): the client of `krixis-orchestrator` over
//! `Fetch`, with the App JWT signed by the Web Crypto API of the Workers runtime, and the check
//! point of issue #14 ([`ManagedGuard`]) over the ledgers of the daily write cap (`DurableCap`, in
//! `src/cap.rs`).
//!
//! | Binding                  | Kind           | Holds                                                         |
//! | ------------------------ | -------------- | ------------------------------------------------------------- |
//! | `GITHUB_APP_PRIVATE_KEY` | Secret         | The private key of the factory's GitHub App, as PKCS#8 PEM.   |
//! | `GITHUB_APP_CLIENT_ID`   | Variable       | The client ID of the App: the `iss` of its JWT.               |
//! | `KRIXIS_FORK_OWNER`      | Variable       | The account that owns the forks of the managed repositories. |
//! | `WRITE_CAP`              | Durable Object | The ledger of the daily write cap of each repository.         |
//!
//! The port also makes the reads of a run (issue #7): its base, and the tarball of its target
//! commit, which `FetchHttp` (in `src/ports.rs`) downloads as a stream, with no credential,
//! from the link of the redirect of GitHub, and which the sandbox port streams on to the agent.
//!
//! `managed_repositories` and the daily write cap come with the settings of the loop
//! (`KRIXIS_RUN_SETTINGS`, under `github`). The deployment checklist,
//! `docs/how-to/set-up-github-app-and-fork.md`, sets them. A missing binding fails every write: the
//! port never falls back to another credential, and never writes without its check point.
//!
//! # Signing
//!
//! The key is imported once per instance as a non-extractable `CryptoKey` for `RSASSA-PKCS1-v1_5`
//! with `SHA-256`, usable to sign only, and its DER bytes are dropped once imported. The Workers
//! runtime implements the algorithm, and imports a private key as `pkcs8` or `jwk`
//! ([Workers: Web Crypto], checked on 2026-12-03): GitHub hands out a PKCS#1 file, which the
//! operator converts to PKCS#8 once.
//!
//! The `rsa` crate is not used. RUSTSEC-2023-0071, the Marvin attack, marks `rsa` 0.10.0 and later
//! as patched, but the runtime's own implementation keeps RSA arithmetic out of the Wasm module
//! (issue #21) and lets the key stay non-extractable.
//!
//! [Workers: Web Crypto]: https://developers.cloudflare.com/workers/runtime-apis/web-crypto/

use core::cell::RefCell;
use core::fmt;

use krixis_core::units::Timestamp;
use krixis_orchestrator::GitHubWriteSettings;
use krixis_orchestrator::github::jwt::{SignError, Signer};
use krixis_orchestrator::github::key::{Pkcs8Der, pkcs8_der};
use krixis_orchestrator::github::{
    GitHubClient, GitHubError, GitHubHttp, GitHubSettings, GitHubWriter, ManagedGuard, ReadRequest,
    RunBase, WriteRequest, Written,
};
use wasm_bindgen::{JsCast as _, JsValue};
use web_sys::{CryptoKey, SubtleCrypto, WorkerGlobalScope};
use worker::Env;
use worker::js_sys::{self, Array, ArrayBuffer, Object, Reflect, Uint8Array};
use worker::wasm_bindgen_futures::JsFuture;

use crate::cap::DurableCap;
use crate::ports::FetchHttp;

/// The Worker secret that holds the private key of the App, as PKCS#8 PEM. Set it with `wrangler
/// secret put GITHUB_APP_PRIVATE_KEY`, from the converted key (see the deployment checklist).
pub const PRIVATE_KEY_SECRET: &str = "GITHUB_APP_PRIVATE_KEY";
/// The variable that holds the client ID of the App.
pub const CLIENT_ID_VAR: &str = "GITHUB_APP_CLIENT_ID";
/// The variable that holds the owner of the forks.
pub const FORK_OWNER_VAR: &str = "KRIXIS_FORK_OWNER";

/// The Web Crypto name of `RS256`.
const ALGORITHM: &str = "RSASSA-PKCS1-v1_5";
/// The hash of `RS256`.
const HASH: &str = "SHA-256";

/// The key of the signer: its DER bytes until the first signature, then the imported key.
enum KeyState {
    /// Not imported yet.
    Pending(Pkcs8Der),
    /// Imported as a non-extractable key, usable to sign only.
    Imported(CryptoKey),
}

/// Signs the App JWT with the Web Crypto API of the Workers runtime.
pub struct WebCryptoSigner {
    key: RefCell<KeyState>,
}

impl fmt::Debug for WebCryptoSigner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WebCryptoSigner(<redacted>)")
    }
}

impl WebCryptoSigner {
    /// The signer of `key`, imported on its first signature.
    #[must_use]
    pub const fn new(key: Pkcs8Der) -> Self {
        Self {
            key: RefCell::new(KeyState::Pending(key)),
        }
    }

    /// The imported key: imports it on the first call.
    async fn key(&self, subtle: &SubtleCrypto) -> Result<CryptoKey, SignError> {
        let der = match &*self.key.borrow() {
            KeyState::Imported(key) => return Ok(key.clone()),
            KeyState::Pending(der) => Uint8Array::from(der.as_bytes()),
        };
        let algorithm = Object::new();
        Reflect::set(&algorithm, &"name".into(), &ALGORITHM.into()).map_err(js_error)?;
        Reflect::set(&algorithm, &"hash".into(), &HASH.into()).map_err(js_error)?;
        let usages = Array::of1(&"sign".into());
        let promise = subtle
            .import_key_with_object("pkcs8", &der, &algorithm, false, &usages)
            .map_err(js_error)?;
        let key: CryptoKey = JsFuture::from(promise)
            .await
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| SignError("the key import returned no CryptoKey".into()))?;
        // The DER bytes are dropped here: only the non-extractable key stays.
        *self.key.borrow_mut() = KeyState::Imported(key.clone());
        Ok(key)
    }
}

impl Signer for WebCryptoSigner {
    async fn sign_rs256(&self, message: &[u8]) -> Result<Vec<u8>, SignError> {
        let subtle = subtle()?;
        let key = self.key(&subtle).await?;
        let promise = subtle
            .sign_with_str_and_u8_array(ALGORITHM, &key, message)
            .map_err(js_error)?;
        let signature: ArrayBuffer = JsFuture::from(promise)
            .await
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| SignError("the signature is not an ArrayBuffer".into()))?;
        Ok(Uint8Array::new(&signature).to_vec())
    }
}

/// The `SubtleCrypto` of the runtime: `crypto.subtle` on the global scope.
fn subtle() -> Result<SubtleCrypto, SignError> {
    let global: WorkerGlobalScope = js_sys::global().unchecked_into();
    global
        .crypto()
        .map(|crypto| crypto.subtle())
        .map_err(|_| SignError("the runtime has no Web Crypto API".into()))
}

/// The message of a JavaScript error. Web Crypto errors name the operation, never the key.
fn js_error(error: JsValue) -> SignError {
    SignError(worker::Error::from(error).to_string())
}

/// The client of the run: `Fetch`, Web Crypto, and the check point of issue #14 over the ledgers
/// of the Durable Objects.
type Client = GitHubClient<FetchHttp, WebCryptoSigner, ManagedGuard<DurableCap>>;

/// The GitHub port of the run: the client of the factory's App, or why it is not configured.
pub struct GitHubPort {
    client: Result<Client, String>,
}

impl fmt::Debug for GitHubPort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.client {
            Ok(client) => formatter.debug_tuple("GitHubPort").field(client).finish(),
            Err(reason) => formatter
                .debug_tuple("GitHubPort::Missing")
                .field(reason)
                .finish(),
        }
    }
}

impl GitHubPort {
    /// The GitHub port of `env`: the App of its variables, with the key of its secret, and the
    /// check point of `writes` over the ledgers of the `WRITE_CAP` binding. A missing or invalid
    /// binding makes every write fail with the reason, which never quotes the key.
    #[must_use]
    pub fn from_env(env: &Env, writes: &GitHubWriteSettings) -> Self {
        Self {
            client: client(env, writes),
        }
    }
}

impl GitHubWriter for GitHubPort {
    type Archive = <FetchHttp as GitHubHttp>::Download;

    async fn resolve_base(
        &self,
        request: &ReadRequest<'_>,
        branch: Option<&str>,
        commit: Option<&str>,
        now: Timestamp,
    ) -> Result<RunBase, GitHubError> {
        match &self.client {
            Ok(client) => client.resolve_base(request, branch, commit, now).await,
            Err(reason) => Err(GitHubError::NotConfigured(reason.clone())),
        }
    }

    async fn archive(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Self::Archive, GitHubError> {
        match &self.client {
            Ok(client) => client.archive(request, commit, now).await,
            Err(reason) => Err(GitHubError::NotConfigured(reason.clone())),
        }
    }

    async fn hard_gate_file(
        &self,
        request: &ReadRequest<'_>,
        commit: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<u8>>, GitHubError> {
        match &self.client {
            Ok(client) => client.hard_gate_file(request, commit, now).await,
            Err(reason) => Err(GitHubError::NotConfigured(reason.clone())),
        }
    }

    async fn write(
        &self,
        request: &WriteRequest<'_>,
        now: Timestamp,
    ) -> Result<Written, GitHubError> {
        match &self.client {
            Ok(client) => client.write(request, now).await,
            Err(reason) => Err(GitHubError::NotConfigured(reason.clone())),
        }
    }
}

/// The App that `env` configures: its settings, and the signer of its JWT. The error names what is
/// missing, never the key.
pub(crate) fn app(env: &Env) -> Result<(GitHubSettings, WebCryptoSigner), String> {
    let var = |name: &str| {
        env.var(name)
            .map(|value| value.to_string())
            .map_err(|_| format!("the variable {name} is not set"))
    };
    let settings = GitHubSettings::new(&var(CLIENT_ID_VAR)?, &var(FORK_OWNER_VAR)?)
        .map_err(|error| error.to_string())?;
    let pem = env
        .secret(PRIVATE_KEY_SECRET)
        .map_err(|_| format!("the secret {PRIVATE_KEY_SECRET} is not set"))?
        .to_string();
    // The error names the format, never the key.
    let key = pkcs8_der(&pem).map_err(|error| format!("{PRIVATE_KEY_SECRET}: {error}"))?;
    Ok((settings, WebCryptoSigner::new(key)))
}

/// The client of the App that `env` configures, behind the check point of `writes`.
fn client(env: &Env, writes: &GitHubWriteSettings) -> Result<Client, String> {
    let (settings, signer) = app(env)?;
    let guard = ManagedGuard::new(writes.clone(), settings.clone(), DurableCap::from_env(env));
    Ok(GitHubClient::new(FetchHttp, signer, guard, settings))
}
