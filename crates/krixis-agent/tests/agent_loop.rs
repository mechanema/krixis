// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Drives the run state machine of `krixis-core` from triage to the pull request review gate, with
//! the three agents fed by recorded responses.
//!
//! The driver plays the run's Durable Object: it stores each conversation as JSON after each step
//! and reads it back before the next one, as the Durable Object does between two alarms.

use core::num::NonZeroU32;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use krixis_agent::tool::{Plan, PlanStep, Review};
use krixis_agent::{
    CommandStatus, Conversation, ModelClient as _, ModelSettings, Outcome, OutputLimit, PriceTable,
    ReplayClient, ToolInput, ToolOutput, TurnState,
};
use krixis_core::decision::{
    DecisionRecord, ProviderRef, RubricRef, RubricVersion, TriageVerdict, Verdict,
};
use krixis_core::gate::{
    CriticOutcome, HardGateOutcome, PlanOutcome, PolicyVerdict, TriageOutcome,
};
use krixis_core::id::{EventId, Login, PatchHash, RunId, ToolCallId};
use krixis_core::run::{
    ActivePhase, Agent, AgentStep, Command, DeciderRequest, Estimates, Event, Input, KillSwitch,
    Limits, PatchInfo, Phase, Retries, Run, RunConfig, SandboxReply, SandboxRequest, Start,
    transition,
};
use krixis_core::units::{Cost, DurationMs, Timestamp};
use serde_json::json;
use similar_asserts::assert_eq;

const ARCHITECT_REPLIES: &str = include_str!("fixtures/architect.json");
const CODER_REPLIES: &str = include_str!("fixtures/coder.json");
const CRITIC_REPLIES: &str = include_str!("fixtures/critic.json");

/// Prices in micro-dollars per million tokens, for the tests only.
const PRICES: PriceTable = PriceTable {
    input: Cost(4_000_000),
    output: Cost(20_000_000),
    cache_write_5m: Cost(5_000_000),
    cache_write_1h: Cost(8_000_000),
    cache_read: Cost(400_000),
};

const LIMIT: OutputLimit = OutputLimit::new(4_096);

const INTENT: &str = "Intent: add a greet function to the library.";

fn run_id() -> RunId {
    RunId::new("krixis-agent-loop").expect("the test run id should be valid")
}

fn settings() -> ModelSettings {
    ModelSettings {
        model: "claude-opus-5-5".to_owned(),
        max_tokens: 16_000,
        effort: None,
    }
}

/// A decision record of the test run. `krixis-core` owns the type: keep its construction here
/// only.
fn record(verdict: Verdict) -> Box<DecisionRecord> {
    Box::new(DecisionRecord {
        run_id: run_id(),
        seq: 1,
        rubric: RubricRef {
            id: "rubric".to_owned(),
            version: RubricVersion::new(NonZeroU32::MIN),
        },
        provider: ProviderRef {
            name: "mock".to_owned(),
            model: "mock".to_owned(),
            model_version: "1".to_owned(),
        },
        cache_key: "key".to_owned(),
        answers: Vec::new(),
        verdict,
        prev_hash: None,
        decided_at: Timestamp(0),
    })
}

/// Polls `future` once: the replay client answers at once.
fn ready<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    match pin!(future).poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the replay client should answer at once"),
    }
}

/// The conversation, as the Durable Object reads it back from its storage.
fn stored(conversation: &Conversation) -> Conversation {
    let json = serde_json::to_string(conversation).expect("a conversation should serialize");
    serde_json::from_str(&json).expect("a stored conversation should deserialize")
}

/// The run's Durable Object, for one run.
struct Driver {
    run: Option<Run>,
    events: u64,
    architect: Conversation,
    coder: Conversation,
    critic: Conversation,
    architect_client: ReplayClient,
    coder_client: ReplayClient,
    critic_client: ReplayClient,
    model_cost: Cost,
}

impl Driver {
    fn new() -> Self {
        Self::with_architect_replies(ARCHITECT_REPLIES)
    }

    /// A driver whose Architect answers with `architect_replies`.
    fn with_architect_replies(architect_replies: &str) -> Self {
        let client = |json| ReplayClient::from_json(json).expect("the fixture should hold replies");
        Self {
            run: None,
            events: 0,
            architect: Conversation::new(Agent::Architect),
            coder: Conversation::new(Agent::Coder),
            critic: Conversation::new(Agent::Critic),
            architect_client: client(architect_replies),
            coder_client: client(CODER_REPLIES),
            critic_client: client(CRITIC_REPLIES),
            model_cost: Cost::ZERO,
        }
    }

    fn run(&self) -> &Run {
        self.run.as_ref().expect("the run should exist")
    }

    fn apply(&mut self, event: Event) -> Vec<Command> {
        self.events += 1;
        let input = Input {
            id: EventId::new(format!("event-{}", self.events)),
            now: Timestamp(1_000_000 + self.events),
            kill_switch: KillSwitch::Off,
            estimates: Estimates {
                model_call: Cost(100_000),
                decider_call: Cost(10),
                sandbox_call: Cost(10),
            },
            event,
        };
        let next = transition(self.run.as_ref(), &input).expect("the event should apply");
        self.run = Some(next.state);
        next.commands
    }

    fn agent_parts(&mut self, agent: Agent) -> (&mut Conversation, &ReplayClient) {
        match agent {
            Agent::Architect => (&mut self.architect, &self.architect_client),
            Agent::Coder => (&mut self.coder, &self.coder_client),
            Agent::Critic => (&mut self.critic, &self.critic_client),
        }
    }

    /// The task of the next turn of `agent`, as the Durable Object writes it.
    fn task(&self, agent: Agent) -> String {
        match (agent, self.critic.outcome()) {
            (Agent::Architect, _) => INTENT.to_owned(),
            (Agent::Coder, Some(Outcome::Review(review))) => {
                format!("The Critic asks for changes: {}", review.comments)
            }
            (Agent::Coder, _) => match self.architect.outcome() {
                Some(Outcome::Plan(plan)) => format!("Carry out the plan: {}", plan.summary),
                other => panic!("the Coder should start from a plan, not {other:?}"),
            },
            (Agent::Critic, _) => "Review the patch against the plan.".to_owned(),
        }
    }

    /// One `CallModel`: the step of `agent`.
    fn call_model(&mut self, agent: Agent) -> (Option<Cost>, AgentStep) {
        let task = self.task(agent);
        let (conversation, client) = self.agent_parts(agent);
        let mut loaded = stored(conversation);
        assert_eq!(
            &loaded, conversation,
            "the stored conversation should be unchanged"
        );
        if loaded.state() == TurnState::Idle {
            loaded
                .start_turn(&task)
                .expect("an idle conversation should start a turn");
        }
        let request = loaded
            .request(&settings())
            .expect("a request should be due");
        let reply = ready(client.send(&request)).expect("a recorded reply should be left");
        let cost = reply.cost(&PRICES);
        let step = loaded
            .apply_reply(&reply, &PolicyVerdict::Allow)
            .expect("the recorded reply should give a step");
        *conversation = loaded;
        (cost, step)
    }

    /// One `CallSandbox` of a tool call: runs it, and records its output.
    fn call_tool(&mut self, call: &ToolCallId) {
        let agent = match self.run().phase() {
            Phase::Active(ActivePhase::Planning) => Agent::Architect,
            Phase::Active(ActivePhase::Coding) => Agent::Coder,
            Phase::Active(ActivePhase::CriticReview) => Agent::Critic,
            other => panic!("no agent runs tools in {other:?}"),
        };
        let (conversation, _) = self.agent_parts(agent);
        let mut loaded = stored(conversation);
        let output = match loaded.tool_input(call) {
            Some(ToolInput::ReadFile(read)) => {
                ToolOutput::success(format!("contents of {}", read.path))
            }
            Some(ToolInput::RunCommand(command)) => ToolOutput::command(
                &CommandStatus::Exited(0),
                &format!("ran {}", command.argv.join(" ")),
                "",
            ),
            Some(ToolInput::WriteFile(write)) => ToolOutput::success(format!(
                "wrote {} bytes to {}",
                write.content.len(),
                write.path
            )),
            Some(ToolInput::ShowDiff) => ToolOutput::success("+pub fn greet(name: &str) -> String"),
            Some(ToolInput::RetrieveContext(read)) => {
                ToolOutput::success(format!("bytes from {} of {}", read.offset, read.id))
            }
            None => panic!("tool call {call} should have an input"),
        };
        loaded
            .record_output(call, &output, LIMIT)
            .expect("the tool call should wait for its output");
        *conversation = loaded;
    }

    /// Runs the run from its intent until it asks the pull request review gate.
    fn run_to_pr_review(&mut self) {
        let mut commands = self.apply(Event::IntentReceived(Start {
            run_id: run_id(),
            requester: Login::new("requester"),
            config: RunConfig {
                limits: Limits::new(Cost(100_000_000), DurationMs(3_600_000)),
                retries: Retries {
                    max: 0,
                    delay: DurationMs(1_000),
                },
                kill_switch_interval: DurationMs(60_000),
                clarification_deadline: RunConfig::DEFAULT_CLARIFICATION_DEADLINE,
                github_writes: false,
            },
        }));
        loop {
            let command = commands
                .into_iter()
                .find(|command| command.id().is_some())
                .expect("an active run should send a command");
            let event = match command {
                Command::CallDecider { id, request } => {
                    let verdict = match request {
                        DeciderRequest::Triage => Verdict::Triage(TriageVerdict {
                            outcome: TriageOutcome::Light,
                            security_mark: false,
                        }),
                        DeciderRequest::Plan { .. } => Verdict::Plan(PlanOutcome::Pass),
                        DeciderRequest::PrReview { .. } => return,
                        DeciderRequest::ToolWatchdog { .. } => {
                            panic!("the allowed tool calls should need no watchdog")
                        }
                    };
                    Event::DecisionMade {
                        command: id,
                        cost: Some(Cost::ZERO),
                        record: record(verdict),
                    }
                }
                Command::CallModel { id, agent } => {
                    let (cost, step) = self.call_model(agent);
                    self.model_cost = self
                        .model_cost
                        .saturating_add(cost.expect("every recorded reply should report usage"));
                    Event::ModelReplied {
                        command: id,
                        cost,
                        step,
                    }
                }
                Command::CallSandbox { id, request } => {
                    let reply = match request {
                        SandboxRequest::Tool { call } => {
                            self.call_tool(&call);
                            SandboxReply::Tool
                        }
                        SandboxRequest::HardGate(_) => {
                            SandboxReply::HardGate(HardGateOutcome::Pass)
                        }
                        SandboxRequest::Patch { iteration } => {
                            let mut hash = [0_u8; 32];
                            hash[0] = 1;
                            hash[31] =
                                u8::try_from(iteration).expect("the test has few iterations");
                            SandboxReply::Patch(PatchInfo {
                                hash: PatchHash::from_bytes(hash),
                                final_diff: HardGateOutcome::Pass,
                            })
                        }
                    };
                    Event::SandboxReplied {
                        command: id,
                        cost: Some(Cost::ZERO),
                        reply,
                    }
                }
                Command::WriteArtifact { id, .. } => Event::WriteDone { command: id },
                other => panic!("the run should not send {other:?}"),
            };
            commands = self.apply(event);
        }
    }
}

#[test]
fn the_agents_take_a_run_from_triage_to_the_pull_request_review_gate() {
    let mut driver = Driver::new();

    driver.run_to_pr_review();

    assert_eq!(
        driver.run().phase(),
        Phase::Active(ActivePhase::PrReviewGate)
    );
    assert_eq!(
        driver.run().remediation_rounds(),
        1,
        "the Critic's changes should send the run back to the Coder once"
    );
    for (agent, client) in [
        ("Architect", &driver.architect_client),
        ("Coder", &driver.coder_client),
        ("Critic", &driver.critic_client),
    ] {
        assert_eq!(
            client.remaining(),
            0,
            "the {agent} should use every recorded reply"
        );
    }
}

#[test]
fn the_run_budget_is_charged_with_the_usage_of_each_reply() {
    let mut driver = Driver::new();

    driver.run_to_pr_review();

    let replies = [ARCHITECT_REPLIES, CODER_REPLIES, CRITIC_REPLIES];
    let expected = replies
        .iter()
        .flat_map(|json| {
            serde_json::from_str::<Vec<krixis_agent::MessagesResponse>>(json)
                .expect("the fixture should hold replies")
        })
        .filter_map(|reply| reply.cost(&PRICES))
        .fold(Cost::ZERO, Cost::saturating_add);
    assert_eq!(driver.model_cost, expected);
    assert_eq!(
        driver.run().spent(),
        expected,
        "the run should charge the model calls only, as the other calls cost nothing here"
    );
}

#[test]
fn the_outcomes_come_from_the_finish_tools() {
    let mut driver = Driver::new();

    driver.run_to_pr_review();

    assert_eq!(
        driver.architect.outcome(),
        Some(&Outcome::Plan(Plan {
            summary: "Add a greet function to the library, with a unit test.".to_owned(),
            steps: vec![PlanStep {
                description: "Add greet(name) to src/lib.rs, returning \"Hello, name!\"."
                    .to_owned(),
                files: vec!["src/lib.rs".to_owned()],
            }],
            files: vec!["src/lib.rs".to_owned()],
            tests: vec!["A unit test of greet in src/lib.rs.".to_owned()],
            acceptance: vec!["cargo test passes.".to_owned()],
        }))
    );
    assert_eq!(
        driver.coder.outcome(),
        Some(&Outcome::Code {
            summary: "Added the unit test of greet.".to_owned()
        })
    );
    assert_eq!(
        driver.critic.outcome(),
        Some(&Outcome::Review(Review {
            outcome: CriticOutcome::Approve,
            comments: "greet has its unit test. The patch is ready.".to_owned(),
        }))
    );
}

#[test]
fn the_next_turn_answers_the_finish_tool_call_of_the_last_one() {
    let mut driver = Driver::new();

    driver.run_to_pr_review();

    let requests = driver.coder_client.requests();
    let fix = &requests[3];
    let last = fix
        .messages
        .last()
        .expect("the request should have messages");
    assert_eq!(
        last.content,
        vec![json!({
            "type": "tool_result",
            "tool_use_id": "toolu_01CoderFinishFirst",
            "content": "The Critic asks for changes: The plan asks for a unit test of greet, and \
                        the patch has none. Add it."
        })],
        "the task of the second turn should be the result of the first finish_coding"
    );
}

#[test]
fn each_request_sends_the_replies_back_unchanged_and_the_results_in_one_message() {
    let mut driver = Driver::new();
    let replies: Vec<krixis_agent::MessagesResponse> =
        serde_json::from_str(ARCHITECT_REPLIES).expect("the fixture should hold replies");

    driver.run_to_pr_review();

    let requests = driver.architect_client.requests();
    let second = &requests[1];
    assert_eq!(second.messages.len(), 3);
    assert_eq!(
        second.messages[1].content, replies[0].content,
        "the first reply, thinking block included, should go back as it came"
    );
    assert_eq!(
        second.messages[2].content,
        vec![
            json!({
                "type": "tool_result",
                "tool_use_id": "toolu_01ArchitectRead",
                "content": "contents of Cargo.toml"
            }),
            json!({
                "type": "tool_result",
                "tool_use_id": "toolu_01ArchitectList",
                "content": "The command exited with code 0.\n<stdout>\nran ls src\n</stdout>\n<stderr>\n\n</stderr>"
            }),
        ],
        "both results should come back in one user message, in the order of the calls"
    );
    let names: Vec<_> = second.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "read_file",
            "run_command",
            "retrieve_context",
            "submit_plan"
        ]
    );
}

#[test]
fn a_reply_without_the_finish_tool_makes_the_run_ask_the_model_again() {
    let mut replies: Vec<serde_json::Value> =
        serde_json::from_str(ARCHITECT_REPLIES).expect("the fixture should hold replies");
    replies.insert(
        0,
        json!({
            "id": "msg_01ArchitectProse",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "The plan: add greet to src/lib.rs."}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "stop_details": null,
            "usage": {"input_tokens": 1500, "output_tokens": 40}
        }),
    );
    let mut driver = Driver::with_architect_replies(&serde_json::Value::from(replies).to_string());

    driver.run_to_pr_review();

    assert_eq!(
        driver.run().phase(),
        Phase::Active(ActivePhase::PrReviewGate)
    );
    let requests = driver.architect_client.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1]
            .messages
            .last()
            .map(|message| message.content.clone()),
        Some(vec![json!({
            "type": "text",
            "text": "Your turn is not over until you call submit_plan. Call submit_plan alone when \
                     you are done."
        })]),
        "the second request should remind the Architect of its finish tool"
    );
}
