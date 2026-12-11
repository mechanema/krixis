// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Reads the reply of the fallback decider's model into one response per question.
//!
//! The reply should follow the JSON Schema that the decider sent, but nothing is trusted: every
//! rule of "Unreadable answers" (`docs/specification.md`, section 7, "Answers") is checked again
//! here. `serde_json` keeps only the last of two properties of the same name, so the reply is read
//! with its own visitor, which keeps them all: two answers to one question are then seen, and not
//! silently dropped.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use krixis_core::decision::{Answer, QuestionKind, Score};
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::answers::{Confidence, Response, UnreadableReason};
use crate::rubric::Question;

/// The answer to a predicate that means `true`.
pub(crate) const YES: &str = "yes";
/// The answer to a predicate that means `false`.
pub(crate) const NO: &str = "no";
/// The answers to a score question.
pub(crate) const SCORES: [&str; 5] = ["1", "2", "3", "4", "5"];
/// The property of a question's reply that holds the answer.
pub(crate) const ANSWER: &str = "answer";
/// The property of a question's reply that holds the confidence.
pub(crate) const CONFIDENCE: &str = "confidence";

/// The properties of a JSON object, in their order, duplicates included.
pub(crate) struct Properties<T>(Vec<(String, T)>);

impl<T> Properties<T> {
    /// Returns the values of the properties named `name`.
    pub(crate) fn named<'properties>(
        &'properties self,
        name: &'properties str,
    ) -> impl Iterator<Item = &'properties T> {
        self.0
            .iter()
            .filter(move |(property, _)| property == name)
            .map(|(_, value)| value)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Properties<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PropertiesVisitor<T>(core::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for PropertiesVisitor<T> {
            type Value = Properties<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut properties = Vec::new();
                while let Some(property) = map.next_entry()? {
                    properties.push(property);
                }
                Ok(Properties(properties))
            }
        }

        deserializer.deserialize_map(PropertiesVisitor(core::marker::PhantomData))
    }
}

/// The reply to one question: an object, whose properties are kept with their duplicates, or any
/// other JSON value.
enum Entry {
    Object(Properties<Value>),
    Other,
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = Entry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                Properties::deserialize(MapAccessDeserializer::new(map)).map(Entry::Object)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                while sequence.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Entry::Other)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Entry::Other)
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

/// A reply of the model: one entry per question id, duplicates included.
pub(crate) struct Reply(Properties<Entry>);

impl Reply {
    /// Parses the text of a reply.
    ///
    /// # Errors
    ///
    /// Returns the parse error when the text is not one JSON object.
    pub(crate) fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text).map(Self)
    }

    /// Returns the response to `question`. A property for a question that the rubric does not have
    /// is never read.
    pub(crate) fn response(&self, question: &Question) -> Response {
        let mut entries = self.0.named(question.id.as_str());
        match (entries.next(), entries.next()) {
            (None, _) => Response::unreadable(UnreadableReason::Missing),
            (Some(_), Some(_)) => Response::unreadable(UnreadableReason::Duplicated),
            (Some(Entry::Other), None) => Response::unreadable(UnreadableReason::Missing),
            (Some(Entry::Object(properties)), None) => read_entry(question.kind, properties),
        }
    }
}

fn read_entry(kind: QuestionKind, properties: &Properties<Value>) -> Response {
    let answer = match single(properties, ANSWER) {
        Err(reason) => return Response::unreadable(reason),
        Ok(value) => match read_answer(kind, value) {
            Ok(answer) => answer,
            Err(reason) => return Response::unreadable(reason),
        },
    };
    let confidence = match single(properties, CONFIDENCE) {
        Err(UnreadableReason::Missing) => {
            return Response::unreadable(UnreadableReason::InvalidConfidence);
        }
        Err(reason) => return Response::unreadable(reason),
        Ok(value) => match value
            .as_f64()
            .and_then(|number| Confidence::try_from(number).ok())
        {
            Some(confidence) => confidence,
            None => return Response::unreadable(UnreadableReason::InvalidConfidence),
        },
    };
    Response::read(kind, answer, confidence)
}

/// Returns the one property named `name`: missing when there is none, duplicated when there are two
/// or more.
fn single<'properties>(
    properties: &'properties Properties<Value>,
    name: &'properties str,
) -> Result<&'properties Value, UnreadableReason> {
    let mut values = properties.named(name);
    match (values.next(), values.next()) {
        (None, _) => Err(UnreadableReason::Missing),
        (Some(_), Some(_)) => Err(UnreadableReason::Duplicated),
        (Some(value), None) => Ok(value),
    }
}

/// Reads an answer of the schema: `yes` or `no` for a predicate, a number from `1` to `5` for a
/// score, as strings.
fn read_answer(kind: QuestionKind, value: &Value) -> Result<Answer, UnreadableReason> {
    let Some(text) = value.as_str() else {
        return Err(UnreadableReason::WrongKind);
    };
    match kind {
        QuestionKind::Predicate { .. } => match text {
            YES => Ok(Answer::Predicate(true)),
            NO => Ok(Answer::Predicate(false)),
            _ => Err(UnreadableReason::WrongKind),
        },
        QuestionKind::Score { .. } => match text.parse::<f64>() {
            Ok(number) => Score::try_from(number)
                .map(Answer::Score)
                .map_err(|_| UnreadableReason::ScoreOutOfRange),
            Err(_) => Err(UnreadableReason::WrongKind),
        },
    }
}

#[cfg(test)]
mod tests {
    use krixis_core::decision::{Answer, Score};
    use serde_json::json;
    use similar_asserts::assert_eq;

    use super::Reply;
    use crate::answers::{Confidence, Response, UnreadableReason};
    use crate::rubric::Question;

    fn question(definition: serde_json::Value) -> Question {
        serde_json::from_value(definition).expect("question should deserialize")
    }

    fn predicate() -> Question {
        question(
            json!({"id": "PLAN-01", "text": "Does the plan do what the intent asks?",
                   "kind": "predicate", "expected": true, "blocking": true}),
        )
    }

    fn score() -> Question {
        question(
            json!({"id": "PLAN-13", "text": "Is the plan easy to review?", "kind": "score",
                   "min_score": 3, "blocking": false}),
        )
    }

    fn response(reply: &str, question: &Question) -> Response {
        Reply::parse(reply)
            .expect("reply should parse")
            .response(question)
    }

    fn unreadable(reason: UnreadableReason) -> Response {
        Response::unreadable(reason)
    }

    #[test]
    fn reads_answers_of_the_schema() {
        let reply = r#"{
            "PLAN-01": {"answer": "no", "confidence": 0.93},
            "PLAN-13": {"answer": "4", "confidence": 1}
        }"#;

        assert_eq!(
            response(reply, &predicate()),
            Response::Answered {
                answer: Answer::Predicate(false),
                confidence: Confidence::try_from(0.93).expect("0.93 should be a confidence"),
            }
        );
        assert_eq!(
            response(reply, &score()),
            Response::Answered {
                answer: Answer::Score(Score::try_from(4.0).expect("4 should be a score")),
                confidence: Confidence::try_from(1.0).expect("1 should be a confidence"),
            }
        );
    }

    #[test]
    fn a_question_with_no_reply_or_no_answer_is_missing() {
        for reply in [
            r#"{}"#,
            r#"{"PLAN-02": {"answer": "yes", "confidence": 0.9}}"#,
            r#"{"PLAN-01": {"confidence": 0.9}}"#,
            r#"{"PLAN-01": "yes"}"#,
            r#"{"PLAN-01": ["yes", 0.9]}"#,
            r#"{"PLAN-01": null}"#,
        ] {
            assert_eq!(
                response(reply, &predicate()),
                unreadable(UnreadableReason::Missing),
                "{reply}"
            );
        }
    }

    #[test]
    fn two_replies_or_two_answers_to_one_question_are_duplicated() {
        for reply in [
            r#"{"PLAN-01": {"answer": "yes", "confidence": 0.9},
                "PLAN-01": {"answer": "yes", "confidence": 0.9}}"#,
            r#"{"PLAN-01": {"answer": "yes", "answer": "no", "confidence": 0.9}}"#,
            r#"{"PLAN-01": {"answer": "yes", "confidence": 0.9, "confidence": 0.8}}"#,
        ] {
            assert_eq!(
                response(reply, &predicate()),
                unreadable(UnreadableReason::Duplicated),
                "{reply}"
            );
        }
    }

    #[test]
    fn an_answer_outside_the_schema_is_of_the_wrong_kind() {
        for (reply, question) in [
            (
                r#"{"PLAN-01": {"answer": "4", "confidence": 0.9}}"#,
                predicate(),
            ),
            (
                r#"{"PLAN-01": {"answer": true, "confidence": 0.9}}"#,
                predicate(),
            ),
            (
                r#"{"PLAN-01": {"answer": "maybe", "confidence": 0.9}}"#,
                predicate(),
            ),
            (
                r#"{"PLAN-13": {"answer": "yes", "confidence": 0.9}}"#,
                score(),
            ),
            (r#"{"PLAN-13": {"answer": 4, "confidence": 0.9}}"#, score()),
        ] {
            assert_eq!(
                response(reply, &question),
                unreadable(UnreadableReason::WrongKind),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_score_outside_one_to_five_is_out_of_range() {
        for answer in ["0", "6", "-1", "5.5", "NaN", "inf"] {
            let reply = format!(r#"{{"PLAN-13": {{"answer": "{answer}", "confidence": 0.9}}}}"#);

            assert_eq!(
                response(&reply, &score()),
                unreadable(UnreadableReason::ScoreOutOfRange),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_confidence_missing_not_a_number_or_outside_zero_to_one_is_invalid() {
        for confidence in [
            None,
            Some(r#""0.9""#),
            Some("null"),
            Some("-0.01"),
            Some("1.01"),
            Some("90"),
        ] {
            let reply = match confidence {
                None => String::from(r#"{"PLAN-01": {"answer": "yes"}}"#),
                Some(confidence) => {
                    format!(r#"{{"PLAN-01": {{"answer": "yes", "confidence": {confidence}}}}}"#)
                }
            };

            assert_eq!(
                response(&reply, &predicate()),
                unreadable(UnreadableReason::InvalidConfidence),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_reply_that_is_not_one_json_object_does_not_parse() {
        for reply in [
            "",
            "yes",
            "[]",
            r#"{"PLAN-01": {"answer": "yes""#,
            r#"{"PLAN-01": {}} trailing"#,
        ] {
            assert!(Reply::parse(reply).is_err(), "{reply:?} should not parse");
        }
    }
}
