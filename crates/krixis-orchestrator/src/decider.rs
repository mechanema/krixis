// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The transport of the fallback decider: the Anthropic Messages API, through the model client of
//! the run (issue #86).
//!
//! [`MessagesTransport`] turns the [`GenerationRequest`] of
//! [`FallbackDecider`](krixis_decider::FallbackDecider) into one Messages API request, sends it with
//! any [`ModelClient`], and reads the reply. The Worker brings [`GatewayClient`] over its `fetch`:
//! the gateway, the gateway token and the headers of the agent loop (issue #33). The tests bring
//! recorded replies.
//!
//! # Constrained decoding
//!
//! The request carries the JSON Schema of the rubric in `output_config.format`, as
//! `{"type": "json_schema", "schema": ...}`: structured outputs. The model then returns one JSON
//! object that follows the schema, in the text block of the reply. Checked on 2026-12-10:
//!
//! - The schema of the fallback decider fits the limits of structured outputs: string `enum`
//!   values, `required` and `additionalProperties: false` on every object, no numeric constraint,
//!   no optional property and no union ([Anthropic: structured outputs]).
//! - A refusal (`stop_reason: "refusal"`) and a reply cut at `max_tokens` may not follow the schema
//!   ([Anthropic: structured outputs]).
//! - A forced tool (`tool_choice` `any` or `tool`) with an input schema is the other way to get a
//!   fixed JSON shape. Claude Fable 5.2 and 5.1, Claude Mythos 5.2 and 5.1, Claude Opus 5.5 and
//!   Claude Sonnet 5.5 return HTTP 400 on it, and the same page points to structured outputs for a
//!   reply in a fixed JSON shape. On the other models, a forced call skips thinking
//!   ([Anthropic: define tools]). The transport therefore sends no `tools` and no `tool_choice`.
//! - Thinking is free of the grammar, which applies to the final text only
//!   ([Anthropic: structured outputs]). Claude Opus 5.5 always thinks ([Anthropic: models
//!   overview]), so the reply can hold `thinking` blocks before its text: the transport reads the
//!   `text` blocks only.
//! - The request sends no `thinking`, no sampling parameter and no `fallbacks`. With server-side
//!   fallbacks, another model could answer while the decision record, the cache key and the
//!   calibrations name the model of the settings.
//!
//! The gateway reaches Anthropic on its provider-native endpoint, whose requests take "the native
//! API format" of the provider ([AI Gateway: provider native], [AI Gateway: Anthropic]). No
//! Cloudflare page checked on 2026-12-10 names `output_config`, nor says that the gateway forwards
//! the body unchanged: the first decision of a deployed run checks it (issue #87).
//!
//! # The reply
//!
//! The transport decides on `stop_reason`, never on the text:
//!
//! | `stop_reason`                                 | Result                                               |
//! | --------------------------------------------- | ---------------------------------------------------- |
//! | `end_turn`                                    | The text blocks, joined: the decider reads them.     |
//! | `refusal`                                     | [`Generation::Refused`]: every answer is unreadable. |
//! | `max_tokens`, `model_context_window_exceeded` | A [`TransportError`]: the reply was cut off.         |
//! | Any other value, or none                      | A [`TransportError`].                                |
//!
//! A failed call, such as an HTTP error of the gateway or error 2044, is a [`TransportError`] with
//! the message of the model client, which holds no credential and no byte of the reply. The
//! decider turns each [`TransportError`] into `CommandFailed`, and the command retries apply
//! (`docs/specification.md`, section 7, "Answers").
//!
//! [`GatewayClient`]: crate::gateway::GatewayClient
//! [Anthropic: structured outputs]: https://platform.claude.com/docs/en/build-with-claude/structured-outputs
//! [Anthropic: define tools]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools
//! [Anthropic: models overview]: https://platform.claude.com/docs/en/about-claude/models/overview
//! [AI Gateway: provider native]: https://developers.cloudflare.com/ai-gateway/usage/providers/
//! [AI Gateway: Anthropic]: https://developers.cloudflare.com/ai-gateway/usage/providers/anthropic/

use alloc::string::String;
use alloc::vec::Vec;

use krixis_agent::messages::{Effort, Message, OutputConfig, OutputFormat, StopReason};
use krixis_agent::{MessagesRequest, MessagesResponse, ModelClient};
use krixis_core::decision::ProviderRef;
use krixis_decider::{Generation, GenerationRequest, Transport, TransportError};
use serde::{Deserialize, Serialize};

/// The provider name of the fallback decider in its decision records: Anthropic, whose model
/// answers. AI Gateway is the route, not the provider.
pub const PROVIDER: &str = "anthropic";

/// The settings of the fallback decider (issue #86): `decider` in the settings of the loop.
///
/// The model of the decider is a setting, like the model of the agents: a change of model needs no
/// new build, and starts again from the uncalibrated thresholds, since the calibrations are per
/// provider, model and rubric version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeciderSettings {
    /// The model id, such as `claude-opus-5-5`. It must support structured outputs.
    pub model: String,
    /// The maximum number of tokens of one reply, thinking included. A reply that reaches it is
    /// cut off, and fails its call.
    pub max_tokens: u32,
    /// The effort of the model. `None` keeps the default of the model, which differs between
    /// models: set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

impl DeciderSettings {
    /// The provider of the decision records: [`PROVIDER`], the model id, and the model id again as
    /// the model version.
    ///
    /// "Every Claude model ID is a pinned snapshot, including the dateless IDs used from the 4.6
    /// generation on" ([Anthropic: models overview], checked on 2026-12-10). So the model id is the
    /// version that the cache key and the calibrations key on.
    ///
    /// [Anthropic: models overview]: https://platform.claude.com/docs/en/about-claude/models/overview
    #[must_use]
    pub fn provider(&self) -> ProviderRef {
        ProviderRef::new(PROVIDER, self.model.clone(), self.model.clone())
    }
}

/// The transport of the fallback decider: one Messages API request per decision, sent with a
/// [`ModelClient`].
#[derive(Debug, Clone)]
pub struct MessagesTransport<C> {
    client: C,
    max_tokens: u32,
    effort: Option<Effort>,
}

impl<C> MessagesTransport<C> {
    /// A transport that sends through `client`, with the token limit and the effort of
    /// `settings`.
    #[must_use]
    pub const fn new(client: C, settings: &DeciderSettings) -> Self {
        Self {
            client,
            max_tokens: settings.max_tokens,
            effort: settings.effort,
        }
    }

    /// Returns the model client.
    #[must_use]
    pub const fn client(&self) -> &C {
        &self.client
    }

    /// Returns the Messages API request of `request`: its model, its system prompt, one user
    /// message with its prompt, and its schema in `output_config.format`.
    #[must_use]
    pub fn messages_request(&self, request: &GenerationRequest) -> MessagesRequest {
        MessagesRequest {
            model: request.model.clone(),
            max_tokens: self.max_tokens,
            system: request.system.clone(),
            tools: Vec::new(),
            messages: vec![Message::user_text(&request.prompt)],
            output_config: Some(OutputConfig {
                effort: self.effort,
                format: Some(OutputFormat::JsonSchema {
                    schema: request.schema.clone(),
                }),
            }),
        }
    }
}

impl<C: ModelClient> Transport for MessagesTransport<C> {
    async fn generate(&self, request: &GenerationRequest) -> Result<Generation, TransportError> {
        let reply = self
            .client
            .send(&self.messages_request(request))
            .await
            .map_err(|error| TransportError::new(error.to_string()))?;
        generation(&reply)
    }
}

/// What the model returned, from the stop reason of `reply`.
fn generation(reply: &MessagesResponse) -> Result<Generation, TransportError> {
    match &reply.stop_reason {
        Some(StopReason::EndTurn) => Ok(Generation::Text(text(reply))),
        Some(StopReason::Refusal) => Ok(Generation::Refused),
        Some(StopReason::MaxTokens) => {
            let tokens = reply.usage.map_or_else(String::new, |usage| {
                format!(" after {} output tokens", usage.output_tokens)
            });
            Err(TransportError::new(format!(
                "the reply was cut off at max_tokens{tokens}: raise `max_tokens` under `decider` \
                 in the settings of the loop"
            )))
        }
        Some(StopReason::ModelContextWindowExceeded) => Err(TransportError::new(
            "the reply was cut off: it filled the context window of the model",
        )),
        Some(reason) => Err(TransportError::new(format!(
            "the reply stopped with {reason}, not end_turn"
        ))),
        None => Err(TransportError::new("the reply has no stop reason")),
    }
}

/// The text blocks of `reply`, joined in their order. The `thinking` blocks, and any other block,
/// are left out.
fn text(reply: &MessagesResponse) -> String {
    reply
        .content
        .iter()
        .filter(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("text"))
        .filter_map(|block| block.get("text").and_then(|text| text.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use krixis_agent::messages::Effort;
    use krixis_core::decision::ProviderRef;
    use similar_asserts::assert_eq;

    use super::{DeciderSettings, PROVIDER};

    #[test]
    fn the_provider_names_anthropic_and_the_model_of_the_settings() {
        let settings = DeciderSettings {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 16_000,
            effort: Some(Effort::Low),
        };

        assert_eq!(
            settings.provider(),
            ProviderRef::new(PROVIDER, "claude-opus-5-5", "claude-opus-5-5")
        );
        assert_eq!(PROVIDER, "anthropic");
    }

    #[test]
    fn the_settings_read_the_model_the_token_limit_and_the_effort() {
        let settings: DeciderSettings = serde_json::from_value(serde_json::json!({
            "model": "claude-opus-5-5",
            "max_tokens": 16_000,
            "effort": "low",
        }))
        .expect("the settings should parse");

        assert_eq!(settings.effort, Some(Effort::Low));
        assert!(
            serde_json::from_value::<DeciderSettings>(serde_json::json!({"model": "m"})).is_err(),
            "the token limit is required"
        );
    }
}
