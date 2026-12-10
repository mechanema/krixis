// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The conversation of one agent with its model.

use krixis_core::gate::PolicyVerdict;
use krixis_core::id::ToolCallId;
use krixis_core::run::{Agent, AgentStep, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ConversationError, ReplyError};
use crate::messages::{
    Effort, Message, MessagesRequest, MessagesResponse, OutputConfig, Role, StopReason,
    tool_result_block,
};
use crate::output::{OutputLimit, ToolOutput};
use crate::policy::PolicyCheck;
use crate::prompt::system_prompt;
use crate::tool::{Call, Outcome, Tool, ToolInput, parse_call};

/// The model settings of the requests: configuration, not state.
///
/// Keep them the same for the whole conversation of an agent: a change of model between two
/// requests of one conversation can invalidate the thinking blocks of its history.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelSettings {
    /// The model id, such as `claude-opus-5-5`.
    pub model: String,
    /// The maximum number of tokens of one reply.
    pub max_tokens: u32,
    /// The effort of the model. `None` keeps the default of the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// Where a conversation is in its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    /// No turn is in progress: the conversation is new, or the agent called its finish tool. Start
    /// a turn with [`Conversation::start_turn`].
    Idle,
    /// The next request is due: build it with [`Conversation::request`].
    AwaitingModel,
    /// Tool calls of the last reply wait for their results.
    AwaitingTools,
}

/// The conversation of one agent: the Architect, the Coder or the Critic.
///
/// It serializes, so that the run's Durable Object stores it next to the run state after each
/// step, and resumes from it. Every method that changes it checks its input first, and leaves it
/// as it was on an error: a call that failed is sent again with the same request.
///
/// # A turn
///
/// A turn starts with the task of the agent ([`start_turn`](Self::start_turn)) and ends when the
/// agent calls its finish tool. In between, each reply asks for tool calls, and each request sends
/// back the results of all the tool calls of the reply before it, in one user message.
///
/// The conversation of an agent goes on across turns: the Architect after a plan gate `revise`,
/// the Coder after each return to `Coding`, the Critic at each review. The task of the next turn
/// answers the finish tool call of the last turn, as its `tool_result`.
///
/// # Replies that end no step
///
/// - A reply that stops with `end_turn` without calling the finish tool gets a reminder to call
///   it. Its step is [`AgentStep::ToolCalls`] with no call: the run asks the model again.
/// - A finish tool called next to other tools does not end the turn: its result tells the model to
///   call it alone, and the other calls run.
/// - A tool call that names no tool of the agent, or whose input does not match its schema, does
///   not run and does not reach the policy checks: its result tells the model why.
/// - A stop reason other than `end_turn` and `tool_use` is a [`ReplyError`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    agent: Agent,
    messages: Vec<Message>,
    turn: Turn,
    outcome: Option<Outcome>,
}

/// Where a conversation is in its turn, with its data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Turn {
    /// No turn is in progress.
    Idle {
        /// The finish tool call of the last turn, which the task of the next turn answers.
        finish: Option<ToolCallId>,
    },
    /// The last message is a user message: the next request is due.
    AwaitingModel,
    /// The tool calls of the last reply, in the order of the reply.
    AwaitingTools {
        /// One slot per `tool_use` block of the reply.
        calls: Vec<Slot>,
    },
}

/// A `tool_use` block of the last reply, and its result once it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Slot {
    id: ToolCallId,
    /// The input of a sandbox tool call. `None` for a call that runs nothing.
    input: Option<ToolInput>,
    result: Option<ToolResult>,
}

/// The content of a `tool_result` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ToolResult {
    content: String,
    is_error: bool,
}

impl ToolResult {
    /// An error result, which the model reads as a failed call.
    fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// The `type` of a content block.
#[derive(Deserialize)]
struct BlockKind {
    #[serde(rename = "type")]
    kind: String,
}

/// A `tool_use` block of a reply.
#[derive(Deserialize)]
struct ToolUse {
    id: ToolCallId,
    name: String,
    input: Value,
}

/// The result of a tool call that the policy checks deny.
const POLICY_DENIAL: &str = "The policy checks denied this tool call. It did not run.";

impl Conversation {
    /// A new conversation of `agent`, with no turn.
    #[must_use]
    pub const fn new(agent: Agent) -> Self {
        Self {
            agent,
            messages: Vec::new(),
            turn: Turn::Idle { finish: None },
            outcome: None,
        }
    }

    /// The agent of the conversation.
    #[must_use]
    pub const fn agent(&self) -> Agent {
        self.agent
    }

    /// Where the conversation is in its turn.
    #[must_use]
    pub const fn state(&self) -> TurnState {
        match self.turn {
            Turn::Idle { .. } => TurnState::Idle,
            Turn::AwaitingModel => TurnState::AwaitingModel,
            Turn::AwaitingTools { .. } => TurnState::AwaitingTools,
        }
    }

    /// The messages so far, without the tool results that are not all in yet.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// What the agent ended its last turn with: the plan of the Architect, the summary of the
    /// Coder or the review of the Critic. `None` once the next turn starts.
    #[must_use]
    pub const fn outcome(&self) -> Option<&Outcome> {
        self.outcome.as_ref()
    }

    /// Starts a turn with `task`: the intent, the plan, a gate failure or the patch to review, as
    /// the Durable Object writes it.
    ///
    /// In a new conversation, the task is the first user message. After a turn, it is the result
    /// of the finish tool call of that turn.
    ///
    /// The task is not cut to an [`OutputLimit`]: the Durable Object trims a long gate log to its
    /// first errors before it passes it here, and stores the whole log (issue #22).
    ///
    /// # Errors
    ///
    /// Returns [`ConversationError::TurnInProgress`] unless the conversation is
    /// [`TurnState::Idle`].
    pub fn start_turn(&mut self, task: &str) -> Result<(), ConversationError> {
        let Turn::Idle { finish } = &self.turn else {
            return Err(ConversationError::TurnInProgress(self.state()));
        };
        let message = match finish {
            Some(id) => Message {
                role: Role::User,
                content: vec![tool_result_block(id, task, false)],
            },
            None => Message::user_text(task),
        };
        self.messages.push(message);
        self.turn = Turn::AwaitingModel;
        self.outcome = None;
        Ok(())
    }

    /// The next request to the model.
    ///
    /// The same state gives the same request, so a retry of `CallModel` sends it again unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ConversationError::NotAwaitingModel`] unless the conversation is
    /// [`TurnState::AwaitingModel`]: no turn is in progress, or a tool call has no result yet.
    pub fn request(&self, settings: &ModelSettings) -> Result<MessagesRequest, ConversationError> {
        if self.turn != Turn::AwaitingModel {
            return Err(ConversationError::NotAwaitingModel(self.state()));
        }
        Ok(MessagesRequest {
            model: settings.model.clone(),
            max_tokens: settings.max_tokens,
            system: system_prompt(self.agent).to_owned(),
            tools: Tool::of(self.agent)
                .iter()
                .map(|tool| tool.definition())
                .collect(),
            messages: self.messages.clone(),
            output_config: settings.effort.map(|effort| OutputConfig {
                effort: Some(effort),
                format: None,
            }),
        })
    }

    /// Reads the reply to the last request, and returns the step that the run state machine reads
    /// in [`Event::ModelReplied`](krixis_core::run::Event::ModelReplied).
    ///
    /// - The agent called its finish tool, alone: the turn ends with
    ///   [`AgentStep::PlanWritten`], [`AgentStep::CodeWritten`] or [`AgentStep::Reviewed`], and
    ///   [`outcome`](Self::outcome) holds what it submitted.
    /// - Otherwise: [`AgentStep::ToolCalls`], with one [`ToolCall`] per sandbox tool call, in the
    ///   order of the reply, and its verdict from `policy`. A call that the policy checks deny gets
    ///   its result here. The list is empty when no call runs: the run then asks the model again.
    ///
    /// The cost of the reply is [`MessagesResponse::cost`], on success and on error alike.
    ///
    /// # Errors
    ///
    /// Returns a [`ReplyError`] when the conversation did not wait for a reply, or when the reply
    /// gives no step: a stop reason other than `end_turn` and `tool_use`, no content, or a
    /// malformed `tool_use` block. The conversation is left as it was.
    pub fn apply_reply<P>(
        &mut self,
        reply: &MessagesResponse,
        policy: &P,
    ) -> Result<AgentStep, ReplyError>
    where
        P: PolicyCheck + ?Sized,
    {
        if self.turn != Turn::AwaitingModel {
            return Err(ReplyError::NotAwaitingModel(self.state()));
        }
        match &reply.stop_reason {
            Some(StopReason::EndTurn | StopReason::ToolUse) => {}
            Some(StopReason::Refusal) => {
                return Err(ReplyError::Refused {
                    category: reply
                        .stop_details
                        .as_ref()
                        .and_then(|details| details.category.clone()),
                });
            }
            Some(other) => return Err(ReplyError::Stopped(other.clone())),
            None => return Err(ReplyError::MissingStopReason),
        }
        if reply.content.is_empty() {
            return Err(ReplyError::Empty);
        }
        let uses = tool_uses(&reply.content)?;
        if uses.is_empty() && reply.stop_reason == Some(StopReason::ToolUse) {
            return Err(ReplyError::NoToolUse);
        }

        let assistant = Message {
            role: Role::Assistant,
            content: reply.content.clone(),
        };
        let calls: Vec<_> = uses
            .into_iter()
            .map(|tool_use| {
                let call = parse_call(self.agent, &tool_use.name, &tool_use.input);
                (tool_use.id, call)
            })
            .collect();

        if let [(id, Ok(Call::Finish(outcome)))] = calls.as_slice() {
            let step = outcome.step();
            self.messages.push(assistant);
            self.turn = Turn::Idle {
                finish: Some(id.clone()),
            };
            self.outcome = Some(outcome.clone());
            return Ok(step);
        }

        if calls.is_empty() {
            self.messages.push(assistant);
            self.messages
                .push(Message::user_text(&reminder(self.agent)));
            self.turn = Turn::AwaitingModel;
            return Ok(AgentStep::ToolCalls(Vec::new()));
        }

        let mut tool_calls = Vec::new();
        let mut slots = Vec::with_capacity(calls.len());
        for (id, call) in calls {
            let slot = match call {
                Ok(Call::Tool(input)) => {
                    let verdict = policy.verdict(self.agent, &input);
                    tool_calls.push(ToolCall {
                        id: id.clone(),
                        policy: verdict,
                    });
                    let result =
                        (verdict == PolicyVerdict::Deny).then(|| ToolResult::error(POLICY_DENIAL));
                    Slot {
                        id,
                        input: Some(input),
                        result,
                    }
                }
                Ok(Call::Finish(_)) => Slot {
                    id,
                    input: None,
                    result: Some(ToolResult::error(format!(
                        "Call {} alone, once the other tool calls have returned. This call did not \
                         end your turn.",
                        Tool::finish(self.agent).name()
                    ))),
                },
                Err(error) => Slot {
                    id,
                    input: None,
                    result: Some(ToolResult::error(error.to_string())),
                },
            };
            slots.push(slot);
        }
        self.messages.push(assistant);
        self.turn = Turn::AwaitingTools { calls: slots };
        self.flush_results();
        Ok(AgentStep::ToolCalls(tool_calls))
    }

    /// The input of the tool call `id` of the last reply, while it waits for its result. The
    /// Durable Object builds the sandbox request from it, and the tool watchdog reads it.
    #[must_use]
    pub fn tool_input(&self, id: &ToolCallId) -> Option<&ToolInput> {
        let Turn::AwaitingTools { calls } = &self.turn else {
            return None;
        };
        calls
            .iter()
            .find(|slot| &slot.id == id)
            .and_then(|slot| slot.input.as_ref())
    }

    /// Records the output of the tool call `id`, cut to `limit`.
    ///
    /// The Durable Object passes an output within the size threshold, or the preview of an output
    /// that it stored: `limit` is the threshold, and cuts only what escaped both (issue #22).
    ///
    /// Once every tool call of the reply has its result, the results form the next user message,
    /// and the next request is due.
    ///
    /// # Errors
    ///
    /// Returns [`ConversationError::UnknownToolCall`] when the conversation does not wait for the
    /// result of `id`, and [`ConversationError::AlreadyAnswered`] when it already has it.
    pub fn record_output(
        &mut self,
        id: &ToolCallId,
        output: &ToolOutput,
        limit: OutputLimit,
    ) -> Result<(), ConversationError> {
        self.answer(
            id,
            ToolResult {
                content: limit.cut(output.text()).into_owned(),
                is_error: output.is_error(),
            },
        )
    }

    /// Records that the tool watchdog denied the tool call `id`, with its `reason`. The call did not
    /// run.
    ///
    /// The calls that the policy checks deny need no denial: the conversation answered them when
    /// it read the reply.
    ///
    /// # Errors
    ///
    /// Returns [`ConversationError::UnknownToolCall`] when the conversation does not wait for the
    /// result of `id`, and [`ConversationError::AlreadyAnswered`] when it already has it.
    pub fn record_denial(
        &mut self,
        id: &ToolCallId,
        reason: &str,
    ) -> Result<(), ConversationError> {
        self.answer(
            id,
            ToolResult::error(format!(
                "This tool call was denied and did not run: {reason}"
            )),
        )
    }

    /// Gives the tool call `id` its result.
    fn answer(&mut self, id: &ToolCallId, result: ToolResult) -> Result<(), ConversationError> {
        let Turn::AwaitingTools { calls } = &mut self.turn else {
            return Err(ConversationError::UnknownToolCall(id.clone()));
        };
        let slot = calls
            .iter_mut()
            .find(|slot| &slot.id == id)
            .ok_or_else(|| ConversationError::UnknownToolCall(id.clone()))?;
        if slot.result.is_some() {
            return Err(ConversationError::AlreadyAnswered(id.clone()));
        }
        slot.result = Some(result);
        self.flush_results();
        Ok(())
    }

    /// Once every tool call of the last reply has its result, adds the results as one user
    /// message, in the order of the reply.
    fn flush_results(&mut self) {
        let Turn::AwaitingTools { calls } = &self.turn else {
            return;
        };
        if !calls.iter().all(|slot| slot.result.is_some()) {
            return;
        }
        let content = calls
            .iter()
            .filter_map(|slot| {
                slot.result
                    .as_ref()
                    .map(|result| tool_result_block(&slot.id, &result.content, result.is_error))
            })
            .collect();
        self.messages.push(Message {
            role: Role::User,
            content,
        });
        self.turn = Turn::AwaitingModel;
    }
}

/// The `tool_use` blocks of `content`, in order.
fn tool_uses(content: &[Value]) -> Result<Vec<ToolUse>, ReplyError> {
    let mut uses: Vec<ToolUse> = Vec::new();
    for block in content {
        let kind = BlockKind::deserialize(block).map_err(ReplyError::MalformedBlock)?;
        if kind.kind != "tool_use" {
            continue;
        }
        let tool_use = ToolUse::deserialize(block).map_err(ReplyError::MalformedBlock)?;
        if uses.iter().any(|earlier| earlier.id == tool_use.id) {
            return Err(ReplyError::DuplicateToolCall(tool_use.id));
        }
        uses.push(tool_use);
    }
    Ok(uses)
}

/// The reminder sent when `agent` stops without calling its finish tool.
fn reminder(agent: Agent) -> String {
    let finish = Tool::finish(agent).name();
    format!("Your turn is not over until you call {finish}. Call {finish} alone when you are done.")
}
