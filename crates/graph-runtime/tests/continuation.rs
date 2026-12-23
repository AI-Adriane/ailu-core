//! A node hands a continuation over with its interrupt (ADR 0053 D1): the runtime keeps it under
//! the node's id, gives it back to that node alone, and drops it once the node is done.

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ailu_graph_core::{GraphState, GraphStatus, NodeId, RunId};
use ailu_graph_runtime::{
    sync_handler, CallReference, Checkpoint, CheckpointId, Checkpointer, GateRevision,
    GraphRuntime, InMemoryConditionRegistry, InMemoryNodeRegistry, Interrupt, NodeOutput,
    NodeRegistry, RunEvent, TransitionBoundary, TransitionEvents, TransitionFuture, TransitionMode,
    TransitionSink, AGENT_RESUME_KEY, APPROVAL_IDS_CHANNEL, RESUME_KEY, SUBGRAPH_STATES_KEY,
};
use serde_json::{json, Value};

type Channels = BTreeMap<String, Value>;
/// What each node and each condition was given, in order, by name.
type Reads = Arc<Mutex<Vec<(String, Channels)>>>;

/// A runtime of `graphs`, the first one being the root. Each node gives what `act` says for its
/// name, its entry (1 is the first) and what it read; the condition `look` holds unless `act` fails
/// it. Two runtimes over the same `reads` stand for two processes: they share no run state.
fn runtime(
    graphs: &[Value],
    reads: &Reads,
    act: impl Fn(&str, usize, &Channels) -> NodeOutput + Send + Sync + 'static,
) -> GraphRuntime {
    let reads = Arc::clone(reads);
    let enter = Arc::new(move |name: &str, read: &Channels| {
        let mut reads = reads.lock().unwrap();
        reads.push((name.to_owned(), read.clone()));
        let entry = reads.iter().filter(|(reader, _)| reader == name).count();
        act(name, entry, read)
    });
    let mut nodes = InMemoryNodeRegistry::new();
    for id in ["before", "work", "branch", "join", "after"] {
        let enter = Arc::clone(&enter);
        let handler = sync_handler(move |state| enter(id, &state.channels));
        nodes.register(NodeId::from(id), handler);
    }
    let mut conditions = InMemoryConditionRegistry::new();
    conditions.register_fallible(
        "look".to_owned(),
        Box::new(move |state: &GraphState| {
            enter("look", &state.channels).failure.map_or(Ok(true), Err)
        }),
    );
    let mut graphs = graphs
        .iter()
        .map(|graph| serde_json::from_value(graph.clone()).unwrap());
    GraphRuntime::new(graphs.next().unwrap(), nodes, conditions).with_subgraphs(graphs.collect())
}

/// What `work` hands over, in the form of ADR 0053 D1. Its numbers are inside a string, since a
/// host that parses its JSON and writes it again may round them.
fn continuation() -> Value {
    json!({ "v": 1, "agent": "digest", "sha256": "digest",
            "body": r#"{"callInput":"{\"amount\":40.0,\"order\":9007199254740993}"}"# })
}

/// A part of the [`continuation`] that nothing else holds.
const MARK: &str = "9007199254740993";

/// `work` acts when it reads no continuation, then waits with one. It ends once it reads it.
fn act_once(name: &str, _entry: usize, read: &Channels) -> NodeOutput {
    if name != "work" || read.contains_key(RESUME_KEY) {
        return NodeOutput::default();
    }
    let patch = Channels::from([("asked".to_owned(), json!(true))]);
    NodeOutput::interrupt("wait", patch).with_continuation(continuation())
}

/// The text of the continuation `work` read at each entry. It acted at each `None`.
fn read_back(reads: &Reads) -> Vec<Option<String>> {
    let reads = reads.lock().unwrap();
    let work = reads.iter().filter(|(name, _)| name == "work");
    let texts = work.map(|(_, read)| read.get(RESUME_KEY).map(Value::to_string));
    texts.collect()
}

/// The [`continuation`] as [`read_back`] gives it: byte for byte what `work` handed over.
fn same() -> Option<String> {
    Some(continuation().to_string())
}

/// The continuations `state` keeps, by node.
fn kept(state: &GraphState) -> Option<&Value> {
    state.channels.get(AGENT_RESUME_KEY)
}

fn graph(id: &str, nodes: Value, edges: Value) -> Value {
    json!({ "id": id, "name": id, "version": "1", "channels": {}, "nodes": nodes, "edges": edges,
            "entryNodeId": nodes[0]["id"] })
}

fn node(id: &str) -> Value {
    json!({ "id": id, "type": "action", "label": id })
}

/// The human gate `review`. A change asked for there goes back to `work`.
fn review() -> Value {
    json!({ "id": "review", "type": "human-gate", "label": "review", "producer": "work" })
}

fn edge(from: &str, to: &str) -> Value {
    json!({ "id": format!("{from}-{to}"), "from": from, "to": to, "type": "default" })
}

/// `work`, alone.
fn single(id: &str) -> Value {
    graph(id, json!([node("work")]), json!([]))
}

/// One node, named after the graph it runs.
fn parent(id: &str, child: &str) -> Value {
    let node = json!({ "id": child, "type": "subgraph", "label": child, "subgraphId": child });
    graph(id, json!([node]), json!([]))
}

/// A root that runs the graph `item` for each of its `items`.
fn mapped() -> Value {
    let mut root = parent("root", "item");
    root["nodes"][0]["mapSubgraph"] = json!({ "overChannel": "items", "joinAt": "results" });
    root
}

fn items(count: u64) -> Channels {
    let items: Vec<Value> = (0..count).map(|n| json!({ "n": n })).collect();
    Channels::from([("items".to_owned(), json!(items))])
}

/// `work` in a run, in a child run and in an item, with the id of the run it is in.
fn placements() -> [(Vec<Value>, &'static str); 3] {
    [
        (vec![single("root")], "run"),
        (vec![parent("root", "child"), single("child")], "run:child"),
        (vec![mapped(), single("item")], "run:item:0"),
    ]
}

/// An event as `type run node reason`, without what it does not have.
fn line(event: &RunEvent) -> String {
    let event = serde_json::to_value(event).unwrap();
    let fields = ["type", "runId", "nodeId", "reason"];
    let fields = fields.iter().filter_map(|key| event[*key].as_str());
    fields.collect::<Vec<_>>().join(" ")
}

/// Resume `state` from JSON. On a runtime that never saw the run, it is what another process does.
async fn resume_from(runtime: &GraphRuntime, state: &GraphState) -> GraphState {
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
fn the_continuation_travels_only_in_the_interrupt_patch() {
    // Spell out both public structs so an added field breaks this compatibility check.
    let written_out = NodeOutput {
        update: Channels::new(),
        goto: None,
        interrupt: Some(Interrupt {
            reason: "wait".to_owned(),
            patch: Channels::from([(AGENT_RESUME_KEY.to_owned(), continuation())]),
        }),
        failure: None,
        failure_category: None,
        sleep_until: None,
        wait_for_signal: None,
    };
    let handed_over = NodeOutput::interrupt("wait", Channels::new());
    assert_eq!(handed_over.with_continuation(continuation()), written_out);
}

#[test]
fn only_an_interrupt_carries_a_continuation() {
    let carries = |output: NodeOutput| output.clone().with_continuation(continuation()) != output;
    assert!(carries(NodeOutput::interrupt("wait", Channels::new())));
    for output in [
        NodeOutput::update(Channels::from([("n".to_owned(), json!(1))])),
        NodeOutput::sleep("0"),
        NodeOutput::wait_for_signal("paid"),
        NodeOutput::failure("down"),
    ] {
        assert!(!carries(output.clone()), "{output:?}");
    }
}

#[tokio::test]
async fn a_parallel_branch_hands_no_continuation_over() {
    // `before` waits with a continuation, then runs `work` as a branch. A branch cannot suspend the
    // run, so the run fails: it keeps what `before` handed over, and nothing from `work`.
    let mut split = graph(
        "root",
        json!([node("before"), node("work"), node("join")]),
        json!([]),
    );
    split["nodes"][0]["fanOut"] = json!({ "parallelTo": ["work"], "joinAt": "join" });
    let runtime = runtime(&[split], &Reads::default(), |_, entry, read| {
        act_once("work", entry, read)
    });
    let run = RunId::from("run");
    runtime.start(run.clone(), Channels::new()).await.unwrap();
    let failed = runtime.resume(&run).await.unwrap();
    assert_eq!(failed.status, GraphStatus::Failed);
    assert_eq!(kept(&failed), Some(&json!({ "before": continuation() })));
}

#[tokio::test]
async fn the_suspension_keeps_it_in_its_own_checkpoint() {
    let runtime = runtime(&[single("root")], &Reads::default(), act_once);
    let run = RunId::from("run");
    let waiting = runtime.start(run.clone(), Channels::new()).await.unwrap();

    assert_eq!(waiting.status, GraphStatus::Suspended);
    assert_eq!(waiting.version, 1);
    let expected = [
        ("asked".to_owned(), json!(true)),
        (
            AGENT_RESUME_KEY.to_owned(),
            json!({ "work": continuation() }),
        ),
    ];
    assert_eq!(waiting.channels, Channels::from(expected));
    let checkpoints = runtime.checkpoints(&run);
    assert_eq!(checkpoints.len(), 2, "the start, then the suspension");
    assert_eq!(checkpoints[1].graph_state, waiting);
    let events: Vec<String> = runtime.events().events().iter().map(line).collect();
    assert_eq!(
        events,
        ["node_started run work", "run_suspended run work wait"]
    );
}

#[tokio::test]
async fn another_process_gives_it_back_byte_for_byte() {
    for (graphs, target) in placements() {
        let reads = Reads::default();
        let first = runtime(&graphs, &reads, act_once);
        let waiting = first.start(RunId::from("run"), items(1)).await.unwrap();
        assert_eq!(waiting.status, GraphStatus::Suspended, "{target}");

        let done = resume_from(&runtime(&graphs, &reads, act_once), &waiting).await;
        assert_eq!(read_back(&reads), [None, same()], "{target}");
        assert_eq!(done.status, GraphStatus::Completed, "{target}");
    }
}

#[tokio::test]
async fn each_attempt_reads_it() {
    let mut retried = single("root");
    retried["nodes"][0]["retryPolicy"] = json!({ "maxAttempts": 3, "backoffMs": 0 });
    let reads = Reads::default();
    let runtime = runtime(&[retried], &reads, |name, entry, read| match entry {
        2 | 3 => NodeOutput::failure("down"),
        _ => act_once(name, entry, read),
    });
    let run = RunId::from("run");
    runtime.start(run.clone(), Channels::new()).await.unwrap();
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(read_back(&reads), [None, same(), same(), same()]);
}

#[tokio::test]
async fn the_next_interrupt_replaces_it_or_drops_it() {
    let reads = Reads::default();
    let runtime = runtime(&[single("root")], &reads, |_, entry, _| {
        let interrupt = NodeOutput::interrupt("wait", Channels::new());
        match entry {
            1 => interrupt.with_continuation(json!("first")),
            2 => interrupt.with_continuation(json!("second")),
            3 => interrupt,
            _ => NodeOutput::default(),
        }
    });
    let run = RunId::from("run");
    let mut state = runtime.start(run.clone(), Channels::new()).await.unwrap();
    let mut at_each_wait = Vec::new();
    while state.status == GraphStatus::Suspended {
        at_each_wait.push(kept(&state).cloned());
        state = runtime.resume(&run).await.unwrap();
    }
    assert_eq!(state.status, GraphStatus::Completed);
    let [first, second] = ["first", "second"].map(|value| Some(json!({ "work": value })));
    assert_eq!(at_each_wait, [first, second, None]);
    let [first, second] = ["first", "second"].map(|value| Some(json!(value).to_string()));
    assert_eq!(read_back(&reads), [None, first, second, None]);
}

#[tokio::test]
async fn a_stop_on_an_uncertain_call_leaves_it_as_it_is() {
    let reads = Reads::default();
    let runtime = runtime(&[single("root")], &reads, |name, entry, read| {
        if entry != 2 {
            return act_once(name, entry, read);
        }
        let stop = NodeOutput::needs_review(CallReference {
            run_id: RunId::from("run"),
            node_id: NodeId::from("work"),
            occurrence: 1,
            call_number: 1,
            effect_key: "key".to_owned(),
        });
        // The node is not done: nothing it returned is applied.
        stop.with_continuation(json!("another"))
    });
    let run = RunId::from("run");
    let waiting = runtime.start(run.clone(), Channels::new()).await.unwrap();
    let stopped = runtime.resume(&run).await.unwrap();
    assert_eq!(stopped.status, GraphStatus::Suspended);
    assert_eq!(kept(&stopped), kept(&waiting));
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(read_back(&reads), [None, same(), same()]);
}

#[tokio::test]
async fn the_mutation_that_ends_the_node_drops_it() {
    // The gate that follows keeps the run open, so only the end of `work` can drop it.
    let on_error = json!({ "id": "e", "from": "work", "to": "review", "type": "error" });
    let edges = json!([edge("work", "review"), on_error]);
    let gated = graph("root", json!([node("work"), review()]), edges);
    let ends: [fn() -> NodeOutput; 4] = [
        NodeOutput::default,
        || NodeOutput::sleep("0"),
        || NodeOutput::wait_for_signal("paid"),
        || NodeOutput::failure("down"),
    ];
    for end in ends {
        let act = move |name: &str, entry, read: &Channels| match entry {
            2 => end(),
            _ => act_once(name, entry, read),
        };
        let runtime = runtime(std::slice::from_ref(&gated), &Reads::default(), act);
        let run = RunId::from("run");
        runtime.start(run.clone(), Channels::new()).await.unwrap();
        let state = runtime.resume(&run).await.unwrap();
        assert_eq!(state.status, GraphStatus::Suspended);
        let checkpoints = runtime.checkpoints(&run).into_iter();
        let held: Vec<bool> = checkpoints
            .map(|checkpoint| kept(&checkpoint.graph_state).is_some())
            .collect();
        // The start, the suspension, the resume, the end.
        assert_eq!(held[..4], [false, true, true, false], "{:?}", end());
    }
}

#[tokio::test]
async fn a_finished_run_keeps_none_at_any_depth() {
    let graphs = [mapped(), parent("item", "leaf"), single("leaf")];
    let runtime = runtime(&graphs, &Reads::default(), act_once);
    let run = RunId::from("run");
    runtime.start(run.clone(), items(2)).await.unwrap();
    // The host drops item 1 while it waits, and its state stays in the state of its parent.
    runtime.update_state(&run, items(1)).unwrap();
    let done = runtime.resume(&run).await.unwrap();

    assert_eq!(done.status, GraphStatus::Completed);
    let item = &done.channels[SUBGRAPH_STATES_KEY]["run:item:1"]["channels"];
    let leaf = &item[SUBGRAPH_STATES_KEY]["run:item:1:leaf"];
    assert_eq!(leaf["status"], "suspended");
    let text = serde_json::to_string(&done).unwrap();
    assert!(!text.contains(AGENT_RESUME_KEY), "{text}");
}

/// A host that asks for a stop right after one event, given as its [`line`].
#[derive(Default)]
struct Stop {
    after: Mutex<Option<String>>,
    asked: AtomicBool,
}

impl Stop {
    fn under(self: &Arc<Self>, runtime: GraphRuntime) -> GraphRuntime {
        let stop = Arc::clone(self);
        runtime.on_event(Box::new(move |event| {
            let mut after = stop.after.lock().unwrap();
            if after.as_ref() == Some(&line(event)) {
                *after = None;
                stop.asked.store(true, Ordering::SeqCst);
            }
        }));
        let stop = Arc::clone(self);
        runtime.with_cancel_check(Arc::new(move || stop.asked.load(Ordering::SeqCst)))
    }
}

#[tokio::test]
async fn a_cancelled_run_gives_it_back_when_it_is_resumed() {
    for (graphs, target) in placements() {
        for another_process in [false, true] {
            let case = format!("{target}, another process: {another_process}");
            let reads = Reads::default();
            let build = || runtime(&graphs, &reads, act_once);
            let stop = Arc::new(Stop::default());
            let first = stop.under(build());
            let run = RunId::from("run");
            first.start(run.clone(), items(1)).await.unwrap();

            // The stop comes after the resume and before the node.
            *stop.after.lock().unwrap() = Some(format!("run_resumed {target} work"));
            let cancelled = first.resume(&run).await.unwrap();
            assert_eq!(cancelled.status, GraphStatus::Cancelled, "{case}");
            assert_eq!(read_back(&reads), [None], "{case}");
            stop.asked.store(false, Ordering::SeqCst);

            let next = if another_process { build() } else { first };
            let done = resume_from(&next, &cancelled).await;
            assert_eq!(read_back(&reads), [None, same()], "{case}");
            assert_eq!(done.status, GraphStatus::Completed, "{case}");
        }
    }
}

#[tokio::test]
async fn an_item_that_waits_when_its_run_is_cancelled_reads_it_when_the_run_is_resumed() {
    let graphs = [mapped(), single("item")];
    for another_process in [false, true] {
        let reads = Reads::default();
        let build = || runtime(&graphs, &reads, act_once);
        let stop = Arc::new(Stop::default());
        let first = stop.under(build());
        // Item 1 is stopped before its node, once item 0 waits.
        *stop.after.lock().unwrap() = Some("run_suspended run:item:0 work wait".to_owned());
        let started = first.start(RunId::from("run"), items(2)).await;
        let cancelled = started.unwrap();
        assert_eq!(cancelled.status, GraphStatus::Cancelled);
        assert_eq!(read_back(&reads), [None]);
        stop.asked.store(false, Ordering::SeqCst);

        let next = if another_process { build() } else { first };
        let waiting = resume_from(&next, &cancelled).await;
        assert_eq!(read_back(&reads), [None, same(), None], "item 1 acts");
        let done = resume_from(&next, &waiting).await;
        assert_eq!(read_back(&reads), [None, same(), None, same()]);
        assert_eq!(done.status, GraphStatus::Completed);
    }
}

#[tokio::test]
async fn a_failed_run_gives_it_back_when_it_is_resumed() {
    let [root, nested, _] = placements();
    for (graphs, target) in [root, nested] {
        for another_process in [false, true] {
            let case = format!("{target}, another process: {another_process}");
            let reads = Reads::default();
            // `work` fails the first time it is resumed.
            let build = || {
                runtime(&graphs, &reads, |name, entry, read| match entry {
                    2 => NodeOutput::failure("down"),
                    _ => act_once(name, entry, read),
                })
            };
            let first = build();
            let run = RunId::from("run");
            first.start(run.clone(), Channels::new()).await.unwrap();
            // The failure of a child is an error of the call, not a state of its parent.
            let outcome = first.resume(&run).await;
            assert_eq!(outcome.is_ok(), target == "run", "{case}");
            let failed = first.checkpoints(&RunId::from(target)).pop().unwrap();
            assert_eq!(failed.graph_state.status, GraphStatus::Failed, "{case}");
            assert_eq!(read_back(&reads), [None, same()], "{case}");

            // The other process gets the last checkpoint of each run, so the failed one too.
            let last = first.checkpoints(&run).pop().unwrap().graph_state;
            let next = if another_process { build() } else { first };
            next.checkpointer().save(failed);
            let done = resume_from(&next, &last).await;
            assert_eq!(read_back(&reads), [None, same(), same()], "{case}");
            assert_eq!(done.status, GraphStatus::Completed, "{case}");
        }
    }
}

#[tokio::test]
async fn a_run_that_fails_right_after_the_node_gives_it_back_too() {
    let mut routed = graph("root", json!([node("work"), node("after")]), json!([]));
    routed["edges"] = json!([{ "id": "e", "from": "work", "to": "after", "type": "conditional",
                               "condition": "look" }]);
    let mut split = graph(
        "root",
        json!([node("work"), node("branch"), node("join")]),
        json!([]),
    );
    split["nodes"][0]["fanOut"] = json!({ "parallelTo": ["branch"], "joinAt": "join" });
    for graph in [routed, split] {
        let reads = Reads::default();
        let runtime = runtime(&[graph], &reads, |name, entry, read| match (name, entry) {
            ("look" | "branch", 1) => NodeOutput::failure("down"),
            _ => act_once(name, entry, read),
        });
        let run = RunId::from("run");
        runtime.start(run.clone(), Channels::new()).await.unwrap();
        let failed = runtime.resume(&run).await.unwrap();
        assert_eq!(failed.status, GraphStatus::Failed);
        assert_eq!(failed.current_node_id, NodeId::from("work"));
        let done = runtime.resume(&run).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(read_back(&reads), [None, same(), same()]);
    }
}

#[tokio::test]
async fn nothing_else_is_read_as_a_continuation() {
    let relayed = || {
        Channels::from([
            (RESUME_KEY.to_owned(), json!("relayed")),
            (AGENT_RESUME_KEY.to_owned(), json!({ "work": "relayed" })),
        ])
    };
    let declared = json!({ RESUME_KEY: { "type": "json", "reducer": "replace",
                                         "default": "relayed" } });
    for (mut graphs, target) in placements() {
        // `before` runs first in the root, and every graph declares a channel of that name.
        let first = graphs[0]["entryNodeId"].as_str().unwrap().to_owned();
        let root_nodes = graphs[0]["nodes"].as_array_mut().unwrap();
        root_nodes.push(node("before"));
        graphs[0]["edges"] = json!([edge("before", &first)]);
        graphs[0]["entryNodeId"] = json!("before");
        for graph in &mut graphs {
            graph["channels"] = declared.clone();
        }
        let reads = Reads::default();
        let runtime = runtime(&graphs, &reads, move |name, _, _| match name {
            "before" => NodeOutput {
                update: relayed(),
                ..NodeOutput::wait_for_signal(RESUME_KEY)
            },
            _ => NodeOutput::default(),
        });
        let run = RunId::from("run");
        let mut input = relayed();
        input.insert("items".to_owned(), json!([relayed()]));
        runtime.start(run.clone(), input).await.unwrap();
        // The host writes the channel, which runs `before` again, then sends the signal.
        let patch = Channels::from([(RESUME_KEY.to_owned(), json!("relayed"))]);
        runtime.update_state(&run, patch).unwrap();
        runtime.resume(&run).await.unwrap();
        let signalled = runtime.resume_with_signal(&run, RESUME_KEY, json!("relayed"));
        assert_eq!(signalled.await.unwrap().status, GraphStatus::Completed);

        let reads = reads.lock().unwrap();
        let readers: Vec<&str> = reads.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(readers, ["before", "before", "work"], "{target}");
        for (name, read) in reads.iter() {
            assert!(!read.contains_key(RESUME_KEY), "{target}, {name}: {read:?}");
        }
    }
}

#[tokio::test]
async fn data_a_node_relays_in_its_patch_is_at_most_its_own_continuation() {
    let edges = json!([edge("before", "work")]);
    let root = graph("root", json!([node("before"), node("work")]), edges);
    let relayed = Channels::from([(AGENT_RESUME_KEY.to_owned(), json!({ "work": "relayed" }))]);
    let reads = Reads::default();
    let runtime = runtime(&[root], &reads, move |name, entry, _| match (name, entry) {
        ("before", 1) => NodeOutput::interrupt("wait", relayed.clone()),
        _ => NodeOutput::default(),
    });
    let run = RunId::from("run");
    let waiting = runtime.start(run.clone(), Channels::new()).await.unwrap();
    let expected = json!({ "before": { "work": "relayed" } });
    assert_eq!(kept(&waiting), Some(&expected));
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(read_back(&reads), [None]);
}

#[tokio::test]
async fn a_node_that_returns_all_it_read_keeps_no_copy() {
    let returns: [fn(Channels) -> NodeOutput; 2] = [NodeOutput::update, |read| {
        NodeOutput::interrupt("again", read)
    }];
    for returned in returns {
        let reads = Reads::default();
        let act = move |name: &str, entry, read: &Channels| match entry {
            2 => returned(read.clone()),
            _ => act_once(name, entry, read),
        };
        let runtime = runtime(&[single("root")], &reads, act);
        let run = RunId::from("run");
        runtime.start(run.clone(), Channels::new()).await.unwrap();
        let state = runtime.resume(&run).await.unwrap();
        assert_eq!(read_back(&reads), [None, same()]);
        let asked = Channels::from([("asked".to_owned(), json!(true))]);
        assert_eq!(state.channels, asked, "{:?}", state.status);
    }
}

#[tokio::test]
async fn a_suspended_child_holding_an_agent_leaks_nothing_to_its_parent() {
    // Each item of `items`, then `after` if `look` holds. An item is given the child states its
    // parent keeps, under an ordinary name.
    let mut root = mapped();
    root["nodes"][0]["inputMapping"] = json!({ "states": SUBGRAPH_STATES_KEY });
    root["nodes"].as_array_mut().unwrap().push(node("after"));
    root["edges"] = json!([{ "id": "e", "from": "item", "to": "after", "type": "conditional",
                             "condition": "look" }]);
    let reads = Reads::default();
    let runtime = runtime(&[root, single("item")], &reads, act_once);
    let run = RunId::from("run");
    let waiting = runtime.start(run.clone(), items(2)).await.unwrap();
    let text = serde_json::to_string(&waiting).unwrap();
    assert!(text.contains(MARK), "the checkpoint has it: {text}");

    // Item 2 starts while items 0 and 1 wait, then the host drops it while it waits.
    runtime.update_state(&run, items(3)).unwrap();
    runtime.resume(&run).await.unwrap();
    runtime.update_state(&run, items(2)).unwrap();
    let done = runtime.resume(&run).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);

    let mut reads = reads.lock().unwrap();
    let readers: Vec<&str> = reads.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        readers,
        ["work", "work", "work", "work", "work", "look", "after"]
    );
    for (name, read) in reads.iter_mut() {
        if *name == "work" {
            read.remove(RESUME_KEY);
        }
        let text = serde_json::to_string(read).unwrap();
        assert!(!text.contains(MARK), "{name}: {text}");
    }
    // The mask of the events has its own test: `an_event_never_carries_a_continuation`.
    let text = serde_json::to_string(&done).unwrap();
    assert!(!text.contains(MARK), "{text}");
}

/// Each protected transition: the state it keeps and the [`line`] of its events.
#[derive(Default)]
struct Transitions(Mutex<Vec<(GraphState, Vec<String>)>>);

impl TransitionSink for Transitions {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture {
        let events = boundary.events.iter().map(line).collect();
        let state = boundary.checkpoint.graph_state.clone();
        self.0.lock().unwrap().push((state, events));
        Box::pin(ready(Ok(boundary)))
    }
}

#[tokio::test]
async fn a_protected_run_keeps_it_in_the_transition_that_suspends_it() {
    for mode in [TransitionMode::PerNode, TransitionMode::EntryAndOutcome] {
        let reads = Reads::default();
        let sink = Arc::new(Transitions::default());
        let run = RunId::from("run");
        let events = Arc::new(TransitionEvents::new(Box::new(|_| {})));
        let runtime = runtime(&[single("root")], &reads, act_once).with_transition_sink(
            run.clone(),
            mode,
            sink.clone(),
            events,
        );
        let waiting = runtime.start(run.clone(), Channels::new()).await.unwrap();
        assert_eq!(kept(&waiting), Some(&json!({ "work": continuation() })));
        let transitions = std::mem::take(&mut *sink.0.lock().unwrap());
        assert_eq!(transitions.len(), 2, "{mode:?}: the start, the suspension");
        let (state, events) = &transitions[1];
        assert_eq!(state, &waiting, "{mode:?}");
        assert_eq!(
            *events,
            ["node_started run work", "run_suspended run work wait"]
        );

        let done = runtime.resume(&run).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed, "{mode:?}");
        assert_eq!(read_back(&reads), [None, same()], "{mode:?}");
    }
}

#[tokio::test]
async fn a_change_request_starts_the_producer_without_the_one_it_has_used() {
    let gated = graph(
        "root",
        json!([node("work"), review()]),
        json!([edge("work", "review")]),
    );
    let reads = Reads::default();
    let runtime = runtime(&[gated], &reads, act_once);
    let run = RunId::from("run");
    runtime.start(run.clone(), Channels::new()).await.unwrap();
    let mut at_gate = runtime.resume(&run).await.unwrap();
    assert_eq!(at_gate.current_node_id, NodeId::from("review"));
    let filed = (APPROVAL_IDS_CHANNEL.to_owned(), json!(["approval-1"]));
    at_gate.channels.extend([filed]);
    runtime.checkpointer().save(Checkpoint {
        id: CheckpointId("filed".to_owned()),
        run_id: run.clone(),
        graph_state: at_gate,
        created_at: "0".to_owned(),
    });

    let revision = GateRevision {
        approval_id: "approval-1".to_owned(),
        change_round: 0,
        comment: "shorter".to_owned(),
    };
    let waiting = runtime.resume_for_changes(&run, revision).await.unwrap();
    assert_eq!(waiting.current_node_id, NodeId::from("work"));
    let revised = runtime.resume(&run).await.unwrap();
    assert_eq!(revised.current_node_id, NodeId::from("review"));
    assert_eq!(read_back(&reads), [None, same(), None, same()]);
    let reads = reads.lock().unwrap();
    let comments = reads
        .iter()
        .map(|(_, read)| read.contains_key("humanFeedback"));
    assert_eq!(comments.collect::<Vec<_>>(), [false, false, true, true]);
}

#[tokio::test]
async fn a_queued_input_is_read_beside_it() {
    let reads = Reads::default();
    let runtime = runtime(&[single("root")], &reads, act_once);
    let (run, work) = (RunId::from("run"), NodeId::from("work"));
    runtime.send(&run, &work, json!("a"));
    runtime.start(run.clone(), Channels::new()).await.unwrap();
    runtime.send(&run, &work, json!("b"));
    runtime.resume(&run).await.unwrap();
    assert_eq!(read_back(&reads), [None, same()]);
    let reads = reads.lock().unwrap();
    let inputs = reads.iter().map(|(_, read)| read["__injected"].clone());
    assert_eq!(inputs.collect::<Vec<_>>(), [json!("a"), json!("b")]);
}

#[tokio::test]
async fn a_fork_of_a_one_node_run_reads_it_and_leaves_the_run_as_it_was() {
    let reads = Reads::default();
    let runtime = runtime(&[single("root")], &reads, act_once);
    let run = RunId::from("run");
    let waiting = runtime.start(run.clone(), Channels::new()).await.unwrap();
    let suspension = runtime.checkpoints(&run).pop().unwrap();
    let fork = runtime.replay_from(&run, &suspension.id).await.unwrap();
    assert_eq!(fork.status, GraphStatus::Completed);
    assert_eq!(read_back(&reads), [None, same()]);
    let last = runtime.checkpoints(&run).pop().unwrap();
    assert_eq!(last.graph_state, waiting);
}
