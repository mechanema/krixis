// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Decision Model trait of Krixis, with its mock and its provider adapters.
//!
//! The [`Decider`] trait takes a [`Rubric`] and a [`Context`], and returns the [`ModelAnswers`]:
//! one answer and one confidence for each question of the rubric, or the reason the answer is
//! unreadable. It does not pick the band of an answer nor the verdict of the gate: `krixis-policy`
//! does, from the answers and the thresholds (`docs/specification.md`, section 7, "Decision
//! Gates"), and builds the stored [`DecisionRecord`] of `krixis-core`.
//!
//! The gate, the provider, the rubric version, the kind of each question and each answer are the
//! types of [`krixis_core::decision`] and [`krixis_core::gate`]: the answers and the stored record
//! share them.
//!
//! Three deciders ship today:
//!
//! - [`MockDecider`] answers from a script, for tests and the local mode.
//! - [`FallbackDecider`] asks a generative model, with constrained decoding on a JSON Schema whose
//!   answers are `enum` values. It reaches the model through a [`Transport`], so that tests run on
//!   recorded replies, with no network.
//! - [`SystemOneDecider`] asks a model of the System One API, such as Clef on Workers AI, which
//!   returns the probability of yes for each predicate (issue #95). It reaches the model through a
//!   [`SystemOneTransport`], for the same reason. It runs in shadow: its answers decide no gate
//!   until #50 calibrates them.
//!
//! Provider adapters are written only after reading the provider's published API contract
//! (`docs/specification.md`, section 4, "Decision Providers").
//!
//! The answers carry a [`CacheKey`]: the SHA-256 hash of the canonical JSON of the provider, the
//! model, the model version, the whole rubric and the context.
//!
//! Target: Wasm (`wasm32-unknown-unknown`). The crate reads no clock, draws no random number and
//! starts no runtime, so the local mode can also run it natively.
//!
//! [`DecisionRecord`]: krixis_core::decision::DecisionRecord

extern crate alloc;

mod answers;
mod cache_key;
mod canonical;
mod context;
mod decider;
mod fallback;
mod mock;
mod reading;
mod rubric;
mod system_one;

pub use answers::{
    Confidence, ModelAnswers, QuestionRecord, Response, UnreadableReason, ValueError,
};
pub use cache_key::{CacheKey, CacheKeyError};
pub use canonical::{CanonicalJsonError, to_canonical_json};
pub use context::Context;
pub use decider::{DecideError, Decider};
pub use fallback::{FallbackDecider, Generation, GenerationRequest, Transport, TransportError};
pub use mock::MockDecider;
pub use rubric::{Question, QuestionId, Rubric, RubricError};
pub use system_one::{
    MAX_QUESTIONS, PROVIDER as SYSTEM_ONE_PROVIDER, SystemOneDecider, SystemOneModel,
    SystemOneRequest, SystemOneTransport, measure as measure_system_one_request,
};
