// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The context of the agents (issue #22): a long tool output stored in R2 and replaced by its
//! preview, `retrieve_context` that reads it back by range, and the first errors of a hard gate
//! log, with the whole log stored.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use krixis_agent::{MessagesResponse, ReplayClient};
use krixis_core::run::{Command, Phase, SandboxRequest};
use krixis_decider::MockDecider;
use serde_json::json;
use similar_asserts::assert_eq;

use super::harness::{
    Harness, confident_decider, config, finish_coding, happy_replies, run_id, submit_plan,
    tool_use, write_file,
};
use crate::CONTEXT_ALERT;
use crate::store::{Commit, Snapshot};

/// A line in the middle of the long file, which a preview never holds.
const MIDDLE: &str = "THE-MIDDLE-OF-THE-FILE";

/// A file of 10,000 bytes, with [`MIDDLE`] near the middle.
fn long_file() -> String {
    let line = "// a line of the file, long enough to fill it up quickly.\n";
    let half = line.repeat(5_000 / line.len());
    let mut text = format!("{half}{MIDDLE}\n{half}");
    while text.len() < 10_000 {
        text.push('x');
    }
    text.truncate(10_000);
    text
}

/// A harness whose workspace holds the long file at `src/big.rs`.
fn harness(replies: Vec<MessagesResponse>) -> Harness<ReplayClient, MockDecider> {
    let harness = Harness::new(ReplayClient::new(replies), confident_decider());
    harness
        .sandbox
        .files
        .borrow_mut()
        .insert("src/big.rs".to_owned(), long_file());
    harness
}

/// The reply of an agent that reads the long file.
fn read_big(id: &str) -> MessagesResponse {
    tool_use(id, "read_file", json!({"path": "src/big.rs"}))
}

/// The reply of an agent that reads a range of a stored output.
fn retrieve(id: &str, input: serde_json::Value) -> MessagesResponse {
    tool_use(id, "retrieve_context", input)
}

/// The content of the `tool_result` blocks of the last message of request `index`.
fn results(harness: &Harness<ReplayClient, MockDecider>, index: usize) -> String {
    let request = &harness.model.requests()[index];
    let last = request
        .messages
        .last()
        .expect("the request should have messages");
    last.content
        .iter()
        .filter_map(|block| block["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The keys of the stored tool outputs.
fn outputs(harness: &Harness<ReplayClient, MockDecider>) -> Vec<String> {
    harness
        .artifacts
        .keys()
        .into_iter()
        .filter(|key| key.contains("/context/output-"))
        .collect()
}

/// The id of a stored output, from its key: the key relative to `runs/<run_id>/`.
fn id_of(key: &str) -> String {
    key.strip_prefix(&format!("runs/{}/", run_id()))
        .expect("the key should be under the prefix of the run")
        .to_owned()
}

/// The replies after the Architect reads: the plan, then a run with no more change.
fn rest_of_run() -> Vec<MessagesResponse> {
    vec![
        submit_plan("toolu_plan"),
        write_file("toolu_write", "src/lib.rs", "pub fn greet() {}"),
        finish_coding("toolu_finish"),
    ]
}

#[test]
fn a_long_tool_output_is_stored_and_the_conversation_holds_its_preview() {
    // Arrange: the Architect reads a file longer than the threshold of 4,096 bytes.
    let mut replies = vec![read_big("toolu_read")];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the whole file is stored once, under the key of the command that read it.
    let keys = outputs(&harness);
    assert_eq!(keys.len(), 1, "one output should be stored: {keys:?}");
    let key = &keys[0];
    assert_eq!(harness.artifacts.get_bytes(key), long_file().into_bytes());
    // The Architect reads the preview, which names the id of the whole output.
    let preview = results(&harness, 1);
    let id = id_of(key);
    assert!(
        preview.contains(&format!("is stored as `{id}`")),
        "the preview should name the id: {preview}"
    );
    assert!(
        preview.contains("of 10000 bytes cut from this output"),
        "{preview}"
    );
    assert!(
        !preview.contains(MIDDLE),
        "the preview should keep only the start and the end"
    );
    assert!(
        preview.len() < harness.settings.output_limit.max_bytes(),
        "the preview should stay under the threshold: {} bytes",
        preview.len()
    );
}

#[test]
fn a_short_tool_output_stays_whole_in_the_conversation() {
    // Arrange: the Architect reads a short file.
    let mut replies = vec![tool_use(
        "toolu_read",
        "read_file",
        json!({"path": "src/lib.rs"}),
    )];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness
        .sandbox
        .files
        .borrow_mut()
        .insert("src/lib.rs".to_owned(), "pub fn old() {}\n".to_owned());
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert_eq!(outputs(&harness), Vec::<String>::new());
    assert_eq!(results(&harness, 1), "pub fn old() {}\n");
}

#[test]
fn retrieve_context_reads_a_bounded_range_of_the_stored_output_of_its_run() {
    // Arrange: a first run finds the id of the stored output. The commands are numbered in order,
    // so the same replies up to the read give the same id.
    let mut first = vec![read_big("toolu_read")];
    first.extend(rest_of_run());
    let probe = harness(first);
    probe.start(config());
    probe.run_to_rest();
    let key = outputs(&probe).pop().expect("the output should be stored");
    let id = id_of(&key);

    let mut replies = vec![
        read_big("toolu_read"),
        retrieve(
            "toolu_range",
            json!({"id": id, "offset": 4_990, "length": 40}),
        ),
        retrieve("toolu_whole", json!({"id": id, "length": 1_000_000})),
    ];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the range holds exactly the bytes asked for, and says where to read on.
    let file = long_file();
    let range = results(&harness, 2);
    assert_eq!(
        range,
        format!(
            "[krixis: bytes 4990 to 5030 of the 10000 bytes of `{id}`. Read on from offset \
             5030.]\n{}",
            &file[4_990..5_030]
        )
    );
    // A length above the bound is cut to the threshold, and the header is kept whole.
    let whole = results(&harness, 3);
    assert_eq!(
        whole,
        format!(
            "[krixis: bytes 0 to 4096 of the 10000 bytes of `{id}`. Read on from offset 4096.]\n{}",
            &file[..4_096]
        )
    );
    assert_eq!(
        *harness.artifacts.ranges.borrow(),
        vec![format!("{key} 4990 40"), format!("{key} 0 4096")],
        "the store should read the ranges only"
    );
    // A retrieved range is never stored again.
    assert_eq!(outputs(&harness), vec![key]);
}

#[test]
fn retrieve_context_reads_the_end_of_the_output() {
    // Arrange
    let mut first = vec![read_big("toolu_read")];
    first.extend(rest_of_run());
    let probe = harness(first);
    probe.start(config());
    probe.run_to_rest();
    let id = id_of(&outputs(&probe).pop().expect("the output should be stored"));

    let mut replies = vec![
        read_big("toolu_read"),
        retrieve("toolu_end", json!({"id": id, "offset": 9_990})),
        retrieve("toolu_past", json!({"id": id, "offset": 10_000})),
    ];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    assert_eq!(
        results(&harness, 2),
        format!(
            "[krixis: bytes 9990 to 10000 of the 10000 bytes of `{id}`. This is the end of the \
             output.]\n{}",
            &long_file()[9_990..]
        )
    );
    assert_eq!(
        results(&harness, 3),
        format!("The offset 10000 is at or past the end of `{id}`, which has 10000 bytes.")
    );
}

#[test]
fn an_id_that_names_no_stored_output_never_reaches_the_store_or_the_sandbox() {
    // Arrange: the Architect asks for a key of the audit trail, then for an output that does not
    // exist, then submits its plan. Then the replies run out, before the Coder changes anything.
    let harness = harness(vec![
        retrieve(
            "toolu_escape",
            json!({"id": "../../audit/krixis-loop-test/transitions/1.json"}),
        ),
        retrieve("toolu_missing", json!({"id": "context/output-999.txt"})),
        submit_plan("toolu_plan"),
    ]);
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the first id is refused when the reply is read; the second reads nothing.
    let escape = results(&harness, 1);
    assert!(
        escape.contains("The id names no stored output") && !escape.contains("audit"),
        "{escape}"
    );
    assert_eq!(
        results(&harness, 2),
        "`context/output-999.txt` is not stored in this run."
    );
    assert_eq!(
        *harness.artifacts.ranges.borrow(),
        vec![format!("runs/{}/context/output-999.txt 0 4096", run_id())]
    );
    assert_eq!(
        *harness.sandbox.calls.borrow(),
        Vec::<String>::new(),
        "a context read should neither seed nor touch the sandbox"
    );
}

/// Collects what the `fmt` subscriber writes.
#[derive(Debug, Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn an_output_that_cannot_be_stored_keeps_its_preview_and_says_so() {
    // Arrange: R2 refuses every tool output. The logs of the loop are captured.
    let mut replies = vec![read_big("toolu_read")];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness
        .artifacts
        .refused
        .borrow_mut()
        .push(format!("runs/{}/context/output-", run_id()));
    harness.start(config());
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // The tests run in parallel. With one dispatcher alive, tracing-core caches the interest of a
    // callsite from the default of the thread that reaches it first: another test, with none, would
    // turn this callsite off. A second live dispatcher makes every thread ask each one of them.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    // Act
    let reports = tracing::subscriber::with_default(subscriber, || harness.run_to_rest());

    // Assert: the model reads the preview and that the rest is lost; the run goes on.
    let preview = results(&harness, 1);
    assert!(
        preview.contains("The whole output could not be stored"),
        "{preview}"
    );
    assert!(!preview.contains("is stored as"), "{preview}");
    assert_eq!(outputs(&harness), Vec::<String>::new());
    let snapshot = harness.snapshot();
    assert!(
        snapshot
            .conversation(krixis_core::run::Agent::Architect)
            .and_then(krixis_agent::Conversation::outcome)
            .is_some(),
        "the Architect should go on to its plan"
    );
    // The report names the key and the size, for the host to log the alert.
    let unstored: Vec<_> = reports
        .iter()
        .flat_map(|report| report.unstored.iter())
        .collect();
    assert_eq!(unstored.len(), 1, "{unstored:?}");
    assert!(
        unstored[0]
            .key
            .starts_with(&format!("runs/{}/context/output-", run_id())),
        "{unstored:?}"
    );
    assert_eq!(unstored[0].bytes, 10_000);
    // No log line, error or report holds a byte of the output.
    let text = logs.text();
    assert!(
        text.contains(CONTEXT_ALERT) && text.contains(&unstored[0].key),
        "the alert should name the key: {text}"
    );
    assert!(
        !text.contains(MIDDLE),
        "a log line holds the output: {text}"
    );
    assert!(!format!("{reports:?}").contains(MIDDLE));
    let last_error = snapshot
        .context
        .and_then(|context| context.last_error)
        .map(|error| error.message)
        .unwrap_or_default();
    assert!(!last_error.contains(MIDDLE), "{last_error}");
}

/// Whether `commit` stores the outcome of the tool call of the Architect.
fn finishes_a_tool_call(commit: &Commit, snapshot: &Snapshot) -> bool {
    commit.finished.is_some_and(|attempt| {
        snapshot.dispatches.iter().any(|dispatch| {
            dispatch.attempt == attempt
                && matches!(
                    dispatch.command,
                    Command::CallSandbox {
                        request: SandboxRequest::Tool { .. },
                        ..
                    }
                )
        })
    })
}

#[test]
fn a_tool_call_cut_by_a_crash_after_its_store_writes_its_key_once() {
    // Arrange: the result of the read is lost with the object, after the output was stored.
    let mut replies = vec![read_big("toolu_read")];
    replies.extend(rest_of_run());
    let harness = harness(replies);
    harness.start(config());
    harness.store.fail_once(finishes_a_tool_call);

    // Act: the wake stops on the lost commit, and a new instance resumes.
    let cut = pollster::block_on(harness.orchestrator().wake());
    harness.run_to_rest();

    // Assert: the read ran again, found its key written, and wrote nothing.
    assert!(cut.is_err(), "the wake should stop on the failed commit");
    let key = outputs(&harness)
        .pop()
        .expect("the output should be stored");
    let writes: Vec<String> = harness
        .artifacts
        .writes
        .borrow()
        .iter()
        .filter(|write| write.ends_with(&key))
        .cloned()
        .collect();
    assert_eq!(
        writes,
        vec![format!("created {key}"), format!("existing {key}")]
    );
    assert_eq!(harness.artifacts.get_bytes(&key), long_file().into_bytes());
    assert!(
        results(&harness, 1).contains(&format!("is stored as `{}`", id_of(&key))),
        "the resumed call should give the preview of the stored output"
    );
}

/// A log of `cargo` with `count` compile errors.
fn cargo_log(count: usize) -> String {
    let errors: Vec<String> = (1..=count)
        .map(|index| {
            format!("error[E0425]: cannot find value `v{index}` in this scope\n --> src/lib.rs:{index}:5")
        })
        .collect();
    format!("   Compiling greet v0.1.0\n{}\n", errors.join("\n\n"))
}

#[test]
fn a_failed_hard_gate_stores_its_whole_log_and_the_coder_gets_its_first_errors() {
    // Arrange: every cargo command fails with 15 errors, so the format gate fails first.
    let harness = harness(happy_replies());
    harness
        .sandbox
        .failing
        .borrow_mut()
        .push("cargo".to_owned());
    harness
        .sandbox
        .stdout
        .borrow_mut()
        .insert("cargo".to_owned(), cargo_log(15));
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert: the whole log is stored under the key of the gate.
    let logs: Vec<String> = harness
        .artifacts
        .keys()
        .into_iter()
        .filter(|key| key.contains("/logs/"))
        .collect();
    let key = logs.first().expect("the log of the gate should be stored");
    assert!(key.ends_with("-format.log"), "{key}");
    let log = String::from_utf8(harness.artifacts.get_bytes(key)).expect("the log is text");
    assert!(log.contains("`v15`"), "the whole log should be stored");

    // The Coder reads the first ten errors and the id of the whole log.
    let id = id_of(key);
    let finding = harness
        .model
        .requests()
        .iter()
        .flat_map(|request| request.messages.last().cloned())
        .flat_map(|message| message.content)
        .filter_map(|block| block["content"].as_str().map(str::to_owned))
        .find(|text| text.contains("hard gate failed"))
        .expect("the Coder should read the failure");
    assert!(
        finding.contains(&format!(
            "\n\nThe Format hard gate failed. Its whole log, {} bytes, is stored as `{id}`: read \
             it with retrieve_context. The first 10 of its 15 errors follow.\nThe command exited \
             with code 1.\n\nerror[E0425]: cannot find value `v1`",
            log.len()
        )),
        "{finding}"
    );
    assert!(finding.contains("`v10`"), "{finding}");
    assert!(!finding.contains("`v11`"), "{finding}");
    assert!(
        matches!(
            harness.snapshot().run.map(|run| run.phase()),
            Some(Phase::Escalated(_))
        ),
        "the run should stop once the replies run out"
    );
}

#[test]
fn a_hard_gate_log_that_cannot_be_stored_still_gives_the_first_errors() {
    // Arrange
    let harness = harness(happy_replies());
    harness
        .sandbox
        .failing
        .borrow_mut()
        .push("cargo".to_owned());
    harness
        .sandbox
        .stdout
        .borrow_mut()
        .insert("cargo".to_owned(), cargo_log(3));
    harness
        .artifacts
        .refused
        .borrow_mut()
        .push(format!("runs/{}/logs/", run_id()));
    harness.start(config());

    // Act
    harness.run_to_rest();

    // Assert
    let finding = harness
        .model
        .requests()
        .iter()
        .flat_map(|request| request.messages.last().cloned())
        .flat_map(|message| message.content)
        .filter_map(|block| block["content"].as_str().map(str::to_owned))
        .find(|text| text.contains("hard gate failed"))
        .expect("the Coder should read the failure");
    assert!(
        finding.contains(
            "The Format hard gate failed. Its whole log could not be stored: only what follows \
             is kept. Its 3 errors follow."
        ),
        "{finding}"
    );
    assert!(finding.contains("`v3`"), "{finding}");
}
