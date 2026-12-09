// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Model side of the Krixis agent loop: Anthropic Messages requests, replies and tool results.
//!
//! The run state machine of `krixis-core` sequences an agent step: it sends
//! [`Command::CallModel`], reads [`Event::ModelReplied`], sends one [`Command::CallSandbox`] per
//! tool call by its [`PolicyVerdict`], then sends the next `CallModel`. `krixis-agent` is the layer
//! between that state machine and the model. It is not a second state machine. It does no I/O and
//! reads no clock.
//!
//! - [`Conversation`]: the conversation of one agent. It builds each Anthropic Messages request
//!   (system prompt, tools, history), turns each reply into the [`AgentStep`] that the state machine
//!   reads, keeps the input of each tool call until its result comes back, and turns tool outputs
//!   into `tool_result` blocks. It serializes, so that the run's Durable Object stores it next to
//!   the run state and resumes from the last stored step.
//! - [`messages`]: the request and the reply of the Anthropic Messages API.
//! - [`tool`]: the tools of each agent, and the inputs that the Durable Object turns into sandbox
//!   requests.
//! - [`PolicyCheck`]: where the policy verdict of each tool call comes from. `krixis-agent` writes no
//!   policy rule.
//! - [`PriceTable`]: turns the `usage` of a reply into a [`Cost`].
//! - [`OutputLimit`]: the size threshold of a tool output, and the preview of a longer one, cut
//!   around a visible marker (issue #22).
//! - [`ContextRef`]: the id of an output that the run stored outside the conversation, which
//!   `retrieve_context` reads back by byte range (issue #22).
//! - [`ModelClient`]: the transport of a request, with [`ReplayClient`], which replays recorded
//!   responses for the tests and the local runner.
//! - [`gateway`]: the Cloudflare AI Gateway request, as data. The Worker sends it.
//!
//! # One step, as the Durable Object runs it
//!
//! 1. On `CallModel { id, agent }`, take the conversation of `agent`. If its
//!    [`state`](Conversation::state) is [`TurnState::Idle`], start a turn with the task of the agent:
//!    [`Conversation::start_turn`].
//! 2. Build the request with [`Conversation::request`], send it, and feed the reply to
//!    [`Conversation::apply_reply`]. Charge [`MessagesResponse::cost`] in both cases: in
//!    `ModelReplied` when the reply gives a step, in `CommandFailed` when it is an error.
//! 3. On `CallSandbox { request: SandboxRequest::Tool { call } }`, read the input of the call with
//!    [`Conversation::tool_input`], run it, and record its output with
//!    [`Conversation::record_output`]: the output itself up to the size threshold, its preview
//!    once the whole output is stored. When the tool watchdog denies a call, record the denial with
//!    [`Conversation::record_denial`]. Calls that the policy checks deny need nothing: the
//!    conversation answered them when it read the reply.
//!
//! # Tool call ids
//!
//! A [`ToolCallId`] is the `id` of the `tool_use` block of the reply, unchanged, such as
//! `toolu_01A09q90qw90lq917835lq9`. The `tool_result` block that answers the call carries the same
//! value as its `tool_use_id`.
//!
//! Target: Wasm (`wasm32-unknown-unknown`) and native.
//!
//! [`Command::CallModel`]: krixis_core::run::Command::CallModel
//! [`Command::CallSandbox`]: krixis_core::run::Command::CallSandbox
//! [`Event::ModelReplied`]: krixis_core::run::Event::ModelReplied
//! [`PolicyVerdict`]: krixis_core::gate::PolicyVerdict
//! [`AgentStep`]: krixis_core::run::AgentStep
//! [`Cost`]: krixis_core::units::Cost
//! [`ToolCallId`]: krixis_core::id::ToolCallId

extern crate alloc;

pub mod client;
pub mod context;
pub mod conversation;
pub mod cost;
pub mod error;
pub mod gateway;
pub mod messages;
pub mod output;
pub mod policy;
pub mod prompt;
pub mod tool;

pub use client::{ModelClient, ReplayClient, ReplayError};
pub use context::{ContextRef, ContextRefError};
pub use conversation::{Conversation, ModelSettings, TurnState};
pub use cost::PriceTable;
pub use error::{ConversationError, ReplyError};
pub use messages::{MessagesRequest, MessagesResponse};
pub use output::{CommandStatus, OutputLimit, ToolOutput};
pub use policy::PolicyCheck;
pub use tool::{Outcome, ToolInput};
