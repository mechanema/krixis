// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The System One decider: a Decision Model of the System One API, such as Clef and Clef-flash on
//! Workers AI (issue #95).
//!
//! # The API
//!
//! Checked on 2026-12-11 in the raw input and output schemas of the model pages of Clef and
//! Clef-flash, which are the same for both models ([Clef], [Clef-flash]):
//!
//! - The request holds `model` (`clef` or `clef-flash`), `state` (a string, or structured data)
//!   and `questions`: 1 to 64 typed questions keyed by an id of letters, digits, `_`, `.` and `-`,
//!   100 characters at most.
//! - A `noul` question has a `type` and its `instructions`, and returns
//!   `{"type": "noul", "noul": p}`, where `p` is the probability that the answer is yes, from 0
//!   to 1. A `noul` answer has no `confidence` field: only `choice` and `score` answers have one
//!   ([Decision models], updated 2026-11-30).
//! - A `score` question needs `criteria`: 2 to 10 level descriptions, lowest first, indexed from
//!   0.
//! - The reply holds `model`, "the model that performed the evaluation", `answers`, keyed by the
//!   ids of the request, and `usage`.
//! - "Long text state is truncated to fit the model's token limit." The truncation is silent.
//!
//! # What the decider does
//!
//! - It sends each predicate of the rubric as a `noul` question, with the text of the question as
//!   `instructions`, and the context as `state`: the JSON text of its sections, as the fallback
//!   decider sends it, so that no text inside a section can close the section.
//! - It reads a `noul` answer from `p`: the answer is `p >= 0.5`, and its confidence is
//!   `max(p, 1 - p)`, the probability that the answer is right, as the fallback decider defines
//!   it (`docs/specification.md`, section 7, "Answers").
//! - It refuses a rubric with a score question, before any call: the rubrics hold no description
//!   per level, and their scores run from 1 to 5, not from 0.
//! - It refuses a request that may not fit the context window of the model, before any call,
//!   instead of letting the model cut the state without a word. See
//!   [`SystemOneModel::request_bound`].
//! - The model id names no version. The model version of the answers is the `model` field of the
//!   reply, and the cache key is computed with it, after the reply.
//!
//! [Clef]: https://developers.cloudflare.com/workers-ai/models/clef/
//! [Clef-flash]: https://developers.cloudflare.com/workers-ai/models/clef-flash/
//! [Decision models]: https://developers.cloudflare.com/workers-ai/concepts/decision-models/

use alloc::string::String;
use core::fmt;
use core::future::Future;

use krixis_core::decision::{Answer, ProviderRef, QuestionKind};
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::answers::{Confidence, ModelAnswers, Response, UnreadableReason};
use crate::cache_key::CacheKey;
use crate::context::Context;
use crate::decider::{DecideError, Decider};
use crate::fallback::TransportError;
use crate::reading::Properties;
use crate::rubric::{Question, Rubric};

/// The provider name of the System One decider in its answers: Workers AI, which hosts and runs
/// the model.
pub const PROVIDER: &str = "workers-ai";

/// The most questions of one request of the System One API.
pub const MAX_QUESTIONS: usize = 64;

/// The longest model version that the decider reads from a reply, in bytes. A longer `model` field
/// is not a model name: the reply is refused.
const MAX_MODEL_VERSION_BYTES: usize = 128;

/// A model of the System One API on Workers AI.
///
/// Checked on 2026-12-11 on the model pages ([Clef], [Clef-flash]):
///
/// | Model        | Model id                    | Parameters | Context window  | Input price             |
/// | ------------ | --------------------------- | ---------- | --------------- | ----------------------- |
/// | `clef`       | `@cf/cloudflare/clef`       | 27B        | 65,536 tokens   | $0.24 per million       |
/// | `clef-flash` | `@cf/cloudflare/clef-flash` | 9B         | 24,576 tokens   | $0.038 per million      |
///
/// Clef models charge no output token. The launch post of 2026-10-01 gives both models a context of
/// 64K tokens: the model page of Clef-flash gives 24,576, and the decider keeps the smaller one.
///
/// [Clef]: https://developers.cloudflare.com/workers-ai/models/clef/
/// [Clef-flash]: https://developers.cloudflare.com/workers-ai/models/clef-flash/
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, serde::Deserialize,
)]
pub enum SystemOneModel {
    /// Clef, 27B parameters.
    #[serde(rename = "clef")]
    Clef,
    /// Clef-flash, 9B parameters.
    #[serde(rename = "clef-flash")]
    ClefFlash,
}

impl SystemOneModel {
    /// The `model` field of a request: `clef` or `clef-flash`.
    #[must_use]
    pub const fn selector(self) -> &'static str {
        match self {
            Self::Clef => "clef",
            Self::ClefFlash => "clef-flash",
        }
    }

    /// The Workers AI model id, which the binding and the REST API name in each call.
    #[must_use]
    pub const fn model_id(self) -> &'static str {
        match self {
            Self::Clef => "@cf/cloudflare/clef",
            Self::ClefFlash => "@cf/cloudflare/clef-flash",
        }
    }

    /// The context window of the model, in tokens.
    #[must_use]
    pub const fn context_window(self) -> u64 {
        match self {
            Self::Clef => 65_536,
            Self::ClefFlash => 24_576,
        }
    }

    /// The largest request that the decider sends to the model, as [`measure`] counts it: seven
    /// eighths of the context window, read as bytes.
    ///
    /// The bound errs on the safe side:
    ///
    /// - A token of a byte-level tokenizer covers one byte of text or more, so a text has no more
    ///   tokens than bytes. Krixis estimates the cost of a model call on the same rule.
    /// - [`measure`] counts each character outside ASCII as its `\u` escape in JSON, 6 or 12 bytes,
    ///   in case the provider escapes the state before the model reads it.
    /// - Cloudflare documents neither the prompt template of the model nor how it renders the
    ///   questions: the last eighth of the window is left to them.
    ///
    /// The `usage.input_tokens` of the first replies of a deployed run check the bound (issue
    /// #87).
    #[must_use]
    pub const fn request_bound(self) -> u64 {
        self.context_window() - self.context_window() / 8
    }
}

impl fmt::Display for SystemOneModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.selector())
    }
}

/// One call of the System One API.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemOneRequest {
    /// The model to call.
    pub model: SystemOneModel,
    /// The JSON body of the request: `model`, `state` and `questions`.
    pub body: Value,
}

impl Serialize for SystemOneRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.body.serialize(serializer)
    }
}

/// The way the System One decider reaches its model, such as the Workers AI binding of the Worker,
/// or recorded replies in tests.
///
/// The future has no `Send` bound, like the [`Decider`]'s.
pub trait SystemOneTransport {
    /// Sends `request` to its model, and returns the reply as JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] when the call failed or timed out. Its message must hold no byte
    /// of the request: the state is untrusted text.
    fn evaluate(
        &self,
        request: &SystemOneRequest,
    ) -> impl Future<Output = Result<String, TransportError>>;
}

impl<T: SystemOneTransport> SystemOneTransport for &T {
    fn evaluate(
        &self,
        request: &SystemOneRequest,
    ) -> impl Future<Output = Result<String, TransportError>> {
        (**self).evaluate(request)
    }
}

/// A decider on a model of the System One API, through a [`SystemOneTransport`].
///
/// It sends each predicate as a `noul` question ([`request`](Self::request)), refuses a request
/// above [`SystemOneModel::request_bound`], and reads a `noul` answer `p` as the answer `p >= 0.5`
/// with the confidence `max(p, 1 - p)`; a `confidence` field of the reply is not read. Section 4 of
/// `docs/specification.md`, "Decision Providers", records the API and its sources. Each rule of
/// "Unreadable answers" (section 7) that a `noul` answer can break marks it unreadable:
///
/// | Reply to a question                                            | Reason              |
/// | -------------------------------------------------------------- | ------------------- |
/// | No entry, an entry that is not an object, or no `noul` field   | `missing`           |
/// | Two entries, or two `type` or `noul` fields in one entry       | `duplicated`        |
/// | A `type` other than `noul`, or a `noul` that is not a number   | `wrong_kind`        |
/// | A `noul` outside 0 to 1                                        | `invalid_confidence` |
///
/// An entry for a question that the rubric does not have is ignored. A reply that is not one JSON
/// object, or that has no `answers` object or no `model` name, fails the call.
#[derive(Clone, Debug)]
pub struct SystemOneDecider<T> {
    model: SystemOneModel,
    provider: ProviderRef,
    transport: T,
}

impl<T> SystemOneDecider<T> {
    /// Creates a decider that calls `model` through `transport`.
    #[must_use]
    pub fn new(model: SystemOneModel, transport: T) -> Self {
        Self {
            model,
            provider: ProviderRef::new(PROVIDER, model.model_id(), model.selector()),
            transport,
        }
    }

    /// Returns the model.
    #[must_use]
    pub const fn model(&self) -> SystemOneModel {
        self.model
    }

    /// Returns the transport.
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Returns the request that asks the questions of `rubric` about `context`.
    ///
    /// # Errors
    ///
    /// Returns [`DecideError::UnsupportedRubric`] when the rubric has no question, more than
    /// [`MAX_QUESTIONS`], or a score question.
    pub fn request(
        &self,
        rubric: &Rubric,
        context: &Context,
    ) -> Result<SystemOneRequest, DecideError> {
        if rubric.questions.is_empty() || rubric.questions.len() > MAX_QUESTIONS {
            return Err(DecideError::UnsupportedRubric(format!(
                "the rubric has {} questions: the System One API takes 1 to {MAX_QUESTIONS}",
                rubric.questions.len()
            )));
        }
        let mut questions = Map::new();
        for question in &rubric.questions {
            if let QuestionKind::Score { .. } = question.kind {
                return Err(DecideError::UnsupportedRubric(format!(
                    "{} is a score question: the System One API needs a description of each \
                     level, lowest first and indexed from 0, and the rubrics hold none",
                    question.id
                )));
            }
            questions.insert(
                String::from(question.id.as_str()),
                json!({"type": "noul", "instructions": question.text}),
            );
        }
        Ok(SystemOneRequest {
            model: self.model,
            body: json!({
                "model": self.model.selector(),
                "state": state(context),
                "questions": questions,
            }),
        })
    }
}

impl<T: SystemOneTransport> Decider for SystemOneDecider<T> {
    fn provider(&self) -> &ProviderRef {
        &self.provider
    }

    #[tracing::instrument(
        level = "debug",
        skip_all,
        fields(
            gate = ?rubric.gate,
            rubric_version = rubric.version.get(),
            model = %self.model
        )
    )]
    async fn decide(
        &self,
        rubric: &Rubric,
        context: &Context,
    ) -> Result<ModelAnswers, DecideError> {
        let request = self.request(rubric, context)?;
        let measured = measure(&request.body);
        let bound = self.model.request_bound();
        if measured > bound {
            return Err(DecideError::ContextTooLarge {
                model: self.model.model_id(),
                measured,
                bound,
            });
        }
        let text = self.transport.evaluate(&request).await?;
        let reply: Properties<Node> =
            serde_json::from_str(&text).map_err(DecideError::MalformedReply)?;
        let model_version = model_version(&reply)?;
        let answers = answers(&reply)?;
        let provider = ProviderRef::new(PROVIDER, self.model.model_id(), model_version);
        let cache_key = CacheKey::compute(&provider, rubric, context)?;
        Ok(ModelAnswers::new(
            rubric,
            &provider,
            cache_key,
            |question| response(answers, question),
        ))
    }
}

/// The state of a request: the context as the JSON text of its sections, pretty-printed, as the
/// fallback decider sends it. `{:#}` escapes every quote and control character of the sections.
fn state(context: &Context) -> String {
    let sections: Map<String, Value> = context
        .sections()
        .map(|(name, text)| (String::from(name), Value::from(text)))
        .collect();
    format!("{:#}", Value::Object(sections))
}

/// The size of a request body, as [`SystemOneModel::request_bound`] bounds it: the length of its
/// compact JSON, with each character outside ASCII counted as its `\u` escape, 6 bytes, or 12 for
/// a character outside the Basic Multilingual Plane.
#[must_use]
pub fn measure(body: &Value) -> u64 {
    body.to_string()
        .chars()
        .map(|character| match u32::from(character) {
            0..=0x7f => 1,
            0x80..=0xffff => 6,
            _ => 12,
        })
        .sum()
}

/// A JSON value of a reply, with the duplicate properties of every object kept: `serde_json` would
/// keep only the last one.
enum Node {
    Object(Properties<Node>),
    Text(String),
    Number(f64),
    Other,
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NodeVisitor;

        impl<'de> Visitor<'de> for NodeVisitor {
            type Value = Node;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                Properties::deserialize(MapAccessDeserializer::new(map)).map(Node::Object)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                while sequence.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Node::Other)
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(Node::Text(String::from(text)))
            }

            fn visit_f64<E: de::Error>(self, number: f64) -> Result<Self::Value, E> {
                Ok(Node::Number(number))
            }

            // A probability is at most 1: an integer beyond `u32` is out of range either way.
            fn visit_u64<E: de::Error>(self, number: u64) -> Result<Self::Value, E> {
                Ok(Node::Number(
                    u32::try_from(number).map_or(f64::INFINITY, f64::from),
                ))
            }

            fn visit_i64<E: de::Error>(self, number: i64) -> Result<Self::Value, E> {
                Ok(Node::Number(
                    i32::try_from(number).map_or(f64::NEG_INFINITY, f64::from),
                ))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Node::Other)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Node::Other)
            }
        }

        deserializer.deserialize_any(NodeVisitor)
    }
}

/// The one property named `name`: missing when there is none, duplicated when there are two or
/// more.
fn single<'properties>(
    properties: &'properties Properties<Node>,
    name: &'properties str,
) -> Result<&'properties Node, UnreadableReason> {
    let mut values = properties.named(name);
    match (values.next(), values.next()) {
        (None, _) => Err(UnreadableReason::Missing),
        (Some(_), Some(_)) => Err(UnreadableReason::Duplicated),
        (Some(value), None) => Ok(value),
    }
}

/// The model version of a reply: its `model` field, a name of 1 to [`MAX_MODEL_VERSION_BYTES`]
/// bytes.
fn model_version(reply: &Properties<Node>) -> Result<String, DecideError> {
    match single(reply, "model") {
        Ok(Node::Text(model)) if !model.is_empty() && model.len() <= MAX_MODEL_VERSION_BYTES => {
            Ok(model.clone())
        }
        Ok(_) => Err(DecideError::InvalidReply(format!(
            "its `model` field is not a model name of 1 to {MAX_MODEL_VERSION_BYTES} bytes"
        ))),
        Err(UnreadableReason::Duplicated) => Err(DecideError::InvalidReply(String::from(
            "it has two `model` fields",
        ))),
        Err(_) => Err(DecideError::InvalidReply(String::from(
            "it has no `model` field, which names the model version",
        ))),
    }
}

/// The `answers` object of a reply.
fn answers(reply: &Properties<Node>) -> Result<&Properties<Node>, DecideError> {
    match single(reply, "answers") {
        Ok(Node::Object(answers)) => Ok(answers),
        Ok(_) => Err(DecideError::InvalidReply(String::from(
            "its `answers` field is not an object",
        ))),
        Err(UnreadableReason::Duplicated) => Err(DecideError::InvalidReply(String::from(
            "it has two `answers` fields",
        ))),
        Err(_) => Err(DecideError::InvalidReply(String::from(
            "it has no `answers` object",
        ))),
    }
}

/// The response to `question`, from the entry of its id in `answers`.
fn response(answers: &Properties<Node>, question: &Question) -> Response {
    let entry = match single(answers, question.id.as_str()) {
        Ok(Node::Object(entry)) => entry,
        Ok(_) => return Response::unreadable(UnreadableReason::Missing),
        Err(reason) => return Response::unreadable(reason),
    };
    match single(entry, "type") {
        Ok(Node::Text(kind)) if kind == "noul" => {}
        Err(UnreadableReason::Duplicated) => {
            return Response::unreadable(UnreadableReason::Duplicated);
        }
        Ok(_) | Err(_) => return Response::unreadable(UnreadableReason::WrongKind),
    }
    let probability = match single(entry, "noul") {
        Ok(Node::Number(probability)) => *probability,
        Ok(_) => return Response::unreadable(UnreadableReason::WrongKind),
        Err(reason) => return Response::unreadable(reason),
    };
    if !(0.0..=1.0).contains(&probability) {
        return Response::unreadable(UnreadableReason::InvalidConfidence);
    }
    // `p` and `1 - p` are both within 0 to 1 here: the confidence always reads.
    match Confidence::try_from(probability.max(1.0 - probability)) {
        Ok(confidence) => Response::read(
            question.kind,
            Answer::Predicate(probability >= 0.5),
            confidence,
        ),
        Err(_) => Response::unreadable(UnreadableReason::InvalidConfidence),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::{SystemOneModel, measure};

    #[test]
    fn each_model_names_its_selector_its_id_and_its_window() {
        assert_eq!(
            [SystemOneModel::Clef, SystemOneModel::ClefFlash].map(|model| (
                model.selector(),
                model.model_id(),
                model.context_window(),
                model.request_bound()
            )),
            [
                ("clef", "@cf/cloudflare/clef", 65_536, 57_344),
                ("clef-flash", "@cf/cloudflare/clef-flash", 24_576, 21_504)
            ]
        );
        assert_eq!(
            serde_json::to_value([SystemOneModel::Clef, SystemOneModel::ClefFlash])
                .expect("the models should serialize"),
            json!(["clef", "clef-flash"])
        );
    }

    #[test]
    fn measure_counts_each_character_outside_ascii_as_its_escape() {
        // `{"s":"a"}` is 9 bytes. `é` is one character of the Basic Multilingual Plane, `🦀` one
        // outside it.
        assert_eq!(measure(&json!({"s": "a"})), 9);
        assert_eq!(measure(&json!({"s": "é"})), 8 + 6);
        assert_eq!(measure(&json!({"s": "🦀"})), 8 + 12);
        // A newline in a string is the two bytes of its escape.
        assert_eq!(measure(&json!({"s": "\n"})), 8 + 2);
    }
}
