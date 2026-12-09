// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The model client of the run: the Anthropic Messages API through Cloudflare AI Gateway.
//!
//! [`GatewayClient`] builds the request that `krixis-agent` describes in
//! [`krixis_agent::gateway`], sends it over an [`Http`] transport, and reads the reply. The Worker
//! brings the transport, over `worker::Fetch`; the tests bring a fake one. Checked against the
//! Cloudflare documentation on 2026-12-03:
//!
//! - The URL is `https://gateway.ai.cloudflare.com/v1/{account_id}/{gateway_id}/anthropic/v1/messages`
//!   ([AI Gateway: Anthropic]).
//! - The Worker authenticates to the gateway with `cf-aig-authorization: Bearer <gateway token>`
//!   ([AI Gateway: authentication]). The token is the only credential the Worker holds.
//! - The request carries no `x-api-key` and no `authorization` header. The gateway adds the stored
//!   key (BYOK, under its `default` alias) only when the request has no provider key header
//!   ([AI Gateway: BYOK]).
//! - `cf-aig-no-wholesale: true` blocks the fallback to Unified Billing. When the gateway finds no
//!   stored key, it answers HTTP 400 with error code 2044, "Customer-provided provider credentials
//!   are required for this request" ([AI Gateway: troubleshooting]). The client turns it into
//!   [`GatewayError::ProviderKeyMissing`], and the loop into `CommandFailed`: never a second request,
//!   never another route.
//! - `cf-aig-collect-log-payload: false` keeps the request and the reply out of the gateway logs
//!   (issue #17) ([AI Gateway: logging]).
//! - `cf-aig-request-timeout` ends a request that the provider does not answer in time
//!   ([AI Gateway: request handling]). The client sets it below the wall time of an alarm.
//!
//! The documentation gives the code and the status of error 2044, not the shape of its body: the
//! client finds the code in any `code` field of the JSON body. Any status other than 2XX fails the
//! call, whether or not it holds that code.
//!
//! [AI Gateway: Anthropic]: https://developers.cloudflare.com/ai-gateway/usage/providers/anthropic/
//! [AI Gateway: authentication]: https://developers.cloudflare.com/ai-gateway/configuration/authentication/
//! [AI Gateway: BYOK]: https://developers.cloudflare.com/ai-gateway/configuration/bring-your-own-keys/
//! [AI Gateway: troubleshooting]: https://developers.cloudflare.com/ai-gateway/reference/troubleshooting/
//! [AI Gateway: logging]: https://developers.cloudflare.com/ai-gateway/observability/logging/
//! [AI Gateway: request handling]: https://developers.cloudflare.com/ai-gateway/configuration/request-handling/

use core::fmt;

use krixis_agent::gateway::{AUTHORIZATION_HEADER, AiGateway, HEADERS};
use krixis_agent::{MessagesRequest, MessagesResponse, ModelClient};
use serde_json::Value;

use crate::redact::JsonError;

/// The error code of AI Gateway when a request needs a provider key and the gateway has none.
pub const PROVIDER_KEY_MISSING: u64 = 2044;

/// The header that sets the timeout of a request, in milliseconds.
pub const REQUEST_TIMEOUT_HEADER: &str = "cf-aig-request-timeout";

/// How deep the search for an error code goes in a JSON body.
const MAX_DEPTH: usize = 4;

/// One HTTP `POST`, as the host sends it: `worker::Fetch` in the Worker.
#[expect(
    async_fn_in_trait,
    reason = "no Send bound on purpose: the futures of worker::Fetch are not Send, and both hosts \
              await on one thread"
)]
pub trait Http {
    /// Sends `body` to `url` with `headers`, and reads the whole reply.
    ///
    /// # Errors
    ///
    /// Returns an [`HttpError`] when no reply came: the host could not send the request or read
    /// the reply. An HTTP error status is a reply.
    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<HttpReply, HttpError>;
}

/// The reply to an HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: Vec<u8>,
}

/// An HTTP request that got no reply. Its message holds no credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HttpError(pub String);

/// The AI Gateway token. It never shows in a `Debug` or `Display` output.
#[derive(Clone)]
pub struct GatewayToken(String);

impl GatewayToken {
    /// Wraps the token, as the host reads it from its secret binding.
    #[must_use]
    pub const fn new(token: String) -> Self {
        Self(token)
    }
}

impl fmt::Debug for GatewayToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("GatewayToken(<redacted>)")
    }
}

/// A model call through AI Gateway that failed.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The request could not be encoded.
    #[error("cannot encode the request: {0}")]
    Encode(#[source] serde_json::Error),
    /// No reply came.
    #[error("no reply from AI Gateway: {0}")]
    Unreachable(#[source] HttpError),
    /// Error 2044: the gateway has no stored key for Anthropic, and the fallback to Unified Billing
    /// is blocked. Store the key in AI Gateway (BYOK); the run never sends one.
    #[error(
        "AI Gateway error 2044: no Anthropic key is stored in the gateway (BYOK), and Krixis never \
         falls back to Unified Billing"
    )]
    ProviderKeyMissing,
    /// Another HTTP error, from the gateway or from Anthropic. The error keeps the length of the
    /// body, not the body, which can quote the request ([`crate::redact`]).
    #[error("AI Gateway answered HTTP {status}, with a body of {length} bytes")]
    Status {
        /// The HTTP status.
        status: u16,
        /// The length of the body, in bytes.
        length: usize,
    },
    /// A 2XX reply that is not a Messages API reply. The error keeps the position, not the
    /// message of `serde_json`, which quotes the reply ([`crate::redact`]).
    #[error("cannot decode the reply of the Messages API: {0}")]
    Decode(#[source] JsonError),
}

/// The model client of the run, through AI Gateway.
#[derive(Debug, Clone)]
pub struct GatewayClient<H> {
    http: H,
    url: String,
    authorization: GatewayToken,
    timeout_ms: String,
}

impl<H: Http> GatewayClient<H> {
    /// A client of `gateway`, authenticated with `token`, whose requests end after `timeout_ms`.
    #[must_use]
    pub fn new(http: H, gateway: &AiGateway, token: &GatewayToken, timeout_ms: u64) -> Self {
        Self {
            http,
            url: gateway.messages_url(),
            authorization: GatewayToken(format!("Bearer {}", token.0)),
            timeout_ms: timeout_ms.to_string(),
        }
    }

    /// The headers of a request: those of [`HEADERS`], the gateway token and the timeout.
    fn headers(&self) -> Vec<(&str, &str)> {
        let mut headers = HEADERS.to_vec();
        headers.push((AUTHORIZATION_HEADER, &self.authorization.0));
        headers.push((REQUEST_TIMEOUT_HEADER, &self.timeout_ms));
        headers
    }
}

impl<H: Http> ModelClient for GatewayClient<H> {
    type Error = GatewayError;

    async fn send(&self, request: &MessagesRequest) -> Result<MessagesResponse, Self::Error> {
        let body = serde_json::to_vec(request).map_err(GatewayError::Encode)?;
        let reply = self
            .http
            .post(&self.url, &self.headers(), body)
            .await
            .map_err(GatewayError::Unreachable)?;
        if (200..300).contains(&reply.status) {
            return serde_json::from_slice(&reply.body)
                .map_err(|error| GatewayError::Decode(error.into()));
        }
        Err(error_of(&reply))
    }
}

/// The error of a reply that is not a success.
fn error_of(reply: &HttpReply) -> GatewayError {
    let code = serde_json::from_slice::<Value>(&reply.body)
        .ok()
        .is_some_and(|body| has_code(&body, PROVIDER_KEY_MISSING, MAX_DEPTH));
    if reply.status == 400 && code {
        return GatewayError::ProviderKeyMissing;
    }
    GatewayError::Status {
        status: reply.status,
        length: reply.body.len(),
    }
}

/// Whether `value` holds a `code` field equal to `code`, at most `depth` levels down.
fn has_code(value: &Value, code: u64, depth: usize) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(name, field)| {
            (name == "code" && field.as_u64() == Some(code))
                || (depth > 0 && has_code(field, code, depth - 1))
        }),
        Value::Array(items) => {
            depth > 0 && items.iter().any(|item| has_code(item, code, depth - 1))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use krixis_agent::gateway::AiGateway;
    use krixis_agent::{MessagesRequest, ModelClient as _};
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{GatewayClient, GatewayError, GatewayToken, Http, HttpError, HttpReply};

    /// The URL and the headers of a request.
    type Request = (String, Vec<(String, String)>);

    /// A transport that records each request and answers with one reply.
    #[derive(Debug)]
    struct Recorder {
        reply: HttpReply,
        requests: RefCell<Vec<Request>>,
    }

    impl Http for &Recorder {
        async fn post(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            _body: Vec<u8>,
        ) -> Result<HttpReply, HttpError> {
            self.requests.borrow_mut().push((
                url.to_owned(),
                headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            ));
            Ok(self.reply.clone())
        }
    }

    fn recorder(status: u16, body: &serde_json::Value) -> Recorder {
        Recorder {
            reply: HttpReply {
                status,
                body: body.to_string().into_bytes(),
            },
            requests: RefCell::new(Vec::new()),
        }
    }

    fn client(http: &Recorder) -> GatewayClient<&Recorder> {
        let gateway = AiGateway {
            account_id: "account".to_owned(),
            gateway_id: "krixis".to_owned(),
        };
        GatewayClient::new(
            http,
            &gateway,
            &GatewayToken::new("test-gateway-token".to_owned()),
            600_000,
        )
    }

    fn request() -> MessagesRequest {
        MessagesRequest {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 16,
            system: String::new(),
            tools: Vec::new(),
            messages: Vec::new(),
            output_config: None,
        }
    }

    #[test]
    fn the_request_carries_the_gateway_token_and_no_provider_key() {
        let http = recorder(
            200,
            &json!({"id": "msg_1", "model": "m", "content": [], "stop_reason": "end_turn"}),
        );

        let reply =
            pollster::block_on(client(&http).send(&request())).expect("a 200 reply should decode");

        assert_eq!(reply.id, "msg_1");
        let requests = http.requests.borrow();
        let (url, headers) = &requests[0];
        assert_eq!(
            url,
            "https://gateway.ai.cloudflare.com/v1/account/krixis/anthropic/v1/messages"
        );
        let header = |name: &str| {
            headers
                .iter()
                .find(|(header, _)| header == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            header("cf-aig-authorization"),
            Some("Bearer test-gateway-token")
        );
        assert_eq!(header("cf-aig-no-wholesale"), Some("true"));
        assert_eq!(header("cf-aig-collect-log-payload"), Some("false"));
        assert_eq!(header("cf-aig-request-timeout"), Some("600000"));
        assert_eq!(header("x-api-key"), None);
        assert_eq!(header("authorization"), None);
    }

    #[test]
    fn error_2044_is_a_missing_provider_key() {
        for body in [
            json!({"success": false, "errors": [{"code": 2044, "message": "Customer-provided provider credentials are required for this request"}]}),
            json!({"success": false, "error": [{"code": 2044, "message": "m"}]}),
        ] {
            let http = recorder(400, &body);

            let result = pollster::block_on(client(&http).send(&request()));

            assert!(
                matches!(result, Err(GatewayError::ProviderKeyMissing)),
                "{body} should be error 2044, got {result:?}"
            );
        }
    }

    #[test]
    fn other_errors_keep_their_status() {
        let http = recorder(
            529,
            &json!({"type": "error", "error": {"type": "overloaded_error"}}),
        );

        let result = pollster::block_on(client(&http).send(&request()));

        assert!(
            matches!(result, Err(GatewayError::Status { status: 529, .. })),
            "got {result:?}"
        );
    }

    #[test]
    fn an_error_keeps_no_byte_of_the_reply() {
        let secret = "the model reply quotes a private file";
        let refused = recorder(500, &json!({"error": {"message": secret}}));
        let malformed = recorder(200, &json!({"content": secret}));

        for http in [refused, malformed] {
            let error = pollster::block_on(client(&http).send(&request()))
                .expect_err("the reply should fail the call");

            assert!(!error.to_string().contains(secret), "{error}");
            assert!(!format!("{error:?}").contains(secret), "{error:?}");
        }
    }

    #[test]
    fn the_token_never_shows_in_debug_output() {
        let http = recorder(200, &json!({}));
        let debug = format!("{:?}", client(&http));

        assert!(
            !debug.contains("test-gateway-token"),
            "the token should be redacted: {debug}"
        );
    }
}
