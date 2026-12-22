//! A node that does not know whether a call it made took effect (ADR 0063): the run stops without
//! finishing the node, and a resume enters the node again as the same occurrence.

use std::collections::BTreeMap;
use std::future::{ready, Future};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ailu_graph_core::{GraphState, GraphStatus, NodeId, RunId};
use ailu_graph_runtime::{
    sync_handler, CallReference, Checkpoint, CheckpointId, CheckpointSink, Checkpointer,
    ConditionRegistry, GraphRuntime, InMemoryConditionRegistry, InMemoryNodeRegistry, Interrupt,
    NodeOutput, NodeRegistry, RuntimeError, TransitionBoundary, TransitionCursor, TransitionError,
    TransitionEvents, TransitionFuture, TransitionMode, TransitionReceipt, TransitionSink,
    APPROVAL_IDS_CHANNEL, RECOVERY_NEEDS_REVIEW, SUSPEND_META_KEY,
};
use serde_json::{json, Value};

type Channels = BTreeMap<String, Value>;
/// What `send` was entered with, each time: the run's state version and the channels it read.
type Entries = Arc<Mutex<Vec<(u64, Channels)>>>;

/// A runtime of `graphs`, the first one being the root. Its `send` node is unsure of its call 7
/// when `unsure(entry, state)` holds (1 is the first entry), and counts a pass otherwise. Two
/// runtimes over the same `entries` stand for two processes: they share no run state.
fn runtime(
    graphs: &[Value],
    entries: &Entries,
    unsure: fn(usize, &GraphState) -> bool,
) -> GraphRuntime {
    let mut nodes = InMemoryNodeRegistry::new();
    let entries = Arc::clone(entries);
    let send = sync_handler(move |state| {
        let mut entries = entries.lock().unwrap();
        entries.push((state.version, state.channels.clone()));
        let pass = state.channels.get("pass").and_then(Value::as_u64);
        let update = Channels::from([("pass".to_owned(), json!(pass.unwrap_or(0) + 1))]);
        if !unsure(entries.len(), &state) {
            return NodeOutput::update(update);
        }
        let call = CallReference {
            run_id: state.run_id.clone(),
            node_id: NodeId::from("send"),
            occurrence: state.version,
            call_number: 7,
            effect_key: format!("key-{}", state.version),
        };
        // The update is there to show that nothing else of this output is applied.
        NodeOutput {
            update,
            ..NodeOutput::needs_review(call)
        }
    });
    nodes.register(NodeId::from("send"), send);
    for id in ["split", "join", "done", "failed"] {
        nodes.register(NodeId::from(id), sync_handler(|_| NodeOutput::default()));
    }
    let mut conditions = InMemoryConditionRegistry::new();
    conditions.register(
        "again".to_owned(),
        Box::new(|state| {
            let number = |key| state.channels.get(key).and_then(Value::as_u64);
            number("pass") < number("passes").or(Some(2))
        }),
    );
    let mut graphs = graphs
        .iter()
        .map(|graph| serde_json::from_value(graph.clone()).unwrap());
    GraphRuntime::new(graphs.next().unwrap(), nodes, conditions).with_subgraphs(graphs.collect())
}

fn graph(id: &str, nodes: Value, edges: Value) -> Value {
    json!({
        "id": id, "name": id, "version": "1", "nodes": nodes, "edges": edges,
        "entryNodeId": nodes[0]["id"],
        "channels": { "pass": { "type": "number", "reducer": "replace", "default": 0 } }
    })
}

/// `send`, twice (or `passes` times), then `done`. `send` has retries left and an error edge.
fn looping(id: &str) -> Value {
    graph(
        id,
        json!([
            { "id": "send", "type": "action", "label": "send",
              "retryPolicy": { "maxAttempts": 3, "backoffMs": 0 } },
            { "id": "done", "type": "action", "label": "done" },
            { "id": "failed", "type": "action", "label": "failed" }
        ]),
        json!([
            { "id": "e1", "from": "send", "to": "send", "type": "conditional", "condition": "again" },
            { "id": "e2", "from": "send", "to": "done", "type": "default" },
            { "id": "e3", "from": "send", "to": "failed", "type": "error" }
        ]),
    )
}

/// One node, named after the graph it runs.
fn parent(id: &str, child: &str) -> Value {
    let node = json!({ "id": child, "type": "subgraph", "label": child, "subgraphId": child });
    graph(id, json!([node]), json!([]))
}

fn call(run_id: &str, occurrence: u64) -> Value {
    json!({ "runId": run_id, "nodeId": "send", "occurrence": occurrence, "callNumber": 7,
            "effectKey": format!("key-{occurrence}") })
}

/// Why `state` waits, as its checkpoint says it.
fn wait(state: &GraphState) -> Option<Value> {
    state.channels.get(SUSPEND_META_KEY).cloned()
}

/// The [`wait`] of a run stopped on `calls`.
fn review(calls: &[Value]) -> Option<Value> {
    Some(json!({ "reason": "recovery_needs_review", "calls": calls }))
}

/// Each event as `type run node reason`, without what an event does not have.
fn events(runtime: &GraphRuntime) -> Vec<String> {
    let events = runtime.events().events();
    let line = |event| {
        let event: Value = serde_json::to_value(event).unwrap();
        let fields = ["type", "runId", "nodeId", "reason"];
        let fields = fields.iter().filter_map(|key| event[*key].as_str());
        fields.collect::<Vec<_>>().join(" ")
    };
    events.iter().map(line).collect()
}

fn stops(runtime: &GraphRuntime) -> Vec<String> {
    let mut events = events(runtime);
    events.retain(|event| event.starts_with("run_suspended"));
    events
}

/// Resume `state` on a runtime that never saw the run, as another process does: from JSON.
async fn resume_elsewhere(runtime: &GraphRuntime, state: &GraphState) -> GraphState {
    let wire = serde_json::to_string(state).unwrap();
    runtime.checkpointer().save(Checkpoint {
        id: CheckpointId("handed-over".to_owned()),
        run_id: state.run_id.clone(),
        graph_state: serde_json::from_str(&wire).unwrap(),
        created_at: "0".to_owned(),
    });
    runtime.resume(&state.run_id).await.unwrap()
}

#[test]
fn the_call_travels_only_in_the_interrupt_patch() {
    let reference = call("run", 0);
    let output = NodeOutput::needs_review(serde_json::from_value(reference.clone()).unwrap());
    assert!(output.update.is_empty());
    let interrupt = output.interrupt.expect("review is an interrupt");
    assert_eq!(interrupt.reason, RECOVERY_NEEDS_REVIEW);
    assert_eq!(interrupt.patch[SUSPEND_META_KEY], reference);
}

#[tokio::test]
async fn the_reason_alone_still_applies_the_patch_and_advances_the_version() {
    // Spell out both public structs so an added field breaks this compatibility check.
    let mut nodes = InMemoryNodeRegistry::new();
    nodes.register(
        NodeId::from("send"),
        sync_handler(|_| NodeOutput {
            update: Channels::new(),
            goto: None,
            interrupt: Some(Interrupt {
                reason: RECOVERY_NEEDS_REVIEW.to_owned(),
                patch: Channels::from([("pass".to_owned(), json!(7))]),
            }),
            failure: None,
            failure_category: None,
            sleep_until: None,
            wait_for_signal: None,
        }),
    );
    let graph = serde_json::from_value(looping("root")).unwrap();
    let runtime = GraphRuntime::new(graph, nodes, InMemoryConditionRegistry::new());
    let stopped = runtime
        .start(RunId::from("run"), Channels::new())
        .await
        .unwrap();
    assert_eq!(stopped.status, GraphStatus::Suspended);
    assert_eq!(stopped.version, 1);
    assert_eq!(stopped.channels["pass"], json!(7));
    assert_eq!(wait(&stopped), None);
    assert_eq!(
        stops(&runtime),
        ["run_suspended run send recovery_needs_review"]
    );
}

#[tokio::test]
async fn an_unsure_node_stops_the_run_and_is_not_done() {
    let entries = Entries::default();
    let runtime = runtime(&[looping("root")], &entries, |entry, _| entry == 1);
    let run = RunId::from("run");
    let input = Channels::from([("order".to_owned(), json!("o-1"))]);
    let stopped = runtime.start(run.clone(), input).await.unwrap();

    assert_eq!(stopped.status, GraphStatus::Suspended);
    assert_eq!(stopped.current_node_id, NodeId::from("send"));
    assert_eq!(
        events(&runtime),
        [
            "node_started run send",
            "run_suspended run send recovery_needs_review"
        ],
        "neither done nor failed, no edge followed, no attempt spent"
    );
    let entries = entries.lock().unwrap();
    assert_eq!(entries.len(), 1, "the retry policy did not run it again");

    assert_eq!(wait(&stopped), review(&[call("run", 0)]));
    let mut channels = stopped.channels.clone();
    channels.remove(SUSPEND_META_KEY);
    assert_eq!(channels, entries[0].1, "the channels from before the node");
    assert_eq!(
        runtime.checkpoints(&run).last().unwrap().graph_state,
        stopped
    );
}

#[tokio::test]
async fn each_resume_enters_the_same_occurrence_and_the_next_pass_is_another() {
    let entries = Entries::default();
    let elsewhere = || {
        runtime(&[looping("root")], &entries, |entry, _| {
            matches!(entry, 1 | 2 | 4)
        })
    };
    let started = elsewhere().start(RunId::from("run"), Channels::new()).await;
    let mut state = started.unwrap();
    let mut waits = Vec::new();
    while state.status == GraphStatus::Suspended {
        waits.push(wait(&state));
        state = resume_elsewhere(&elsewhere(), &state).await;
    }

    assert_eq!(state.status, GraphStatus::Completed);
    assert_eq!(state.channels.get("pass"), Some(&json!(2)));
    let entries = entries.lock().unwrap();
    let versions: Vec<u64> = entries.iter().map(|(version, _)| *version).collect();
    assert_eq!(versions, [0, 0, 0, 1, 1], "the version of each entry");
    let (first, second) = (review(&[call("run", 0)]), review(&[call("run", 1)]));
    assert_eq!(waits, [first.clone(), first, second]);
    assert_eq!(wait(&state), None);
    assert_eq!(entries[0], entries[1]);
    assert_eq!(entries[1], entries[2]);
    assert_eq!(entries[3], entries[4]);
}

#[tokio::test]
async fn queued_inputs_go_with_the_checkpoint_and_keep_their_order() {
    for another_process in [false, true] {
        let entries = Entries::default();
        let build = || runtime(&[looping("root")], &entries, |entry, _| entry == 1);
        let (run, send) = (RunId::from("run"), NodeId::from("send"));
        let first = build();
        first.send(&run, &send, json!("a"));
        first.send(&run, &send, json!("b"));
        let stopped = first.start(run.clone(), Channels::new()).await.unwrap();

        let next = if another_process { build() } else { first };
        next.send(&run, &send, json!("c"));
        let done = resume_elsewhere(&next, &stopped).await;
        assert_eq!(done.status, GraphStatus::Completed);
        let read: Vec<Value> = entries
            .lock()
            .unwrap()
            .iter()
            .map(|(_, channels)| channels["__injected"].clone())
            .collect();
        assert_eq!(read, ["a", "a", "b"], "another process: {another_process}");
    }
}

/// The writes of a run that stops at its first node: its entry, the stop, the entry of the resume.
const STOP: usize = 2;
const RESUME: usize = 3;

/// A store that keeps every checkpoint but one.
struct FailsAt {
    write: usize,
    writes: AtomicUsize,
    /// Whether that one was in fact stored, by an earlier try whose answer was lost.
    already_committed: bool,
}

impl FailsAt {
    fn new(write: usize, already_committed: bool) -> Arc<Self> {
        Arc::new(Self {
            write,
            writes: AtomicUsize::new(0),
            already_committed,
        })
    }

    fn fails(&self) -> bool {
        self.writes.fetch_add(1, Ordering::SeqCst) + 1 == self.write
    }
}

impl TransitionSink for FailsAt {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture {
        Box::pin(ready(if !self.fails() {
            Ok(boundary)
        } else if self.already_committed {
            Err(TransitionError::AlreadyCommitted(Box::new(
                TransitionReceipt {
                    cursor: TransitionCursor {
                        root_control_revision: "1".to_owned(),
                        target_revision: None,
                    },
                    checkpoint: serde_json::to_value(&boundary.checkpoint).unwrap(),
                },
            )))
        } else {
            Err(TransitionError::Storage("store unavailable".to_owned()))
        }))
    }
}

impl CheckpointSink for FailsAt {
    fn keep(&self, _: Checkpoint) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(ready(if self.fails() {
            Err("store unavailable".to_owned())
        } else {
            Ok(())
        }))
    }
}

fn with_transitions(runtime: GraphRuntime, sink: Arc<FailsAt>) -> GraphRuntime {
    runtime.with_transition_sink(
        RunId::from("run"),
        TransitionMode::PerNode,
        sink,
        Arc::new(TransitionEvents::new(Box::new(|_| {}))),
    )
}

/// Queue "a" and "b", run until the write that fails (at the stop, or at the resume that follows),
/// queue "c", then resume on the same runtime: what each entry of `send` read, and the failure.
async fn reads_around_a_failed_write(
    install: impl FnOnce(GraphRuntime) -> GraphRuntime,
) -> (Vec<Option<Value>>, RuntimeError) {
    let entries = Entries::default();
    let runtime = install(runtime(&[looping("root")], &entries, |entry, _| entry == 1));
    let (run, send) = (RunId::from("run"), NodeId::from("send"));
    runtime.send(&run, &send, json!("a"));
    runtime.send(&run, &send, json!("b"));
    let input = Channels::from([("passes".to_owned(), json!(3))]);
    let error = match runtime.start(run.clone(), input).await {
        Ok(_) => runtime.resume(&run).await.unwrap_err(),
        Err(error) => error,
    };

    // The stored checkpoint is the one to go on from (ADR 0061).
    if let RuntimeError::Transition(TransitionError::AlreadyCommitted(receipt)) = &error {
        let stored = serde_json::from_value(receipt.checkpoint.clone()).unwrap();
        runtime.checkpointer().save(stored);
    }
    runtime.send(&run, &send, json!("c"));
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    let entries = entries.lock().unwrap();
    let read = entries.iter().map(|(_, c)| c.get("__injected").cloned());
    (read.collect(), error)
}

fn each_input_once() -> Vec<Option<Value>> {
    // The first entry is the one that stopped: its input is read again by the resume.
    ["a", "a", "b", "c"].map(|input| Some(json!(input))).into()
}

async fn check_a_refused_transition(write: usize) {
    let sink = FailsAt::new(write, false);
    let (read, error) = reads_around_a_failed_write(|run| with_transitions(run, sink)).await;
    assert!(matches!(
        error,
        RuntimeError::Transition(TransitionError::Storage(_))
    ));
    assert_eq!(read, each_input_once());
}

async fn check_a_transition_already_committed(write: usize) {
    let sink = FailsAt::new(write, true);
    let (read, error) = reads_around_a_failed_write(|run| with_transitions(run, sink)).await;
    assert!(matches!(
        error,
        RuntimeError::Transition(TransitionError::AlreadyCommitted(_))
    ));
    assert_eq!(read, each_input_once());
}

async fn check_a_failed_checkpoint_sink(write: usize) {
    let sink = FailsAt::new(write, false);
    let (read, error) = reads_around_a_failed_write(|run| run.with_checkpoint_sink(sink)).await;
    assert!(matches!(error, RuntimeError::CheckpointSaveFailed(..)));
    assert_eq!(read, each_input_once());
}

#[tokio::test]
async fn a_stop_the_transition_sink_refused_keeps_its_inputs() {
    check_a_refused_transition(STOP).await;
}

#[tokio::test]
async fn a_stop_already_committed_does_not_queue_its_inputs_twice() {
    check_a_transition_already_committed(STOP).await;
}

#[tokio::test]
async fn a_stop_the_checkpoint_sink_did_not_keep_does_not_queue_its_inputs_twice() {
    check_a_failed_checkpoint_sink(STOP).await;
}

#[tokio::test]
async fn a_resume_the_transition_sink_refused_does_not_queue_its_inputs_twice() {
    check_a_refused_transition(RESUME).await;
}

#[tokio::test]
async fn a_resume_already_committed_keeps_its_inputs() {
    check_a_transition_already_committed(RESUME).await;
}

#[tokio::test]
async fn a_resume_the_checkpoint_sink_did_not_keep_keeps_its_inputs() {
    check_a_failed_checkpoint_sink(RESUME).await;
}

#[tokio::test]
async fn answered_approvals_are_set_aside_then_given_back() {
    let gated = graph(
        "root",
        json!([
            { "id": "review", "type": "human-gate", "label": "review" },
            { "id": "send", "type": "action", "label": "send" }
        ]),
        json!([{ "id": "e", "from": "review", "to": "send", "type": "default" }]),
    );
    let entries = Entries::default();
    let runtime = runtime(&[gated], &entries, |entry, _| entry == 1);
    let started = runtime.start(RunId::from("run"), Channels::new()).await;
    // The host files the gate's request and keeps its id with the state, then resumes.
    let mut waiting = started.unwrap();
    let answered = json!(["approval-1"]);
    let ids = (APPROVAL_IDS_CHANNEL.to_owned(), answered.clone());
    waiting.channels.extend([ids]);

    let stopped = resume_elsewhere(&runtime, &waiting).await;
    assert_eq!(stopped.status, GraphStatus::Suspended);
    assert_eq!(stopped.channels[APPROVAL_IDS_CHANNEL], json!([]));
    let done = resume_elsewhere(&runtime, &stopped).await;
    assert_eq!(done.status, GraphStatus::Completed);
    let entries = entries.lock().unwrap();
    assert_eq!(entries[0].1[APPROVAL_IDS_CHANNEL], answered);
    assert_eq!(entries[0], entries[1]);
}

#[tokio::test]
async fn a_fork_of_the_stop_enters_the_node_as_a_resume_does() {
    let entries = Entries::default();
    let runtime = runtime(&[looping("root")], &entries, |entry, _| entry == 1);
    let run = RunId::from("run");
    runtime.send(&run, &NodeId::from("send"), json!("a"));
    runtime.start(run.clone(), Channels::new()).await.unwrap();

    let stop = runtime.checkpoints(&run).last().unwrap().id.clone();
    let fork = runtime.replay_from(&run, &stop).await.unwrap();
    assert_eq!(fork.status, GraphStatus::Completed);
    let entries = entries.lock().unwrap();
    assert_eq!(entries[0], entries[1]);
}

#[tokio::test]
async fn every_parent_carries_the_reason_and_the_call() {
    let graphs = [
        parent("root", "middle"),
        parent("middle", "leaf"),
        looping("leaf"),
    ];
    let entries = Entries::default();
    let first = runtime(&graphs, &entries, |entry, _| entry <= 2);
    let started = first.start(RunId::from("run"), Channels::new()).await;
    let stopped = started.unwrap();
    let expected = [
        "run_suspended run:middle:leaf send recovery_needs_review",
        "run_suspended run:middle leaf recovery_needs_review",
        "run_suspended run middle recovery_needs_review",
    ];
    assert_eq!(stops(&first), expected);
    let uncertain = review(&[call("run:middle:leaf", 0)]);
    assert_eq!(wait(&stopped), uncertain);

    let second = runtime(&graphs, &entries, |entry, _| entry <= 2);
    let again = resume_elsewhere(&second, &stopped).await;
    assert_eq!(stops(&second), expected);
    assert_eq!(wait(&again), uncertain);
    let done = resume_elsewhere(&second, &again).await;
    assert_eq!(done.status, GraphStatus::Completed);
    let entries = entries.lock().unwrap();
    let versions: Vec<u64> = entries.iter().map(|(version, _)| *version).collect();
    assert_eq!(versions, [0, 0, 0, 1]);
    assert_eq!(entries[0], entries[2]);
}

#[tokio::test]
async fn one_unsure_item_names_the_reason_whatever_its_siblings_wait_on() {
    // Each item sends, then waits at a gate.
    let mut root = parent("root", "item");
    root["nodes"][0]["mapSubgraph"] = json!({ "overChannel": "items", "joinAt": "results" });
    let item = graph(
        "item",
        json!([
            { "id": "send", "type": "action", "label": "send" },
            { "id": "review", "type": "human-gate", "label": "review" }
        ]),
        json!([{ "id": "e", "from": "send", "to": "review", "type": "default" }]),
    );
    let both = review(&[call("run:item:0", 0), call("run:item:2", 0)]);
    for (unsure, reason, uncertain) in [
        ([false, false, false], "human-gate", None),
        ([true, false, true], "recovery_needs_review", both),
    ] {
        let entries = Entries::default();
        let runtime = runtime(&[root.clone(), item.clone()], &entries, |entry, state| {
            entry <= 3 && state.channels["unsure"] == json!(true)
        });
        let items = unsure.map(|unsure| json!({ "unsure": unsure }));
        let input = Channels::from([("items".to_owned(), json!(items))]);
        let stopped = runtime.start(RunId::from("run"), input).await.unwrap();
        assert_eq!(
            stops(&runtime).last().unwrap(),
            &format!("run_suspended run item {reason}")
        );
        assert_eq!(wait(&stopped), uncertain);

        // The unsure items send now and stop at their own gate, which the next resume passes.
        let mut state = stopped;
        while state.status == GraphStatus::Suspended {
            state = resume_elsewhere(&runtime, &state).await;
        }
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels["results"].as_array().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn a_parallel_branch_cannot_stop_the_run() {
    let split = graph(
        "root",
        json!([
            { "id": "split", "type": "action", "label": "split",
              "fanOut": { "parallelTo": ["done", "send"], "joinAt": "join" } },
            { "id": "done", "type": "action", "label": "done" },
            { "id": "send", "type": "action", "label": "send" },
            { "id": "join", "type": "action", "label": "join" }
        ]),
        json!([]),
    );
    let runtime = runtime(&[split], &Entries::default(), |_, _| true);
    let started = runtime.start(RunId::from("run"), Channels::new()).await;
    assert_eq!(started.unwrap().status, GraphStatus::Failed);
    assert!(stops(&runtime).is_empty());
    let events = runtime.events().events();
    let last = serde_json::to_value(events.last().unwrap()).unwrap();
    assert_eq!(last["type"], "run_failed");
    let error = last["error"].as_str().unwrap();
    assert!(error.contains("'send'"), "{error}");
    assert!(
        error.ends_with("a parallel branch cannot suspend"),
        "{error}"
    );
}
