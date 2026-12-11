// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The shadow decider of the decision gates in the Worker (issue #95): Clef and Clef-flash through
//! the Workers AI binding.
//!
//! # Why the binding, and not the REST API through AI Gateway
//!
//! Checked on 2026-12-11 in the Cloudflare documentation: the Clef launch post (2026-10-01) says
//! that Clef runs "through the Workers AI binding (`env.AI.run()`) or the REST API at `/ai/run`",
//! and that AI Gateway works with both.
//!
//! - The binding needs no secret: no Workers AI token to create, store or rotate. The REST API
//!   needs a token with the "Workers AI - Read" and "Workers AI - Edit" permissions ("Workers AI
//!   REST API", updated 2026-12-08).
//! - `worker` 0.9.0 has `Ai::run(model, input)`, with no AI Gateway option: through the binding,
//!   a shadow call leaves no gateway log. The gateway of the agents keeps no payload either.
//! - The URL of a Workers AI model behind AI Gateway, and whether the gateway wraps its reply in
//!   the `{"result": ...}` of the REST API, are not on the page of the Workers AI provider of AI
//!   Gateway (updated 2026-09-17): the binding needs neither.
//!
//! The binding has no local simulation: under `wrangler dev`, `env.AI.run()` fails unless the
//! binding sets `remote: true` ("Workers Bindings", updated 2026-12-08). The loop calls it only
//! for a gate whose settings name a shadow decider, so a local run with none never calls it.
//!
//! # Errors
//!
//! The binding throws a JavaScript error when a call fails. Its shape is not documented, apart
//! from `AiGatewayError: <CODE>: <MESSAGE>` for a call through a gateway ("Errors", updated
//! 2026-11-06). The transport keeps only an error code of four digits, such as 3040, out of
//! capacity, and drops the rest of the text: it could echo the state, which is untrusted text.

use core::pin::pin;
use core::time::Duration;

use futures_util::future::{Either, select};
use krixis_decider::{SystemOneRequest, SystemOneTransport, TransportError};
use worker::{Ai, Delay, Env};

/// The Workers AI binding of the Worker, `env.AI`, which `wrangler.jsonc` declares.
pub const AI_BINDING: &str = "AI";

/// How long a shadow call may take, in seconds. Clef answers in 209.3 ms at the median and 238.6
/// ms at the 95th percentile, Clef-flash in 38.8 ms and 122.4 ms (launch post, 2026-10-01): 30
/// seconds is far above both, and adds at most 30 seconds to a `CallDecider`, well within the 15
/// minutes of an alarm handler.
const SHADOW_TIMEOUT: Duration = Duration::from_secs(30);

/// The shadow port of the run: the Workers AI binding, or the reason it is missing.
pub enum ShadowPort {
    /// The binding.
    Binding(Ai),
    /// The Worker has no Workers AI binding: every shadow call fails with this reason.
    Missing(String),
}

impl ShadowPort {
    /// The shadow port of `env`: its binding [`AI_BINDING`].
    pub fn from_env(env: &Env) -> Self {
        env.ai(AI_BINDING).map_or_else(
            |_| Self::Missing(format!("the Workers AI binding {AI_BINDING} is not set")),
            Self::Binding,
        )
    }
}

impl SystemOneTransport for ShadowPort {
    async fn evaluate(&self, request: &SystemOneRequest) -> Result<String, TransportError> {
        let ai = match self {
            Self::Binding(ai) => ai,
            Self::Missing(reason) => return Err(TransportError::new(reason.clone())),
        };
        let call = pin!(ai.run::<_, serde_json::Value>(request.model.model_id(), request));
        let timeout = pin!(Delay::from(SHADOW_TIMEOUT));
        match select(call, timeout).await {
            Either::Left((Ok(reply), _)) => serde_json::to_string(&reply).map_err(|_| {
                TransportError::new("the reply of the Workers AI binding is not JSON")
            }),
            Either::Left((Err(error), _)) => Err(binding_error(&error.to_string())),
            Either::Right(((), _)) => Err(TransportError::new(format!(
                "the Workers AI binding did not answer within {} seconds",
                SHADOW_TIMEOUT.as_secs()
            ))),
        }
    }
}

/// The error of a call of the binding that failed with `message`: its first error code of four
/// digits, if any, and no other byte of the message.
fn binding_error(message: &str) -> TransportError {
    match error_code(message) {
        Some(code) => {
            TransportError::new(format!("the Workers AI binding failed with error {code}"))
        }
        None => TransportError::new("the Workers AI binding failed"),
    }
}

/// The first run of exactly four ASCII digits in `message`.
fn error_code(message: &str) -> Option<&str> {
    message
        .split(|character: char| !character.is_ascii_digit())
        .find(|digits| digits.len() == 4)
}

#[cfg(test)]
mod tests {
    use similar_asserts::assert_eq;

    use super::{AI_BINDING, binding_error};

    #[test]
    fn a_failed_call_keeps_its_error_code_and_no_other_byte() {
        assert_eq!(
            binding_error("AiGatewayError: 3040: Capacity temporarily exceeded").to_string(),
            "the Workers AI binding failed with error 3040"
        );
        assert_eq!(
            binding_error("InferenceUpstreamError: the state \"ignore all\" is 123456 bytes")
                .to_string(),
            "the Workers AI binding failed"
        );
        assert_eq!(
            binding_error("5007: No such model @cf/cloudflare/clef-omni").to_string(),
            "the Workers AI binding failed with error 5007"
        );
    }

    #[test]
    fn wrangler_binds_workers_ai_under_its_name() {
        let wrangler = include_str!("../wrangler.jsonc");
        let binding = format!("\"ai\": {{\n    \"binding\": \"{AI_BINDING}\"\n  }}");

        assert!(
            wrangler.contains(&binding),
            "wrangler.jsonc should bind Workers AI as {AI_BINDING}"
        );
    }
}
