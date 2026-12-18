//! Public-API contract of `ailu-callbacks`: dispatch order, failure isolation, inheritance of
//! tags and metadata, the built-in handlers and the wire format of the events.

use ailu_callbacks::{
    CallbackError, CallbackEvent, CallbackEventBase, CallbackHandler, CallbackManager,
    ConsoleCallbackHandler, InMemoryCallbackManager, MetricsCallbackHandler, NullCallbackHandler,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TS: &str = "2026-01-01T00:00:00.000Z";

fn base(run_id: &str) -> CallbackEventBase {
    CallbackEventBase {
        run_id: run_id.to_owned(),
        timestamp: TS.to_owned(),
        ..Default::default()
    }
}

fn node_start(run_id: &str) -> CallbackEvent {
    CallbackEvent::OnNodeStart {
        base: base(run_id),
        input: json!({}),
    }
}

fn tagged(tags: &[&str], metadata: &[(&str, Value)], event: CallbackEvent) -> CallbackEvent {
    let mut event = event;
    let b = match &mut event {
        CallbackEvent::OnNodeStart { base, .. } => base,
        _ => panic!("helper only builds node starts"),
    };
    b.tags = Some(tags.iter().map(|t| (*t).to_owned()).collect());
    b.metadata = Some(
        metadata
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    );
    event
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

/// Records the base of every event it receives, and appends its name to a shared log.
struct Recorder {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    bases: Mutex<Vec<CallbackEventBase>>,
}

impl Recorder {
    fn new(name: &'static str, log: &Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            name,
            log: log.clone(),
            bases: Mutex::new(Vec::new()),
        })
    }

    fn last_base(&self) -> CallbackEventBase {
        self.bases.lock().unwrap().last().cloned().unwrap()
    }

    fn calls(&self) -> usize {
        self.bases.lock().unwrap().len()
    }
}

#[async_trait]
impl CallbackHandler for Recorder {
    async fn handle(&self, event: &CallbackEvent) {
        self.log.lock().unwrap().push(self.name.to_owned());
        self.bases.lock().unwrap().push(event.base().clone());
    }
}

/// Logs a start marker, yields to the scheduler, then logs an end marker.
struct YieldingHandler {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl CallbackHandler for YieldingHandler {
    async fn handle(&self, _event: &CallbackEvent) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:start", self.name));
        tokio::task::yield_now().await;
        self.log.lock().unwrap().push(format!("{}:end", self.name));
    }
}

/// Panics, either at once or after yielding once.
struct PanickingHandler {
    after_yield: bool,
}

#[async_trait]
impl CallbackHandler for PanickingHandler {
    async fn handle(&self, _event: &CallbackEvent) {
        if self.after_yield {
            tokio::task::yield_now().await;
        }
        panic!("handler failure");
    }
}

fn log() -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(Vec::new()))
}

// --- manager: dispatch order -------------------------------------------------------------

#[tokio::test]
async fn handlers_run_one_after_another_in_registration_order() {
    let log = log();
    let manager = InMemoryCallbackManager::new(vec![
        Arc::new(YieldingHandler {
            name: "a",
            log: log.clone(),
        }),
        Arc::new(YieldingHandler {
            name: "b",
            log: log.clone(),
        }),
        Arc::new(YieldingHandler {
            name: "c",
            log: log.clone(),
        }),
    ]);

    manager.emit(node_start("run-1")).await;

    assert_eq!(
        *log.lock().unwrap(),
        ["a:start", "a:end", "b:start", "b:end", "c:start", "c:end"]
    );
}

// --- manager: failure isolation ----------------------------------------------------------

#[tokio::test]
async fn a_panic_between_handlers_does_not_stop_the_following_ones() {
    let log = log();
    let before = Recorder::new("before", &log);
    let after = Recorder::new("after", &log);
    let last = Recorder::new("last", &log);
    let manager = InMemoryCallbackManager::new(vec![
        before.clone(),
        Arc::new(PanickingHandler { after_yield: false }),
        after.clone(),
        Arc::new(PanickingHandler { after_yield: false }),
        last.clone(),
    ]);

    manager.emit(node_start("run-1")).await;

    assert_eq!(*log.lock().unwrap(), ["before", "after", "last"]);
}

#[tokio::test]
async fn a_panic_after_an_await_point_is_isolated_too() {
    let log = log();
    let after = Recorder::new("after", &log);
    let manager = InMemoryCallbackManager::new(vec![
        Arc::new(PanickingHandler { after_yield: true }),
        after.clone(),
    ]);

    manager.emit(node_start("run-1")).await;

    assert_eq!(after.calls(), 1);
}

#[tokio::test]
async fn a_failing_handler_does_not_break_later_emissions() {
    let log = log();
    let recorder = Recorder::new("r", &log);
    let manager = InMemoryCallbackManager::new(vec![
        Arc::new(PanickingHandler { after_yield: false }),
        recorder.clone(),
    ]);

    manager.emit(node_start("run-1")).await;
    manager.emit(node_start("run-2")).await;

    assert_eq!(recorder.calls(), 2);
}

// --- manager: inherited tags and metadata ------------------------------------------------

#[tokio::test]
async fn inherited_tags_come_before_the_event_tags() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let manager = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        strings(&["inherited-1", "inherited-2"]),
        BTreeMap::new(),
    );

    manager
        .emit(tagged(&["own-1", "own-2"], &[], node_start("run-1")))
        .await;

    assert_eq!(
        handler.last_base().tags,
        Some(strings(&["inherited-1", "inherited-2", "own-1", "own-2"]))
    );
}

#[tokio::test]
async fn event_metadata_overrides_inherited_metadata_and_both_are_kept() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let manager = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        Vec::new(),
        BTreeMap::from([
            ("shared".to_owned(), json!("inherited")),
            ("only-inherited".to_owned(), json!(1)),
        ]),
    );

    manager
        .emit(tagged(
            &[],
            &[("shared", json!("event")), ("only-event", json!(2))],
            node_start("run-1"),
        ))
        .await;

    assert_eq!(
        handler.last_base().metadata,
        Some(BTreeMap::from([
            ("shared".to_owned(), json!("event")),
            ("only-inherited".to_owned(), json!(1)),
            ("only-event".to_owned(), json!(2)),
        ]))
    );
}

#[tokio::test]
async fn an_event_without_tags_or_metadata_receives_empty_collections() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let manager = InMemoryCallbackManager::new(vec![handler.clone()]);

    manager.emit(node_start("run-1")).await;

    let seen = handler.last_base();
    assert_eq!(seen.tags, Some(Vec::new()));
    assert_eq!(seen.metadata, Some(BTreeMap::new()));
}

#[tokio::test]
async fn inherited_context_is_applied_without_a_child_and_identity_fields_survive() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let manager = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        strings(&["root"]),
        BTreeMap::from([("scope".to_owned(), json!("global"))]),
    );
    let mut event = node_start("run-9");
    event.base_mut().node_id = Some("n-7".to_owned());

    manager.emit(event).await;

    let seen = handler.last_base();
    assert_eq!(seen.run_id, "run-9");
    assert_eq!(seen.node_id.as_deref(), Some("n-7"));
    assert_eq!(seen.timestamp, TS);
    assert_eq!(seen.tags, Some(strings(&["root"])));
    assert_eq!(
        seen.metadata,
        Some(BTreeMap::from([("scope".to_owned(), json!("global"))]))
    );
}

// --- manager: children -------------------------------------------------------------------

#[tokio::test]
async fn child_tags_follow_the_parent_tags_and_come_before_the_event_tags() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let root = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        strings(&["root"]),
        BTreeMap::new(),
    );
    let child = root.create_child(strings(&["child-1", "child-2"]), BTreeMap::new());

    child.emit(tagged(&["own"], &[], node_start("run-1"))).await;

    assert_eq!(
        handler.last_base().tags,
        Some(strings(&["root", "child-1", "child-2", "own"]))
    );
}

#[tokio::test]
async fn child_metadata_overrides_the_parent_and_the_event_overrides_both() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let root = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        Vec::new(),
        BTreeMap::from([
            ("a".to_owned(), json!("root")),
            ("b".to_owned(), json!("root")),
            ("c".to_owned(), json!("root")),
        ]),
    );
    let child = root.create_child(
        Vec::new(),
        BTreeMap::from([
            ("b".to_owned(), json!("child")),
            ("c".to_owned(), json!("child")),
        ]),
    );

    child
        .emit(tagged(&[], &[("c", json!("event"))], node_start("run-1")))
        .await;

    assert_eq!(
        handler.last_base().metadata,
        Some(BTreeMap::from([
            ("a".to_owned(), json!("root")),
            ("b".to_owned(), json!("child")),
            ("c".to_owned(), json!("event")),
        ]))
    );
}

#[tokio::test]
async fn a_grandchild_accumulates_the_context_of_every_ancestor() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let root = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        strings(&["root"]),
        BTreeMap::from([("level".to_owned(), json!(0))]),
    );
    let child = root.create_child(
        strings(&["child"]),
        BTreeMap::from([("level".to_owned(), json!(1))]),
    );
    let grandchild = child.create_child(
        strings(&["grandchild"]),
        BTreeMap::from([("depth".to_owned(), json!(2))]),
    );

    grandchild.emit(node_start("run-1")).await;

    let seen = handler.last_base();
    assert_eq!(seen.tags, Some(strings(&["root", "child", "grandchild"])));
    assert_eq!(
        seen.metadata,
        Some(BTreeMap::from([
            ("level".to_owned(), json!(1)),
            ("depth".to_owned(), json!(2)),
        ]))
    );
}

#[tokio::test]
async fn a_child_does_not_change_its_parent() {
    let log = log();
    let handler = Recorder::new("h", &log);
    let root = InMemoryCallbackManager::with_context(
        vec![handler.clone()],
        strings(&["root"]),
        BTreeMap::new(),
    );
    let _child = root.create_child(
        strings(&["child"]),
        BTreeMap::from([("k".to_owned(), json!("v"))]),
    );

    root.emit(node_start("run-1")).await;

    let seen = handler.last_base();
    assert_eq!(seen.tags, Some(strings(&["root"])));
    assert_eq!(seen.metadata, Some(BTreeMap::new()));
}

#[tokio::test]
async fn a_child_keeps_the_handlers_in_order_and_is_a_snapshot() {
    let log = log();
    let first = Recorder::new("first", &log);
    let second = Recorder::new("second", &log);
    let late = Recorder::new("late", &log);
    let mut root = InMemoryCallbackManager::new(vec![first.clone(), second.clone()]);
    let child = root.create_child(Vec::new(), BTreeMap::new());
    root.add_handler(late.clone());

    child.emit(node_start("run-1")).await;

    assert_eq!(*log.lock().unwrap(), ["first", "second"]);
    assert_eq!(late.calls(), 0);

    // A handler added to the child does not leak back into the parent.
    let mut child = root.create_child(Vec::new(), BTreeMap::new());
    let child_only = Recorder::new("child-only", &log);
    child.add_handler(child_only.clone());
    root.emit(node_start("run-2")).await;
    assert_eq!(child_only.calls(), 0);
    assert_eq!(late.calls(), 1);
}

#[tokio::test]
async fn handlers_are_added_after_the_existing_ones() {
    let log = log();
    let mut manager = InMemoryCallbackManager::new(vec![Recorder::new("first", &log)]);
    manager.add_handler(Recorder::new("second", &log));
    manager.add_handler(Recorder::new("third", &log));

    manager.emit(node_start("run-1")).await;

    assert_eq!(*log.lock().unwrap(), ["first", "second", "third"]);
}

// --- MetricsCallbackHandler --------------------------------------------------------------

fn chain_start(run_id: &str) -> CallbackEvent {
    CallbackEvent::OnChainStart {
        base: base(run_id),
        input: json!({}),
    }
}

fn chain_end(run_id: &str) -> CallbackEvent {
    CallbackEvent::OnChainEnd {
        base: base(run_id),
        output: json!({}),
    }
}

#[tokio::test]
async fn metrics_count_every_counted_type_under_its_own_name() {
    let handler = MetricsCallbackHandler::default();
    let events = [
        (chain_start("r"), 1),
        (chain_end("r"), 2),
        (node_start("r"), 3),
        (
            CallbackEvent::OnNodeEnd {
                base: base("r"),
                output: json!({}),
            },
            4,
        ),
        (
            CallbackEvent::OnNodeError {
                base: base("r"),
                error: "boom".to_owned(),
            },
            5,
        ),
    ];
    // The type at position `i` is emitted `i + 1` times: distinct counts prove that no two
    // counters are swapped.
    for (event, times) in &events {
        for _ in 0..*times {
            handler.handle(event).await;
        }
    }

    let counts = handler.counts();
    assert_eq!(
        counts,
        std::collections::HashMap::from([
            ("onChainStart".to_owned(), 1),
            ("onChainEnd".to_owned(), 2),
            ("onNodeStart".to_owned(), 3),
            ("onNodeEnd".to_owned(), 4),
            ("onNodeError".to_owned(), 5),
        ])
    );
}

#[tokio::test]
async fn metrics_ignore_events_they_do_not_count() {
    let handler = MetricsCallbackHandler::default();
    let ignored = [
        CallbackEvent::OnLlmStart {
            base: base("r"),
            input: json!({}),
        },
        CallbackEvent::OnLlmToken {
            base: base("r"),
            token: "t".to_owned(),
        },
        CallbackEvent::OnLlmEnd {
            base: base("r"),
            output: json!({}),
        },
        CallbackEvent::OnLlmError {
            base: base("r"),
            error: "e".to_owned(),
        },
        CallbackEvent::OnToolStart {
            base: base("r"),
            tool: "t".to_owned(),
            input: json!({}),
        },
        CallbackEvent::OnToolEnd {
            base: base("r"),
            tool: "t".to_owned(),
            output: json!({}),
        },
        CallbackEvent::OnToolError {
            base: base("r"),
            tool: "t".to_owned(),
            error: "e".to_owned(),
        },
        CallbackEvent::OnChainError {
            base: base("r"),
            error: "e".to_owned(),
        },
        CallbackEvent::OnAgentAction {
            base: base("r"),
            action: "a".to_owned(),
            payload: None,
        },
        CallbackEvent::OnAgentFinish {
            base: base("r"),
            result: json!({}),
        },
    ];

    for event in &ignored {
        handler.handle(event).await;
    }

    assert!(handler.counts().is_empty());
    assert!(handler.durations_ms().is_empty());
}

#[tokio::test]
async fn a_chain_duration_is_the_elapsed_time_between_start_and_end() {
    let handler = MetricsCallbackHandler::default();

    handler.handle(&chain_start("run-1")).await;
    std::thread::sleep(Duration::from_millis(40));
    handler.handle(&chain_end("run-1")).await;

    let durations = handler.durations_ms();
    let recorded = &durations["run-1"];
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0] >= 40, "recorded {} ms", recorded[0]);
}

#[tokio::test]
async fn a_chain_end_without_a_start_is_counted_but_has_no_duration() {
    let handler = MetricsCallbackHandler::default();

    handler.handle(&chain_end("run-1")).await;

    assert_eq!(handler.counts().get("onChainEnd"), Some(&1));
    assert!(handler.durations_ms().is_empty());
}

#[tokio::test]
async fn a_chain_end_only_uses_the_start_of_its_own_run() {
    let handler = MetricsCallbackHandler::default();

    handler.handle(&chain_start("run-a")).await;
    handler.handle(&chain_end("run-b")).await;

    assert!(!handler.durations_ms().contains_key("run-b"));
    assert!(!handler.durations_ms().contains_key("run-a"));
}

#[tokio::test]
async fn interleaved_runs_get_their_own_durations() {
    let handler = MetricsCallbackHandler::default();

    handler.handle(&chain_start("run-a")).await;
    std::thread::sleep(Duration::from_millis(60));
    handler.handle(&chain_start("run-b")).await;
    handler.handle(&chain_end("run-b")).await;
    handler.handle(&chain_end("run-a")).await;

    let durations = handler.durations_ms();
    assert_eq!(durations.len(), 2);
    // run-a spans the whole of run-b plus the 60 ms sleep before run-b started.
    let (a, b) = (durations["run-a"][0], durations["run-b"][0]);
    assert!(a >= b + 60, "run-a took {a} ms, run-b took {b} ms");
}

#[tokio::test]
async fn a_restarted_run_appends_a_second_duration() {
    let handler = MetricsCallbackHandler::default();

    for _ in 0..2 {
        handler.handle(&chain_start("run-1")).await;
        handler.handle(&chain_end("run-1")).await;
    }

    assert_eq!(handler.durations_ms()["run-1"].len(), 2);
}

// --- ConsoleCallbackHandler and NullCallbackHandler --------------------------------------

const CHILD_FLAG: &str = "AILU_CALLBACKS_CHILD";

/// The libtest harness captures `println!`, so a test that needs to see stdout runs itself in a
/// child process with `--nocapture` and returns what the child printed.
fn stdout_of_child_run(test_name: &str) -> String {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_FLAG, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn the_console_handler_prints_the_type_name_and_the_event() {
    if std::env::var_os(CHILD_FLAG).is_some() {
        ConsoleCallbackHandler
            .handle(&node_start("run-console"))
            .await;
        return;
    }

    let stdout = stdout_of_child_run("the_console_handler_prints_the_type_name_and_the_event");

    // libtest prefixes the first output line with "test <name> ... ".
    let line = stdout
        .lines()
        .find_map(|line| line.find("[callback]").map(|at| &line[at..]))
        .unwrap_or_else(|| panic!("no [callback] line in {stdout:?}"));
    assert!(
        line.starts_with("[callback] onNodeStart OnNodeStart {"),
        "{line}"
    );
    assert!(line.contains("run-console"), "{line}");
}

#[tokio::test]
async fn the_null_handler_prints_nothing() {
    if std::env::var_os(CHILD_FLAG).is_some() {
        NullCallbackHandler.handle(&node_start("run-null")).await;
        return;
    }

    let stdout = stdout_of_child_run("the_null_handler_prints_nothing");

    // Anything printed by the handler would land between "..." and "ok".
    assert!(
        stdout
            .lines()
            .any(|line| line == "test the_null_handler_prints_nothing ... ok"),
        "{stdout:?}"
    );
}

// --- wire format -------------------------------------------------------------------------

fn every_event() -> Vec<(CallbackEvent, &'static str, Value)> {
    vec![
        (
            CallbackEvent::OnLlmStart {
                base: base("r"),
                input: json!({ "p": 1 }),
            },
            "onLLMStart",
            json!({ "input": { "p": 1 } }),
        ),
        (
            CallbackEvent::OnLlmToken {
                base: base("r"),
                token: "tok".to_owned(),
            },
            "onLLMToken",
            json!({ "token": "tok" }),
        ),
        (
            CallbackEvent::OnLlmEnd {
                base: base("r"),
                output: json!("out"),
            },
            "onLLMEnd",
            json!({ "output": "out" }),
        ),
        (
            CallbackEvent::OnLlmError {
                base: base("r"),
                error: "bad".to_owned(),
            },
            "onLLMError",
            json!({ "error": "bad" }),
        ),
        (
            CallbackEvent::OnToolStart {
                base: base("r"),
                tool: "search".to_owned(),
                input: json!([1]),
            },
            "onToolStart",
            json!({ "tool": "search", "input": [1] }),
        ),
        (
            CallbackEvent::OnToolEnd {
                base: base("r"),
                tool: "search".to_owned(),
                output: json!([2]),
            },
            "onToolEnd",
            json!({ "tool": "search", "output": [2] }),
        ),
        (
            CallbackEvent::OnToolError {
                base: base("r"),
                tool: "search".to_owned(),
                error: "bad".to_owned(),
            },
            "onToolError",
            json!({ "tool": "search", "error": "bad" }),
        ),
        (
            CallbackEvent::OnNodeStart {
                base: base("r"),
                input: json!(null),
            },
            "onNodeStart",
            json!({ "input": null }),
        ),
        (
            CallbackEvent::OnNodeEnd {
                base: base("r"),
                output: json!(true),
            },
            "onNodeEnd",
            json!({ "output": true }),
        ),
        (
            CallbackEvent::OnNodeError {
                base: base("r"),
                error: "bad".to_owned(),
            },
            "onNodeError",
            json!({ "error": "bad" }),
        ),
        (
            CallbackEvent::OnChainStart {
                base: base("r"),
                input: json!(3),
            },
            "onChainStart",
            json!({ "input": 3 }),
        ),
        (
            CallbackEvent::OnChainEnd {
                base: base("r"),
                output: json!(4),
            },
            "onChainEnd",
            json!({ "output": 4 }),
        ),
        (
            CallbackEvent::OnChainError {
                base: base("r"),
                error: "bad".to_owned(),
            },
            "onChainError",
            json!({ "error": "bad" }),
        ),
        (
            CallbackEvent::OnAgentAction {
                base: base("r"),
                action: "plan".to_owned(),
                payload: Some(json!({ "step": 1 })),
            },
            "onAgentAction",
            json!({ "action": "plan", "payload": { "step": 1 } }),
        ),
        (
            CallbackEvent::OnAgentFinish {
                base: base("r"),
                result: json!({ "ok": true }),
            },
            "onAgentFinish",
            json!({ "result": { "ok": true } }),
        ),
    ]
}

#[test]
fn every_variant_serializes_to_its_typescript_shape_and_round_trips() {
    for (event, type_name, payload) in every_event() {
        let mut expected = json!({ "type": type_name, "runId": "r", "timestamp": TS });
        expected
            .as_object_mut()
            .unwrap()
            .extend(payload.as_object().unwrap().clone());

        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            expected,
            "{type_name}"
        );
        assert_eq!(event.type_name(), type_name);
        let back: CallbackEvent = serde_json::from_value(expected).unwrap();
        assert_eq!(back, event, "{type_name}");
    }
}

#[test]
fn a_full_base_is_camel_case_and_empty_optionals_are_omitted() {
    let full = CallbackEvent::OnNodeEnd {
        base: CallbackEventBase {
            run_id: "r".to_owned(),
            node_id: Some("n".to_owned()),
            tags: Some(strings(&["t"])),
            metadata: Some(BTreeMap::from([("k".to_owned(), json!(1))])),
            timestamp: TS.to_owned(),
        },
        output: json!(null),
    };
    assert_eq!(
        serde_json::to_value(&full).unwrap(),
        json!({
            "type": "onNodeEnd", "runId": "r", "nodeId": "n", "tags": ["t"],
            "metadata": { "k": 1 }, "timestamp": TS, "output": null
        })
    );

    let bare = serde_json::to_value(node_start("r")).unwrap();
    for field in ["nodeId", "tags", "metadata"] {
        assert!(bare.get(field).is_none(), "{field} should be omitted");
    }
}

#[test]
fn an_agent_action_without_payload_omits_it_and_reads_back_as_none() {
    let event = CallbackEvent::OnAgentAction {
        base: base("r"),
        action: "plan".to_owned(),
        payload: None,
    };

    let value = serde_json::to_value(&event).unwrap();
    assert!(value.get("payload").is_none());
    let back: CallbackEvent = serde_json::from_value(value).unwrap();
    assert_eq!(back, event);
}

#[test]
fn a_serde_failure_is_reported_with_its_context() {
    let source = serde_json::from_str::<CallbackEvent>("{}").unwrap_err();
    let detail = source.to_string();

    let error = CallbackError::from(source);

    assert_eq!(
        error.to_string(),
        format!("failed to (de)serialize callback event: {detail}")
    );
}
