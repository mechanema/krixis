// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The `Decider` trait.

use core::future::Future;

use krixis_core::decision::ProviderRef;

use crate::answers::ModelAnswers;
use crate::canonical::CanonicalJsonError;
use crate::context::Context;
use crate::fallback::TransportError;
use crate::rubric::Rubric;

/// A failed decision. It is not an answer: the run gets `CommandFailed`, and the command retries
/// apply (`docs/specification.md`, section 7, "Answers").
///
/// An unreadable answer is not an error: it is a
/// [`Response::Unreadable`](crate::Response::Unreadable) in the answers.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DecideError {
    /// The cache key could not be computed.
    #[error("cannot compute the decision cache key")]
    CacheKey(#[from] CanonicalJsonError),
    /// The call to the Decision Model failed or timed out. The message of the transport holds no
    /// credential and no byte of the reply, so the error shows it: the run context and the logs
    /// then name the reason, such as a gateway that is not configured.
    #[error("the call to the Decision Model failed: {0}")]
    Transport(#[from] TransportError),
    /// The reply is not a JSON object, for example a reply cut off before its end.
    #[error("the reply of the Decision Model is not a JSON object")]
    MalformedReply(#[source] serde_json::Error),
    /// The reply is a JSON object, but not in the shape of the provider's API, such as a System
    /// One reply with no `answers` object. The message names the field, never a byte of the
    /// context.
    #[error("the reply of the Decision Model does not follow its API: {0}")]
    InvalidReply(String),
    /// The decider cannot ask the questions of this rubric, such as a score question that the
    /// System One decider cannot send. It refused before any call: nothing was sent.
    #[error("the Decision Model cannot answer this rubric: {0}")]
    UnsupportedRubric(String),
    /// The request may not fit the context window of the model, which would cut it without a
    /// word. The decider refused before any call: nothing was sent.
    #[error(
        "the request to {model} measures {measured} bytes, above the bound of {bound} bytes that \
         keeps it within the context window of the model"
    )]
    ContextTooLarge {
        /// The model, as the provider names it.
        model: &'static str,
        /// The size of the request, as the decider measures it.
        measured: u64,
        /// The largest size that the decider sends to the model.
        bound: u64,
    },
}

impl DecideError {
    /// Whether the decider refused before any call to the Decision Model: nothing was sent, so
    /// the call costs nothing.
    #[must_use]
    pub const fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::UnsupportedRubric(_) | Self::ContextTooLarge { .. }
        )
    }
}

/// A Decision Model: it answers the closed questions of a rubric about a context.
///
/// A decider returns one response per question of the rubric, in the order of the rubric: an answer
/// with its confidence, or the reason the answer is unreadable. It picks no band and no verdict:
/// `krixis-policy` does, from the thresholds of the provider, the model and the rubric version.
///
/// The future of [`decide`](Decider::decide) has no `Send` bound, so the trait puts no threading
/// requirement on a decider: the Worker and a single-threaded local runner can both await it.
pub trait Decider {
    /// Returns the provider, the model and the model version that answer.
    ///
    /// A decider that reads the model version from each reply, such as
    /// [`SystemOneDecider`](crate::SystemOneDecider), returns the version that it asks for: the
    /// answers name the version that the reply gave.
    fn provider(&self) -> &ProviderRef;

    /// Asks the questions of `rubric` about `context`.
    ///
    /// # Errors
    ///
    /// Returns [`DecideError`] when the decision failed, for example when the Decision Model could
    /// not be reached. An unreadable answer is not an error.
    fn decide(
        &self,
        rubric: &Rubric,
        context: &Context,
    ) -> impl Future<Output = Result<ModelAnswers, DecideError>>;
}
