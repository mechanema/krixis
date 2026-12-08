// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The Worker: the webhook route, and the ports of the ingress over the Workers runtime.
//!
//! Every decision is in [`crate::handler`]; this module only reads the request and the bindings,
//! signs with Web Crypto, fetches, sends to the queue, logs and answers.
//!
//! | Binding                       | Kind     | Holds                                                     |
//! | ----------------------------- | -------- | --------------------------------------------------------- |
//! | `GITHUB_WEBHOOK_SECRET`       | Secret   | The secret of the webhook.                                |
//! | `ROLE_LOOKUP_APP_PRIVATE_KEY` | Secret   | The key of the role lookup App, as PKCS#8 PEM.            |
//! | `ROLE_LOOKUP_APP_CLIENT_ID`   | Variable | The client ID of the role lookup App: the `iss` of its JWT. |
//! | `KRIXIS_INGRESS_SETTINGS`     | Variable | The lists, as JSON text ([`crate::settings`]).            |
//! | `KILL_SWITCH`                 | KV       | The global kill switch, key `state`: only `off` lets      |
//! |                               |          | triggers in. The namespace that `krixis-worker` binds too. |
//! | `INTAKE`                      | Queue    | The producer side of the intake queue.                    |
//!
//! The ingress holds nothing else: no LLM key, no Decision Model key, never the key of the
//! factory's GitHub App.
//!
//! # Signing
//!
//! The key of the role lookup App is imported for each delivery as a non-extractable `CryptoKey`
//! for `RSASSA-PKCS1-v1_5` with `SHA-256`, usable to sign only, as `krixis-worker` does for the
//! factory's App (`src/github.rs` there, mirrored here, not shared). The Workers runtime imports a
//! private key as `pkcs8` or `jwk`, so the operator converts the PKCS#1 file of GitHub once.
//!
//! # Logs
//!
//! Each delivery logs one JSON line: the outcome, its status and its reason, at error level for an
//! error. The headers of a delivery are logged only once its signature holds, cut to 64 bytes. No
//! line holds the body, a token, the JWT or a secret. A kill switch that cannot be read adds the
//! field `alert`, set to `krixis.kill_switch.unreadable`, as `krixis-worker` logs its alerts.

use core::fmt;

use krixis_core::run::KillSwitch;
use krixis_core::units::Timestamp;
use serde_json::json;
use web_sys::{CryptoKey, SubtleCrypto, WorkerGlobalScope};
use worker::js_sys::{self, Array, ArrayBuffer, Object, Reflect, Uint8Array};
use worker::wasm_bindgen::{JsCast as _, JsValue};
use worker::wasm_bindgen_futures::JsFuture;
use worker::{
    Date, Env, Fetch, Headers, KvStore, MessageBuilder, Method, Queue, QueueContentType, Request,
    RequestInit, Response, Result, console_error, console_log,
};

use crate::authorize::{LookupError, RoleLookup, RoleReply};
use crate::github::{self, Http, HttpError, HttpReply, Pkcs8Der, RoleLookupApp, SignError, Signer};
use crate::handler::{
    Config, Delivery, IntakeQueue, KillSwitchSource, Outcome, QueueError, SwitchError, handle,
};
use crate::names::Repository;
use crate::settings::{IngressSettings, SETTINGS_VAR, SettingsError};
use crate::signature::WebhookSecret;

/// The route of the webhook: the only one the Worker serves.
pub const WEBHOOK_PATH: &str = "/github/webhook";
/// The Worker secret that holds the webhook secret.
pub const WEBHOOK_SECRET: &str = "GITHUB_WEBHOOK_SECRET";
/// The Worker secret that holds the private key of the role lookup App, as PKCS#8 PEM.
pub const ROLE_LOOKUP_KEY_SECRET: &str = "ROLE_LOOKUP_APP_PRIVATE_KEY";
/// The variable that holds the client ID of the role lookup App.
pub const ROLE_LOOKUP_CLIENT_ID_VAR: &str = "ROLE_LOOKUP_APP_CLIENT_ID";
/// The producer binding of the intake queue.
pub const INTAKE_BINDING: &str = "INTAKE";

/// The Web Crypto name of `RS256`.
const ALGORITHM: &str = "RSASSA-PKCS1-v1_5";
/// The hash of `RS256`.
const HASH: &str = "SHA-256";
/// The longest header value that a log line keeps.
const LOGGED_HEADER_BYTES: usize = 64;

/// Serves one request: `POST /github/webhook`, or `404`.
///
/// # Errors
///
/// Returns an error when the request cannot be read or the answer cannot be built.
pub async fn fetch(mut request: Request, env: &Env) -> Result<Response> {
    if request.method() != Method::Post || request.path() != WEBHOOK_PATH {
        return Response::error("Not Found", 404);
    }
    let headers = request.headers();
    let signature = headers.get("X-Hub-Signature-256")?;
    let event = headers.get("X-GitHub-Event")?;
    let delivery_id = headers.get("X-GitHub-Delivery")?;
    let body = request.bytes().await?;
    let now = Timestamp(Date::now().as_millis());
    let config = Config {
        secret: env
            .secret(WEBHOOK_SECRET)
            .map_err(|_| format!("the secret {WEBHOOK_SECRET} is not set"))
            .and_then(|secret| {
                WebhookSecret::new(&secret.to_string()).map_err(|error| error.to_string())
            }),
        settings: env
            .var(SETTINGS_VAR)
            .map_err(|_| SettingsError::Missing)
            .and_then(|text| IngressSettings::parse(&text.to_string())),
        now,
    };
    let switch = KvSwitch(
        env.kv(KillSwitch::BINDING)
            .map_err(|error| format!("the binding {} is missing: {error}", KillSwitch::BINDING)),
    );
    let roles = Roles::from_env(env, now);
    let queue = QueuePort(
        env.queue(INTAKE_BINDING)
            .map_err(|error| format!("the binding {INTAKE_BINDING} is missing: {error}")),
    );
    let delivery = Delivery {
        signature: signature.as_deref(),
        event: event.as_deref(),
        delivery_id: delivery_id.as_deref(),
        body: &body,
    };
    let outcome = handle(&delivery, &config, &switch, &roles, &queue).await;
    log(&outcome, &delivery, &roles.warnings());
    let text = match &outcome {
        Outcome::Enqueued(run_id) => format!("enqueued {run_id}\n"),
        other => format!("{}\n", other.kind()),
    };
    Ok(Response::ok(text)?.with_status(outcome.status()))
}

/// Logs one JSON line for a delivery.
fn log(outcome: &Outcome, delivery: &Delivery<'_>, warnings: &[String]) {
    let signed = !matches!(outcome, Outcome::Unsigned(_));
    let header = |value: Option<&str>| {
        value
            .filter(|_| signed)
            .map(|value| value.chars().take(LOGGED_HEADER_BYTES).collect::<String>())
    };
    let line = json!({
        "krixis": "ingress",
        "outcome": outcome.kind(),
        "status": outcome.status(),
        "reason": outcome.to_string(),
        "event": header(delivery.event),
        "delivery": header(delivery.delivery_id),
        "warnings": warnings,
    });
    let line = match outcome.alert() {
        Some(alert) => {
            let mut line = line;
            line["alert"] = json!(alert);
            line
        }
        None => line,
    };
    if matches!(outcome, Outcome::Failed(_)) {
        console_error!("{line}");
    } else {
        console_log!("{line}");
    }
}

/// The role lookup App of the Worker, or why it is not configured.
enum Roles {
    App(RoleLookupApp<FetchHttp, WebCryptoSigner>),
    Missing(String),
}

impl Roles {
    fn from_env(env: &Env, now: Timestamp) -> Self {
        let client_id = match env.var(ROLE_LOOKUP_CLIENT_ID_VAR) {
            Ok(value) if !value.to_string().is_empty() => value.to_string(),
            _ => {
                return Self::Missing(format!(
                    "the variable {ROLE_LOOKUP_CLIENT_ID_VAR} is not set"
                ));
            }
        };
        let Ok(pem) = env.secret(ROLE_LOOKUP_KEY_SECRET) else {
            return Self::Missing(format!("the secret {ROLE_LOOKUP_KEY_SECRET} is not set"));
        };
        // The error names the format, never the key.
        match github::pkcs8_der(&pem.to_string()) {
            Ok(key) => Self::App(RoleLookupApp::new(
                FetchHttp,
                WebCryptoSigner { key },
                &client_id,
                now,
            )),
            Err(error) => Self::Missing(format!("{ROLE_LOOKUP_KEY_SECRET}: {error}")),
        }
    }

    fn warnings(&self) -> Vec<String> {
        match self {
            Self::App(app) => app.warnings(),
            Self::Missing(_) => Vec::new(),
        }
    }
}

impl RoleLookup for Roles {
    async fn role(
        &self,
        repository: &Repository,
        login: &str,
    ) -> core::result::Result<RoleReply, LookupError> {
        match self {
            Self::App(app) => app.role(repository, login).await,
            Self::Missing(reason) => Err(LookupError::NotConfigured(reason.clone())),
        }
    }
}

/// The kill switch: the key [`KillSwitch::KEY`] of the KV namespace bound as
/// [`KillSwitch::BINDING`], or why the binding is missing. Only the exact value `off` lets triggers
/// in ([`KillSwitch::from_stored`]).
struct KvSwitch(core::result::Result<KvStore, String>);

impl KillSwitchSource for KvSwitch {
    async fn read(&self) -> core::result::Result<KillSwitch, SwitchError> {
        let store = self
            .0
            .as_ref()
            .map_err(|error| SwitchError(error.clone()))?;
        let value = store
            .get(KillSwitch::KEY)
            .text()
            .await
            .map_err(|error| SwitchError(error.to_string()))?;
        Ok(KillSwitch::from_stored(value.as_deref()))
    }
}

/// The producer binding of the intake queue, or why it is missing.
struct QueuePort(core::result::Result<Queue, String>);

impl IntakeQueue for QueuePort {
    async fn send(&self, text: String) -> core::result::Result<(), QueueError> {
        let queue = self
            .0
            .as_ref()
            .map_err(|error| QueueError::NotConfigured(error.clone()))?;
        let message = MessageBuilder::new(text)
            .content_type(QueueContentType::Text)
            .build();
        queue
            .send::<String, _>(message)
            .await
            .map_err(|error| QueueError::Failed(error.to_string()))
    }
}

/// `worker::Fetch`, for the GitHub API.
struct FetchHttp;

impl FetchHttp {
    async fn fetch(
        method: github::Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpReply> {
        let request_headers = Headers::new();
        for (name, value) in headers {
            request_headers.set(name, value)?;
        }
        let mut init = RequestInit::new();
        init.with_method(match method {
            github::Method::Get => Method::Get,
            github::Method::Post => Method::Post,
            github::Method::Delete => Method::Delete,
        });
        init.with_headers(request_headers);
        if let Some(body) = body {
            init.with_body(Some(Uint8Array::from(body.as_slice()).into()));
        }
        let request = Request::new_with_init(url, &init)?;
        let mut response = Fetch::Request(request).send().await?;
        Ok(HttpReply {
            status: response.status_code(),
            body: response.bytes().await?,
        })
    }
}

impl Http for FetchHttp {
    async fn send(
        &self,
        method: github::Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> core::result::Result<HttpReply, HttpError> {
        // The error of `Fetch` names the request, never its headers.
        Self::fetch(method, url, headers, body)
            .await
            .map_err(|error| HttpError(error.to_string()))
    }
}

/// Signs the JWT of the role lookup App with the Web Crypto API of the Workers runtime.
struct WebCryptoSigner {
    key: Pkcs8Der,
}

impl fmt::Debug for WebCryptoSigner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WebCryptoSigner(<redacted>)")
    }
}

impl Signer for WebCryptoSigner {
    async fn sign_rs256(&self, message: &[u8]) -> core::result::Result<Vec<u8>, SignError> {
        let global: WorkerGlobalScope = js_sys::global().unchecked_into();
        let subtle: SubtleCrypto = global
            .crypto()
            .map(|crypto| crypto.subtle())
            .map_err(|_| SignError("the runtime has no Web Crypto API".to_owned()))?;
        let algorithm = Object::new();
        Reflect::set(&algorithm, &"name".into(), &ALGORITHM.into()).map_err(js_error)?;
        Reflect::set(&algorithm, &"hash".into(), &HASH.into()).map_err(js_error)?;
        let usages = Array::of1(&"sign".into());
        let der = Uint8Array::from(self.key.as_bytes());
        let promise = subtle
            .import_key_with_object("pkcs8", &der, &algorithm, false, &usages)
            .map_err(js_error)?;
        let key: CryptoKey = JsFuture::from(promise)
            .await
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| SignError("the key import returned no CryptoKey".to_owned()))?;
        let promise = subtle
            .sign_with_str_and_u8_array(ALGORITHM, &key, message)
            .map_err(js_error)?;
        let signature: ArrayBuffer = JsFuture::from(promise)
            .await
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| SignError("the signature is not an ArrayBuffer".to_owned()))?;
        Ok(Uint8Array::new(&signature).to_vec())
    }
}

/// The message of a JavaScript error. Web Crypto errors name the operation, never the key.
fn js_error(error: JsValue) -> SignError {
    SignError(worker::Error::from(error).to_string())
}

#[cfg(test)]
mod tests {
    use super::{INTAKE_BINDING, ROLE_LOOKUP_KEY_SECRET, WEBHOOK_SECRET};
    use crate::settings::{IngressSettings, SETTINGS_VAR};

    const WRANGLER: &str = include_str!("../wrangler.jsonc");
    const CONSUMER_WRANGLER: &str = include_str!("../../krixis-worker/wrangler.jsonc");

    #[test]
    fn the_local_settings_parse_and_manage_no_repository() {
        let key = format!("\"{SETTINGS_VAR}\":");
        let line = WRANGLER
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with(&key))
            .expect("wrangler.jsonc should set the settings");
        let literal = line[key.len()..].trim().trim_end_matches(',');
        let text: String = serde_json::from_str(literal).expect("should be a JSON string");

        let settings = IngressSettings::parse(&text).expect("should be valid settings");

        assert!(
            settings.managed_repositories.is_empty(),
            "nothing managed locally"
        );
        assert!(settings.is_factory("krixis-factory[bot]"));
    }

    #[test]
    fn the_bindings_of_wrangler_match_the_code() {
        assert!(WRANGLER.contains(&format!("\"binding\": \"{INTAKE_BINDING}\"")));
        assert!(WRANGLER.contains(&format!(
            "\"required\": [\"{WEBHOOK_SECRET}\", \"{ROLE_LOOKUP_KEY_SECRET}\"]"
        )));
        assert!(
            WRANGLER.contains("\"queue\": \"krixis-intake\"")
                && CONSUMER_WRANGLER.contains("\"queue\": \"krixis-intake\""),
            "the ingress should produce to the queue that krixis-worker consumes"
        );
    }
}
