// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The request and the reply of the Anthropic Messages API (`POST /v1/messages`).
//!
//! Only the fields that Krixis sends or reads are typed. A reply may hold more fields: they are
//! ignored, because the API adds output values without a new version.
//!
//! Content blocks stay JSON values. The conversation sends the content of each reply back as the
//! API returned it, `thinking` blocks included, so that no block loses a field that Krixis does not
//! know. Object keys come back sorted, which the API does not read.
//!
//! Reference: <https://platform.claude.com/docs/en/api/messages/create>, checked on 2026-12-02.

use core::fmt;

use krixis_core::id::ToolCallId;
use krixis_core::units::Cost;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cost::PriceTable;

/// The path of the Messages API, after the base URL of the provider or of the gateway.
pub const MESSAGES_PATH: &str = "/v1/messages";

/// The value of the `anthropic-version` header: the latest API version on 2026-12-02.
///
/// It removes `temperature`, `top_p` and `top_k`, which Krixis never sends.
/// Reference: <https://platform.claude.com/docs/en/api/versioning>.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";

/// The body of one Messages API call.
///
/// Krixis sends no `tool_choice`, no `thinking` and no sampling parameter: the API default applies.
/// A forced `tool_choice` and a disabled `thinking` are refused by recent models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesRequest {
    /// The model id, such as `claude-opus-5-5`.
    pub model: String,
    /// The maximum number of tokens to generate.
    pub max_tokens: u32,
    /// The system prompt.
    pub system: String,
    /// The tools that the model may call. A request with none, such as the request of the fallback
    /// decider, sends no `tools` field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    /// The conversation so far. It starts and ends with a user message.
    pub messages: Vec<Message>,
    /// The effort of the model and the format of its reply, when either is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
}

/// A tool that the model may call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// The name of the tool, as the model calls it.
    pub name: String,
    /// What the tool does, for the model.
    pub description: String,
    /// The JSON Schema of the input of the tool.
    pub input_schema: Value,
}

/// One message of the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Who wrote the message.
    pub role: Role,
    /// The content blocks of the message, as JSON values.
    pub content: Vec<Value>,
}

impl Message {
    /// A user message with one text block.
    #[must_use]
    pub fn user_text(text: &str) -> Self {
        Self {
            role: Role::User,
            content: vec![json!({ "type": "text", "text": text })],
        }
    }
}

/// The author of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Krixis: the task of the agent and the tool results.
    User,
    /// The model.
    Assistant,
}

/// The `output_config` of a request.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutputConfig {
    /// How much the model thinks and how many tokens it spends. `None` keeps the default of the
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The format of the reply. `None` lets the model answer in free text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<OutputFormat>,
}

/// The format of a reply: structured outputs (`output_config.format`).
///
/// The model returns one JSON object that follows the schema, in the text block of the reply. The
/// API compiles the schema into a grammar and constrains the decoding with it. A refusal
/// (`stop_reason: "refusal"`) or a reply cut at `max_tokens` may not follow the schema.
///
/// Reference: <https://platform.claude.com/docs/en/build-with-claude/structured-outputs>, checked
/// on 2026-12-10. The schema may use `enum` on strings, `required` and `additionalProperties:
/// false`, which every object must set; it may not use numeric constraints such as `minimum`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputFormat {
    /// `{"type": "json_schema", "schema": ...}`: a JSON object that follows `schema`.
    JsonSchema {
        /// The JSON Schema of the reply.
        schema: Value,
    },
}

/// The effort of the model. Which levels a model accepts, and its default, depend on the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    /// `low`.
    Low,
    /// `medium`.
    Medium,
    /// `high`.
    High,
    /// `xhigh`.
    Xhigh,
    /// `max`.
    Max,
}

/// A `tool_result` block that answers the `tool_use` block `id`.
pub(crate) fn tool_result_block(id: &ToolCallId, content: &str, is_error: bool) -> Value {
    if is_error {
        json!({
            "type": "tool_result",
            "tool_use_id": id.as_str(),
            "content": content,
            "is_error": true,
        })
    } else {
        json!({
            "type": "tool_result",
            "tool_use_id": id.as_str(),
            "content": content,
        })
    }
}

/// The reply of one Messages API call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesResponse {
    /// The id of the reply.
    pub id: String,
    /// The model that answered.
    pub model: String,
    /// The content blocks of the reply, as JSON values.
    pub content: Vec<Value>,
    /// Why the model stopped. `None` only in a malformed reply.
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    /// Why the model refused, with a `refusal` stop reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<StopDetails>,
    /// The tokens of the call, or `None` when the reply reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

impl MessagesResponse {
    /// The cost of the call, from its `usage`, or `None` when the reply reports no usage.
    ///
    /// A reply that [`Conversation::apply_reply`](crate::Conversation::apply_reply) refuses still
    /// costs this: the run charges it with `CommandFailed`.
    #[must_use]
    pub fn cost(&self, prices: &PriceTable) -> Option<Cost> {
        self.usage.as_ref().map(|usage| prices.cost(usage))
    }
}

/// Why the model stopped.
///
/// Reference: the `stop_reason` of the Messages API, and
/// <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons>. The API may add
/// values: they deserialize as [`StopReason::Other`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum StopReason {
    /// `end_turn`: the model reached a natural stopping point.
    EndTurn,
    /// `max_tokens`: the reply reached `max_tokens` or the model's maximum.
    MaxTokens,
    /// `stop_sequence`: the model generated a custom stop sequence. Krixis sends none.
    StopSequence,
    /// `tool_use`: the model calls one or more tools.
    ToolUse,
    /// `pause_turn`: the API paused a long turn of server tools. Krixis declares no server tool.
    PauseTurn,
    /// `refusal`: the model declined to answer.
    Refusal,
    /// `model_context_window_exceeded`: the reply filled the context window of the model.
    ModelContextWindowExceeded,
    /// A value that this version of Krixis does not know.
    Other(String),
}

impl StopReason {
    /// The value of the stop reason in the API.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::StopSequence => "stop_sequence",
            Self::ToolUse => "tool_use",
            Self::PauseTurn => "pause_turn",
            Self::Refusal => "refusal",
            Self::ModelContextWindowExceeded => "model_context_window_exceeded",
            Self::Other(value) => value,
        }
    }
}

impl From<String> for StopReason {
    fn from(value: String) -> Self {
        match value.as_str() {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "tool_use" => Self::ToolUse,
            "pause_turn" => Self::PauseTurn,
            "refusal" => Self::Refusal,
            "model_context_window_exceeded" => Self::ModelContextWindowExceeded,
            _ => Self::Other(value),
        }
    }
}

impl From<StopReason> for String {
    fn from(reason: StopReason) -> Self {
        match reason {
            StopReason::Other(value) => value,
            known => known.as_str().to_owned(),
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why the model refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDetails {
    /// The policy category of the refusal, such as `cyber`, or `None` when it has none.
    #[serde(default)]
    pub category: Option<String>,
    /// A human-readable explanation. Its text is not stable.
    #[serde(default)]
    pub explanation: Option<String>,
}

/// The token counts of one call, from the `usage` object of the reply.
///
/// The input of a call is `input_tokens` plus `cache_creation_input_tokens` plus
/// `cache_read_input_tokens`. `output_tokens` already counts the thinking tokens. The other fields
/// of `usage`, such as `speed`, `service_tier` and `server_tool_use`, are not read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Usage {
    /// The input tokens that were neither written to nor read from the cache.
    pub input_tokens: u64,
    /// The output tokens, thinking included.
    pub output_tokens: u64,
    /// The input tokens written to the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// The input tokens read from the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    /// The cache writes, by time to live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
}

/// The cache writes of one call, by time to live.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheCreation {
    /// The input tokens written to a 5 minute cache entry.
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
    /// The input tokens written to a 1 hour cache entry.
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{
        Effort, Message, MessagesRequest, MessagesResponse, OutputConfig, OutputFormat, StopReason,
        Usage,
    };

    #[test]
    fn a_json_schema_format_goes_in_the_output_config_and_no_tools_field_is_sent() {
        let request = MessagesRequest {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 16_000,
            system: "Answer.".to_owned(),
            tools: Vec::new(),
            messages: vec![Message::user_text("Questions")],
            output_config: Some(OutputConfig {
                effort: Some(Effort::Low),
                format: Some(OutputFormat::JsonSchema {
                    schema: json!({"type": "object", "additionalProperties": false}),
                }),
            }),
        };

        let body = serde_json::to_value(&request).expect("should write a request");

        assert_eq!(
            body,
            json!({
                "model": "claude-opus-5-5",
                "max_tokens": 16_000,
                "system": "Answer.",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "Questions"}]}],
                "output_config": {
                    "effort": "low",
                    "format": {
                        "type": "json_schema",
                        "schema": {"type": "object", "additionalProperties": false}
                    }
                }
            })
        );
    }

    #[test]
    fn every_documented_stop_reason_round_trips() {
        for value in [
            "end_turn",
            "max_tokens",
            "stop_sequence",
            "tool_use",
            "pause_turn",
            "refusal",
            "model_context_window_exceeded",
        ] {
            let reason: StopReason =
                serde_json::from_value(json!(value)).expect("should read a stop reason");
            assert!(
                !matches!(reason, StopReason::Other(_)),
                "{value} should be a known stop reason"
            );
            assert_eq!(reason.as_str(), value);
            assert_eq!(
                serde_json::to_value(&reason).expect("should write a stop reason"),
                json!(value)
            );
        }
    }

    #[test]
    fn an_unknown_stop_reason_keeps_its_value() {
        let reason: StopReason =
            serde_json::from_value(json!("new_reason")).expect("should read a stop reason");

        assert_eq!(reason, StopReason::Other("new_reason".to_owned()));
        assert_eq!(reason.to_string(), "new_reason");
    }

    #[test]
    fn a_reply_ignores_the_fields_that_krixis_does_not_read() {
        let reply: MessagesResponse = serde_json::from_value(json!({
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "Hello"}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "stop_details": null,
            "container": null,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_creation_input_tokens": null,
                "cache_read_input_tokens": 0,
                "output_tokens_details": {"thinking_tokens": 2},
                "server_tool_use": null,
                "service_tier": "standard",
                "speed": "standard",
                "inference_geo": "us"
            }
        }))
        .expect("should read a reply");

        assert_eq!(reply.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(
            reply.usage,
            Some(Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: Some(0),
                cache_creation: None,
            })
        );
    }
}
