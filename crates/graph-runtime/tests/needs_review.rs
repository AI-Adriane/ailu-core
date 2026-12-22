//! A node that does not know whether a call it made took effect (ADR 0063): the run stops without
//! finishing the node, and a resume enters the node again as the same occurrence.

use std::collections::BTreeMap;
use std::future::{pending, ready, Future};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// What each entry of `send` read from its queue.
fn injected(entries: &Entries) -> Vec<Option<Value>> {
    let entries = entries.lock().unwrap();
    let read = entries.iter().map(|(_, c)| c.get("__injected").cloned());
    read.collect()
}

/// Three passes, for a run that has as many inputs to read.
fn three_passes() -> Channels {
    Channels::from([("passes".to_owned(), json!(3))])
}

#[tokio::test]
async fn in_another_process_the_node_reads_its_input_again_then_those_the_host_queues_again() {
    let entries = Entries::default();
    let build = || runtime(&[looping("root")], &entries, |entry, _| entry == 1);
    let (run, send) = (RunId::from("run"), NodeId::from("send"));
    let first = build();
    for input in ["a", "b", "c"] {
        first.send(&run, &send, json!(input));
    }
    let stopped = first.start(run.clone(), three_passes()).await.unwrap();
    // The checkpoint keeps the input of the interrupted node, not those that no node has read.
    let mut expected = review(&[call("run", 0)]).unwrap();
    expected["injected"] = json!("a");
    assert_eq!(wait(&stopped), Some(expected));

    let next = build();
    next.send(&run, &send, json!("b"));
    next.send(&run, &send, json!("c"));
    let done = resume_elsewhere(&next, &stopped).await;
    assert_eq!(done.status, GraphStatus::Completed);
    let read = ["a", "a", "b", "c"].map(|input| Some(json!(input)));
    assert_eq!(injected(&entries), read);
}

#[tokio::test]
async fn an_input_queued_before_the_resume_of_a_node_that_had_none_is_for_the_next_pass() {
    for another_process in [false, true] {
        let entries = Entries::default();
        let build = || runtime(&[looping("root")], &entries, |entry, _| entry == 1);
        let run = RunId::from("run");
        let first = build();
        let stopped = first.start(run.clone(), Channels::new()).await.unwrap();

        let next = if another_process { build() } else { first };
        next.send(&run, &NodeId::from("send"), json!("a"));
        let done = resume_elsewhere(&next, &stopped).await;
        assert_eq!(done.status, GraphStatus::Completed);
        let read = [None, None, Some(json!("a"))];
        assert_eq!(injected(&entries), read, "{another_process}");
    }
}

#[tokio::test]
async fn a_graph_that_declares_the_suspend_channel_reads_it_the_same_at_each_entry() {
    let mut declared = looping("root");
    declared["channels"]["__suspend"] = json!({ "type": "object", "reducer": "replace" });
    // The same after a wait of another kind, whose resume removes the channel.
    let mut gated = declared.clone();
    let review = json!({ "id": "review", "type": "human-gate", "label": "review" });
    gated["nodes"].as_array_mut().unwrap().push(review);
    let approved = json!({ "id": "e4", "from": "review", "to": "send", "type": "default" });
    gated["edges"].as_array_mut().unwrap().push(approved);
    gated["entryNodeId"] = json!("review");

    for (graph, read) in [(declared, Some(&Value::Null)), (gated, None)] {
        let entries = Entries::default();
        let runtime = runtime(&[graph], &entries, |entry, _| entry == 1);
        let run = RunId::from("run");
        let mut state = runtime.start(run.clone(), Channels::new()).await.unwrap();
        while state.status == GraphStatus::Suspended {
            state = runtime.resume(&run).await.unwrap();
        }
        assert_eq!(state.status, GraphStatus::Completed);
        let entries = entries.lock().unwrap();
        assert_eq!(entries[0].1.get("__suspend"), read);
        assert_eq!(entries[0], entries[1]);
    }
}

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

/// How the store fails its one write.
#[derive(Clone, Copy, Debug)]
enum Failure {
    TransitionRefused,
    TransitionAlreadyCommitted,
    CheckpointSink,
}

/// Run `graphs`, whose `send` is unsure at its first two entries, to the end of its four passes
/// while the store fails one `write`. The inputs go to `target`: "a" and "b" before the start, "c"
/// and "d" at the first two interruptions, a stop or the failure. Gives what each entry read, or
/// `None` when the run has fewer writes.
async fn reads_around(
    graphs: &[Value],
    target: &str,
    failure: Failure,
    write: usize,
) -> Option<Vec<(u64, Channels)>> {
    let entries = Entries::default();
    let already_committed = matches!(failure, Failure::TransitionAlreadyCommitted);
    let sink = FailsAt::new(write, already_committed);
    let runtime = runtime(graphs, &entries, |entry, _| entry <= 2);
    let runtime = match failure {
        Failure::CheckpointSink => runtime.with_checkpoint_sink(sink.clone()),
        _ => with_transitions(runtime, sink.clone()),
    };
    let (run, target, send) = (
        RunId::from("run"),
        RunId::from(target),
        NodeId::from("send"),
    );
    runtime.send(&target, &send, json!("a"));
    runtime.send(&target, &send, json!("b"));
    let input = Channels::from([("passes".to_owned(), json!(4))]);
    let mut later = ["c", "d"].into_iter();
    let mut outcome = runtime.start(run.clone(), input).await;
    loop {
        match &outcome {
            Ok(state) if state.status == GraphStatus::Completed => break,
            Ok(state) => assert_eq!(state.status, GraphStatus::Suspended),
            // The stored checkpoint is the one to go on from (ADR 0061).
            Err(RuntimeError::Transition(TransitionError::AlreadyCommitted(receipt))) => {
                let stored: Checkpoint =
                    serde_json::from_value(receipt.checkpoint.clone()).unwrap();
                let ended = stored.graph_state.status == GraphStatus::Completed;
                if ended && stored.run_id == run {
                    break;
                }
                runtime.checkpointer().save(stored);
            }
            Err(_) => {}
        }
        if let Some(input) = later.next() {
            runtime.send(&target, &send, json!(input));
        }
        outcome = runtime.resume(&run).await;
    }
    let entries = entries.lock().unwrap().clone();
    (sink.writes.load(Ordering::SeqCst) >= write).then_some(entries)
}

#[tokio::test]
async fn whichever_write_fails_after_a_stop_its_node_reads_the_same_until_it_has_a_result() {
    let root = [looping("root")];
    let nested = [parent("root", "child"), looping("child")];
    let mut wrong = Vec::new();
    // From the write that follows the first stop of the root: the entry of its resume.
    for (graphs, target, first) in [(&root[..], "run", 3), (&nested[..], "run:child", 5)] {
        for failure in [
            Failure::TransitionRefused,
            Failure::TransitionAlreadyCommitted,
            Failure::CheckpointSink,
        ] {
            let mut write = first;
            while let Some(entries) = reads_around(graphs, target, failure, write).await {
                let stopped = entries.iter().filter(|(version, _)| *version == 0);
                let mut stopped = stopped.map(|(_, read)| read);
                let same = stopped.all(|read| *read == entries[0].1);
                if !same || entries[0].1["__injected"] != json!("a") {
                    let entry =
                        |(version, c): &(u64, Channels)| json!([version, c.get("__injected")]);
                    let entries: Vec<Value> = entries.iter().map(entry).collect();
                    wrong.push(format!(
                        "{target}, {failure:?}, {write}: {}",
                        json!(entries)
                    ));
                }
                write += 1;
            }
            assert!(
                write > 10,
                "{target}, {failure:?}: the last write is {write}"
            );
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A store that is still writing the second stop of item 0 when it refuses that of item 1.
#[derive(Default)]
struct SecondStops(Mutex<BTreeMap<String, usize>>);

impl TransitionSink for SecondStops {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture {
        let state = &boundary.checkpoint.graph_state;
        if state.status == GraphStatus::Suspended {
            let mut stops = self.0.lock().unwrap();
            let stop = stops.entry(state.run_id.0.clone()).or_default();
            *stop += 1;
            match (state.run_id.as_str(), *stop) {
                ("run:item:0", 2) => return Box::pin(pending()),
                ("run:item:1", 2) => {
                    let error = TransitionError::Storage("store unavailable".to_owned());
                    return Box::pin(ready(Err(error)));
                }
                _ => {}
            }
        }
        Box::pin(ready(Ok(boundary)))
    }
}

/// A root graph that runs the graph `item` for each of its `items`.
fn mapped() -> Value {
    let mut root = parent("root", "item");
    root["nodes"][0]["mapSubgraph"] = json!({ "overChannel": "items", "joinAt": "results" });
    root
}

#[tokio::test]
async fn a_stop_abandoned_during_its_write_loses_no_input() {
    let entries = Entries::default();
    let runtime = runtime(&[mapped(), looping("item")], &entries, |entry, _| {
        entry <= 4
    });
    let runtime = runtime.with_transition_sink(
        RunId::from("run"),
        TransitionMode::PerNode,
        Arc::new(SecondStops::default()),
        Arc::new(TransitionEvents::new(Box::new(|_| {}))),
    );
    let (run, item, send) = (
        RunId::from("run"),
        RunId::from("run:item:0"),
        NodeId::from("send"),
    );
    runtime.send(&item, &send, json!("a"));
    runtime.send(&item, &send, json!("b"));
    let mut input = three_passes();
    input.insert("items".to_owned(), json!([{ "n": 0 }, { "n": 1 }]));
    let stopped = runtime.start(run.clone(), input).await.unwrap();
    assert_eq!(stopped.status, GraphStatus::Suspended);
    runtime.send(&item, &send, json!("c"));
    let refused = runtime.resume(&run).await;
    assert!(
        matches!(refused, Err(RuntimeError::Transition(_))),
        "{refused:?}"
    );
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);

    entries.lock().unwrap().retain(|(_, c)| c["n"] == json!(0));
    let read = ["a", "a", "a", "b", "c"].map(|input| Some(json!(input)));
    assert_eq!(injected(&entries), read);
}

/// A store that fails some checkpoints, once each, and keeps the others.
#[derive(Default)]
struct Store {
    /// The end of a run id, a status, and whether the store never answers instead of refusing.
    fails: Mutex<Vec<(&'static str, GraphStatus, bool)>>,
    kept: Mutex<Vec<GraphState>>,
    /// The host cancels once this checkpoint is kept.
    cancels_at: Mutex<Option<(&'static str, GraphStatus)>>,
    cancelled: AtomicBool,
}

impl Store {
    fn refuse(&self, run: &'static str, status: GraphStatus) {
        self.fails.lock().unwrap().push((run, status, false));
    }

    fn hang(&self, run: &'static str, status: GraphStatus) {
        self.fails.lock().unwrap().push((run, status, true));
    }

    /// Give `runtime` this store, and the cancellation it asks for.
    fn under(self: &Arc<Self>, runtime: GraphRuntime) -> GraphRuntime {
        let store = Arc::clone(self);
        runtime
            .with_checkpoint_sink(self.clone())
            .with_cancel_check(Arc::new(move || store.cancelled.load(Ordering::SeqCst)))
    }
}

impl CheckpointSink for Store {
    fn keep(
        &self,
        checkpoint: Checkpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let state = checkpoint.graph_state;
        let is = |run: &str, status: GraphStatus| {
            state.run_id.as_str().ends_with(run) && state.status == status
        };
        let mut fails = self.fails.lock().unwrap();
        if let Some(index) = fails.iter().position(|(run, status, _)| is(run, *status)) {
            let (_, _, hangs) = fails.remove(index);
            if hangs {
                return Box::pin(pending());
            }
            return Box::pin(ready(Err("store unavailable".to_owned())));
        }
        let mut cancels_at = self.cancels_at.lock().unwrap();
        if cancels_at.is_some_and(|(run, status)| is(run, status)) {
            *cancels_at = None;
            self.cancelled.store(true, Ordering::SeqCst);
        }
        self.kept.lock().unwrap().push(state);
        Box::pin(ready(Ok(())))
    }
}

/// Drive `run` until the store stops answering, then drop it, as a process that dies does.
async fn abandoned(run: impl Future<Output = Result<GraphState, RuntimeError>>) {
    tokio::select! {
        biased;
        ended = run => panic!("the store answered: {ended:?}"),
        () = ready(()) => {}
    }
}

/// `send`, once.
fn single(id: &str) -> Value {
    let node = json!({ "id": "send", "type": "action", "label": "send" });
    graph(id, json!([node]), json!([]))
}

/// `first`, then `second`, for a `send` and a human gate.
fn gated(id: &str, first: &str, second: &str) -> Value {
    let node = |id: &str| {
        let node_type = if id == "send" { "action" } else { "human-gate" };
        json!({ "id": id, "type": node_type, "label": id })
    };
    let edge = json!({ "id": "e", "from": first, "to": second, "type": "default" });
    graph(id, json!([node(first), node(second)]), json!([edge]))
}

/// `send`, then a human gate, then `done`.
fn reviewed(id: &str) -> Value {
    let mut graph = gated(id, "send", "review");
    let done = json!({ "id": "done", "type": "action", "label": "done" });
    graph["nodes"].as_array_mut().unwrap().push(done);
    let approved = json!({ "id": "a", "from": "review", "to": "done", "type": "default" });
    graph["edges"].as_array_mut().unwrap().push(approved);
    graph
}

fn one_item() -> Channels {
    Channels::from([("items".to_owned(), json!([{ "n": 0 }]))])
}

fn two_items() -> Channels {
    Channels::from([("items".to_owned(), json!([{ "n": 0 }, { "n": 1 }]))])
}

/// What `send` was entered with for the item `n`.
fn entries_of(entries: &Entries, n: u64) -> Vec<(u64, Channels)> {
    let entries = entries.lock().unwrap();
    let of_item = entries.iter().filter(|(_, c)| c["n"] == json!(n));
    of_item.cloned().collect()
}

#[tokio::test]
async fn a_refused_stop_of_an_item_waits_in_its_parent_and_a_finished_item_does_not_run_again() {
    let direct = [mapped(), single("item")];
    let nested = [mapped(), parent("item", "child"), single("child")];
    let (item, child) = ("run:item:1", "run:item:1:child");
    for (graphs, uncertain, refused, said) in [
        (&direct[..], item, &[item][..], &["run item"][..]),
        (&direct[..], item, &[item, "run"][..], &[][..]),
        (
            &nested[..],
            child,
            &[child][..],
            &["run:item:1 child", "run item"][..],
        ),
        (&nested[..], child, &[child, item, "run"][..], &[][..]),
    ] {
        for cancelled in [false, true] {
            let case = format!("{refused:?} refused, cancelled: {cancelled}");
            let entries = Entries::default();
            let store = Arc::new(Store::default());
            for run in refused {
                store.refuse(run, GraphStatus::Suspended);
            }
            let runtime = store.under(runtime(graphs, &entries, |entry, state| {
                entry <= 2 && state.channels["n"] == json!(1)
            }));
            let run = RunId::from("run");

            let started = runtime.start(run.clone(), two_items()).await;
            let stopped = if refused.contains(&"run") {
                assert!(
                    matches!(started, Err(RuntimeError::CheckpointSaveFailed(..))),
                    "{case}: {started:?}"
                );
                runtime.checkpointer().load(&run).unwrap().graph_state
            } else {
                started.unwrap_or_else(|error| panic!("{case}: {error:?}"))
            };
            assert_eq!(stopped.status, GraphStatus::Suspended, "{case}");
            assert_eq!(wait(&stopped), review(&[call(uncertain, 0)]), "{case}");
            // A run whose stop was refused does not say it.
            let said = said.iter();
            let said = said.map(|stop| format!("run_suspended {stop} recovery_needs_review"));
            assert_eq!(stops(&runtime), said.collect::<Vec<_>>(), "{case}");

            if cancelled {
                store.cancelled.store(true, Ordering::SeqCst);
                let state = runtime.resume(&run).await.unwrap();
                assert_eq!(state.status, GraphStatus::Cancelled, "{case}");
                store.cancelled.store(false, Ordering::SeqCst);
            }
            let done = runtime.resume(&run).await.unwrap();
            assert_eq!(done.status, GraphStatus::Completed, "{case}");
            for item in [0, 1] {
                assert_eq!(done.channels["results"][item]["pass"], json!(1), "{case}");
            }
            assert_eq!(entries_of(&entries, 0).len(), 1, "{case}");
            let unsure = entries_of(&entries, 1);
            assert_eq!(unsure.len(), 2, "{case}");
            assert_eq!(unsure[0], unsure[1], "{case}");
        }
    }
}

#[tokio::test]
async fn an_item_that_could_not_be_entered_again_still_waits_on_its_call() {
    for another_process in [false, true] {
        let entries = Entries::default();
        let build = || {
            runtime(
                &[mapped(), gated("item", "send", "review")],
                &entries,
                |entry, state| entry == 1 && state.channels["n"] == json!(0),
            )
        };
        let store = Arc::new(Store::default());
        let runtime = build().with_checkpoint_sink(store.clone());
        let (run, item) = (RunId::from("run"), RunId::from("run:item:0"));
        for input in ["a", "b"] {
            runtime.send(&item, &NodeId::from("send"), json!(input));
        }
        let stopped = runtime.start(run.clone(), two_items()).await.unwrap();
        let uncertain = review(&[call("run:item:0", 0)]);
        assert_eq!(wait(&stopped), uncertain);

        // The host resumes for the other item, which waits at its gate.
        store.refuse("run:item:0", GraphStatus::Running);
        let waiting = runtime.resume(&run).await.unwrap();
        assert_eq!(waiting.status, GraphStatus::Suspended);
        assert_eq!(wait(&waiting), uncertain);
        assert_eq!(entries_of(&entries, 0).len(), 1);

        let next = if another_process { build() } else { runtime };
        let gate = resume_elsewhere(&next, &waiting).await;
        assert_eq!(gate.status, GraphStatus::Suspended);
        assert_eq!(wait(&gate), None);
        let read = entries_of(&entries, 0);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0], read[1], "the same version, channels and input");
        assert_eq!(read[0].1["__injected"], json!("a"));

        let done = resume_elsewhere(&next, &gate).await;
        assert_eq!(done.status, GraphStatus::Completed);
        for item in [0, 1] {
            assert_eq!(done.channels["results"][item]["pass"], json!(1));
        }
        assert_eq!(entries_of(&entries, 1).len(), 1);
    }
}

#[tokio::test]
async fn an_item_whose_gate_was_refused_ends_in_error_and_its_action_never_runs() {
    let entries = Entries::default();
    let store = Arc::new(Store::default());
    store.refuse("run:item:0", GraphStatus::Suspended);
    let graphs = [mapped(), gated("item", "review", "send")];
    let runtime = runtime(&graphs, &entries, |_, _| false).with_checkpoint_sink(store);
    let run = RunId::from("run");
    let stopped = runtime.start(run.clone(), two_items()).await.unwrap();
    assert_eq!(stopped.status, GraphStatus::Suspended);
    // The gate of the other item is answered.
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    let error = done.channels["results"][0]["error"].as_str().unwrap();
    assert!(error.contains("store unavailable"), "{error}");
    assert_eq!(done.channels["results"][1]["pass"], json!(1));
    assert!(entries_of(&entries, 0).is_empty());
}

#[tokio::test]
async fn an_item_refused_after_its_call_was_settled_ends_in_error() {
    let entries = Entries::default();
    let store = Arc::new(Store::default());
    let graphs = [mapped(), single("item")];
    let runtime =
        runtime(&graphs, &entries, |entry, _| entry == 1).with_checkpoint_sink(store.clone());
    let run = RunId::from("run");
    let stopped = runtime.start(run.clone(), one_item()).await.unwrap();
    assert_eq!(wait(&stopped), review(&[call("run:item:0", 0)]));
    store.refuse("run:item:0", GraphStatus::Completed);
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    let error = done.channels["results"][0]["error"].as_str().unwrap();
    assert!(error.contains("store unavailable"), "{error}");
    assert_eq!(entries_of(&entries, 0).len(), 2);
}

/// The error of the item 0, once the run is over.
fn refused_item(done: &GraphState) {
    assert_eq!(done.status, GraphStatus::Completed);
    let error = done.channels["results"][0]["error"].as_str();
    assert!(
        error.is_some_and(|error| error.contains("store unavailable")),
        "{:?}",
        done.channels["results"]
    );
}

#[tokio::test]
async fn another_process_goes_on_from_the_entry_of_a_resume_with_the_same_input() {
    let entries = Entries::default();
    let build = || runtime(&[single("root")], &entries, |entry, _| entry == 1);
    let store = Arc::new(Store::default());
    let first = store.under(build());
    let run = RunId::from("run");
    for input in ["a", "b"] {
        first.send(&run, &NodeId::from("send"), json!(input));
    }
    let stopped = first.start(run.clone(), Channels::new()).await.unwrap();
    // The process dies before the store keeps the result of the node.
    store.hang("run", GraphStatus::Completed);
    abandoned(first.resume(&run)).await;
    let entry = store.kept.lock().unwrap().last().unwrap().clone();
    assert_eq!(entry.status, GraphStatus::Running);
    assert_eq!(wait(&entry), wait(&stopped));

    let done = resume_elsewhere(&build(), &entry).await;
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(wait(&done), None);
    let entries = entries.lock().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].1["__injected"], json!("a"));
    assert_eq!(entries[0], entries[1]);
    assert_eq!(entries[1], entries[2]);
}

#[tokio::test]
async fn a_run_cancelled_before_its_stopped_node_ran_still_names_the_call() {
    let single = [single("root")];
    let items = [mapped(), gated("item", "send", "review")];
    for (graphs, target) in [(&single[..], "run"), (&items[..], "run:item:0")] {
        for refused in [false, true] {
            for another_process in [false, true] {
                let case = format!("{target}, refused: {refused}, elsewhere: {another_process}");
                let entries = Entries::default();
                let build = || runtime(graphs, &entries, |entry, _| entry == 1);
                let store = Arc::new(Store::default());
                let first = store.under(build());
                let run = RunId::from("run");
                for input in ["a", "b"] {
                    first.send(&RunId::from(target), &NodeId::from("send"), json!(input));
                }
                let mut input = two_items();
                input.insert("n".to_owned(), json!(0));
                let stopped = first.start(run.clone(), input).await.unwrap();

                *store.cancels_at.lock().unwrap() = Some((target, GraphStatus::Running));
                if refused {
                    store.refuse(target, GraphStatus::Cancelled);
                }
                let state = match first.resume(&run).await {
                    Ok(state) => state,
                    Err(error) => {
                        assert!(refused && target == "run", "{case}: {error:?}");
                        first.checkpointer().load(&run).unwrap().graph_state
                    }
                };
                store.cancelled.store(false, Ordering::SeqCst);
                assert_eq!(state.status, GraphStatus::Cancelled, "{case}");
                assert_eq!(wait(&state), wait(&stopped), "{case}");
                assert_eq!(entries_of(&entries, 0).len(), 1, "{case}");

                let next = if another_process { build() } else { first };
                let mut state = resume_elsewhere(&next, &state).await;
                while state.status == GraphStatus::Suspended {
                    state = resume_elsewhere(&next, &state).await;
                }
                assert_eq!(state.status, GraphStatus::Completed, "{case}");
                let read = entries_of(&entries, 0);
                assert_eq!(read.len(), 2, "{case}");
                assert_eq!(read[0].1["__injected"], json!("a"), "{case}");
                assert_eq!(read[0], read[1], "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_stop_abandoned_then_an_entry_refused_still_waits_on_the_call() {
    let entries = Entries::default();
    let store = Arc::new(Store::default());
    let graphs = [mapped(), single("item")];
    let runtime = store.under(runtime(&graphs, &entries, |entry, _| entry == 1));
    let run = RunId::from("run");
    store.hang("run:item:0", GraphStatus::Suspended);
    abandoned(runtime.start(run.clone(), one_item())).await;
    store.refuse("run:item:0", GraphStatus::Running);
    let waiting = runtime.resume(&run).await.unwrap();
    assert_eq!(waiting.status, GraphStatus::Suspended);
    assert_eq!(wait(&waiting), review(&[call("run:item:0", 0)]));
    assert_eq!(entries_of(&entries, 0).len(), 1);

    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    let read = entries_of(&entries, 0);
    assert_eq!(read.len(), 2);
    assert_eq!(read[0], read[1]);
}

#[tokio::test]
async fn an_item_of_a_fork_refused_after_its_call_was_settled_ends_in_error() {
    for (item, status) in [
        (reviewed("item"), GraphStatus::Suspended),
        (single("item"), GraphStatus::Completed),
    ] {
        let entries = Entries::default();
        let store = Arc::new(Store::default());
        let runtime = store.under(runtime(&[mapped(), item], &entries, |entry, _| entry == 1));
        let run = RunId::from("run");
        runtime.start(run.clone(), one_item()).await.unwrap();
        let stop = runtime.checkpoints(&run).last().unwrap().id.clone();
        store.refuse(":item:0", status);
        let fork = runtime.replay_from(&run, &stop).await.unwrap();
        refused_item(&fork);
        assert_eq!(entries_of(&entries, 0).len(), 2);
        let events = events(&runtime);
        assert!(!events.iter().any(|event| event.ends_with(" done")));
    }
}

#[tokio::test]
async fn a_gate_refused_below_an_item_whose_call_was_settled_is_never_passed() {
    let entries = Entries::default();
    let store = Arc::new(Store::default());
    let graphs = [mapped(), parent("item", "child"), reviewed("child")];
    let runtime = store.under(runtime(&graphs, &entries, |entry, _| entry == 1));
    let run = RunId::from("run");
    let stopped = runtime.start(run.clone(), two_items()).await.unwrap();
    assert_eq!(wait(&stopped), review(&[call("run:item:0:child", 0)]));
    store.refuse("run:item:0:child", GraphStatus::Suspended);
    let done = runtime.resume(&run).await.unwrap();
    refused_item(&done);
    let mut started = events(&runtime);
    started.retain(|event| event.starts_with("node_started") && event.ends_with(" done"));
    assert_eq!(started, ["node_started run:item:1:child done"]);
}

#[tokio::test]
async fn a_gate_refused_under_the_checkpoint_id_of_an_earlier_stop_is_never_passed() {
    // The item prepares first, so that its stop and its gate are both written under the number 3.
    let mut item = reviewed("item");
    let prepare = json!({ "id": "split", "type": "action", "label": "prepare" });
    item["nodes"].as_array_mut().unwrap().push(prepare);
    let prepared = json!({ "id": "p", "from": "split", "to": "send", "type": "default" });
    item["edges"].as_array_mut().unwrap().push(prepared);
    item["entryNodeId"] = json!("split");
    let entries = Entries::default();
    let build = || runtime(&[mapped(), item.clone()], &entries, |entry, _| entry == 1);
    let first = build();
    let run = RunId::from("run");
    let stopped = first.start(run.clone(), one_item()).await.unwrap();
    let stop = first.checkpoints(&RunId::from("run:item:0"));
    let stop = stop.last().unwrap().id.0.clone();

    // Another process counts its checkpoints from the start.
    let store = Arc::new(Store::default());
    let second = store.under(build());
    store.refuse("run:item:0", GraphStatus::Suspended);
    let done = resume_elsewhere(&second, &stopped).await;
    refused_item(&done);
    let error = done.channels["results"][0]["error"].as_str().unwrap();
    assert!(error.contains(&stop), "{error} is not about {stop}");
    let events = events(&second);
    assert!(!events.iter().any(|event| event.ends_with(" done")));
}

#[tokio::test]
async fn a_node_that_enters_again_for_its_call_spends_no_step() {
    let mut item = single("item");
    item["recursionLimit"] = json!(1);
    let mut root = mapped();
    root["recursionLimit"] = json!(1);
    let entries = Entries::default();
    let runtime = runtime(&[root, item], &entries, |entry, _| entry <= 2);
    let run = RunId::from("run");
    let mut state = runtime.start(run.clone(), one_item()).await.unwrap();
    for _ in 0..2 {
        assert_eq!(state.status, GraphStatus::Suspended);
        assert_eq!(wait(&state), review(&[call("run:item:0", 0)]));
        state = runtime.resume(&run).await.unwrap();
    }
    assert_eq!(state.status, GraphStatus::Completed);
    assert_eq!(state.channels["results"][0]["pass"], json!(1));
}

#[tokio::test]
async fn a_declared_suspend_channel_reads_the_same_after_a_refused_entry() {
    let mut declared = single("root");
    declared["channels"]["__suspend"] = json!({ "type": "object", "reducer": "replace" });
    let entries = Entries::default();
    let store = Arc::new(Store::default());
    let runtime = store.under(runtime(&[declared], &entries, |entry, _| entry == 1));
    let run = RunId::from("run");
    runtime.start(run.clone(), Channels::new()).await.unwrap();
    store.refuse("run", GraphStatus::Running);
    let refused = runtime.resume(&run).await;
    assert!(
        matches!(refused, Err(RuntimeError::CheckpointSaveFailed(..))),
        "{refused:?}"
    );
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    let entries = entries.lock().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].1["__suspend"], Value::Null);
    assert_eq!(entries[0], entries[1]);
}

#[tokio::test]
async fn a_loop_over_a_subgraph_runs_the_child_at_each_pass() {
    let mut root = parent("root", "child");
    root["edges"] = json!([{ "id": "e", "from": "child", "to": "child", "type": "conditional",
                             "condition": "again" }]);
    let entries = Entries::default();
    let runtime = runtime(&[root, single("child")], &entries, |_, _| false);
    let done = runtime
        .start(RunId::from("run"), Channels::new())
        .await
        .unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(done.channels["pass"], json!(2));
    assert_eq!(entries.lock().unwrap().len(), 2);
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
