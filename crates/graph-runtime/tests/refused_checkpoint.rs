//! What a run does when its host does not keep a checkpoint, because it refuses it or because it
//! never answers (ADR 0049 D1), through the public `GraphRuntime` API.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{pending, poll_fn, ready, Future};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use ailu_graph_core::{
    EdgeDefinition, EdgeId, EdgeType, GraphDefinition, GraphId, GraphState, GraphStatus,
    MapSubgraph, NodeDefinition, NodeId, NodeType, RunId,
};
use ailu_graph_runtime::{
    Checkpoint, CheckpointSink, Checkpointer, Clock, ConditionRegistry, FanOutLimits, GraphRuntime,
    InMemoryConditionRegistry, InMemoryNodeRegistry, NodeHandler, NodeOutput, NodeRegistry,
    RunEvent, RuntimeError,
};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The store answers that it cannot keep the checkpoint.
    Refuse,
    /// The store, or a step, never answers: the host drops the call.
    Hang,
}

/// Each fault, and how the call it strikes ends in a [`Host::trace`].
const FAULTS: [(Fault, &str); 2] = [(Fault::Refuse, "refused"), (Fault::Hang, "dropped")];

/// A host: its checkpoint store, its steps and its clock.
#[derive(Default)]
struct Host {
    /// Where it fails, once each: at a checkpoint (`<run> <node> <status>`, or `#<n>` for the one
    /// that follows `n` kept ones) or in a step (its line in `trace`).
    faults: Mutex<Vec<(String, Fault)>>,
    kept: Mutex<Vec<Checkpoint>>,
    /// Each run of a step and the end of each call to the runtime, in order. A step's line is
    /// `<run>/<node>@<version>`, what its effect key is made of, then the input queued for it.
    trace: Mutex<Vec<String>>,
    /// Each event and each kept checkpoint, in order.
    trail: Mutex<Vec<String>>,
    readings: AtomicU64,
}

impl Host {
    fn new(faults: &[(&str, Fault)]) -> Arc<Self> {
        let faults = faults
            .iter()
            .map(|(at, fault)| ((*at).to_owned(), *fault))
            .collect();
        Arc::new(Host {
            faults: Mutex::new(faults),
            ..Host::default()
        })
    }

    fn strike(&self, at: &str) -> Option<Fault> {
        let mut faults = self.faults.lock().unwrap();
        let index = faults.iter().position(|(place, _)| place == at)?;
        Some(faults.remove(index).1)
    }

    /// Note that a step runs. `again` marks one whose outcome the host already holds.
    fn runs(&self, id: &str, state: &GraphState) -> String {
        let mut line = format!("{}/{id}@{}", state.run_id.0, state.version);
        if let Some(input) = state.channels.get("__injected") {
            line += &format!("<{input}>");
        }
        let held =
            self.kept.lock().unwrap().iter().any(|kept| {
                kept.run_id == state.run_id && kept.graph_state.version > state.version
            });
        if held {
            line += " again";
        }
        self.trace.lock().unwrap().push(line.clone());
        line
    }

    fn trace(&self) -> Vec<String> {
        self.trace.lock().unwrap().clone()
    }

    /// The last checkpoint of the run itself, the only one a new process starts from.
    fn last(&self) -> Option<Checkpoint> {
        let kept = self.kept.lock().unwrap();
        kept.iter().rfind(|kept| kept.run_id.0 == "run").cloned()
    }
}

impl CheckpointSink for Host {
    fn keep(
        &self,
        checkpoint: Checkpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let mut kept = self.kept.lock().unwrap();
        let state = &checkpoint.graph_state;
        let place = format!(
            "{} {} {:?}",
            state.run_id.0, state.current_node_id.0, state.status
        );
        match self
            .strike(&place)
            .or_else(|| self.strike(&format!("#{}", kept.len())))
        {
            Some(Fault::Refuse) => Box::pin(ready(Err("store unavailable".to_owned()))),
            Some(Fault::Hang) => Box::pin(pending::<Result<(), String>>()),
            None => {
                self.trail.lock().unwrap().push(format!(
                    "{} kept {} {} {:?} v{}",
                    checkpoint.created_at,
                    checkpoint.id.0,
                    state.current_node_id.0,
                    state.status,
                    state.version
                ));
                kept.push(checkpoint);
                Box::pin(ready(Ok(())))
            }
        }
    }
}

/// Counts its readings, so each timestamp tells how many came before it.
impl Clock for Host {
    fn now_string(&self) -> String {
        self.readings.fetch_add(1, Ordering::Relaxed).to_string()
    }
}

/// Pending once, so that the other items of a map get their turn.
async fn turn() {
    let mut taken = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut taken, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// A step that notes it runs, waits a turn, and counts a pass where its graph counts them.
fn step(host: &Arc<Host>, id: &NodeId) -> NodeHandler {
    let (host, id) = (host.clone(), id.0.clone());
    Box::new(move |state| {
        let host = host.clone();
        let line = host.runs(&id, &state);
        Box::pin(async move {
            if host.strike(&line).is_some() {
                pending::<()>().await;
            }
            turn().await;
            let passes = state.channels.get("passes").and_then(Value::as_u64);
            NodeOutput::update(
                passes
                    .map(|passes| ("passes".to_owned(), json!(passes + 1)))
                    .into_iter()
                    .collect(),
            )
        })
    })
}

fn node(id: &str, node_type: NodeType) -> NodeDefinition {
    NodeDefinition {
        id: NodeId::from(id),
        node_type,
        label: id.to_owned(),
        producer: None,
        subgraph_id: None,
        input_mapping: None,
        output_mapping: None,
        fan_out: None,
        map_subgraph: None,
        retry_policy: None,
        metadata: None,
    }
}

fn action(id: &str) -> NodeDefinition {
    node(id, NodeType::Action)
}

fn gate(id: &str) -> NodeDefinition {
    node(id, NodeType::HumanGate)
}

/// Runs `graph` once, sharing no channel with it.
fn subgraph(id: &str, graph: &str) -> NodeDefinition {
    NodeDefinition {
        subgraph_id: Some(GraphId::from(graph)),
        input_mapping: Some(BTreeMap::new()),
        output_mapping: Some(BTreeMap::new()),
        ..node(id, NodeType::Subgraph)
    }
}

/// Runs `graph` once per element of `items`, and joins their names in `results`.
fn each_item(id: &str, graph: &str) -> NodeDefinition {
    NodeDefinition {
        output_mapping: Some(BTreeMap::from([("name".to_owned(), "name".to_owned())])),
        map_subgraph: Some(MapSubgraph {
            over_channel: "items".to_owned(),
            join_at: "results".to_owned(),
        }),
        ..subgraph(id, graph)
    }
}

fn edge(from: &str, to: &str, condition: Option<&str>) -> EdgeDefinition {
    EdgeDefinition {
        id: EdgeId::from(format!("{from}-{to}")),
        from: NodeId::from(from),
        to: NodeId::from(to),
        edge_type: match condition {
            Some(_) => EdgeType::Conditional,
            None => EdgeType::Default,
        },
        condition: condition.map(str::to_owned),
    }
}

/// The nodes one after the other.
fn chain(id: &str, nodes: Vec<NodeDefinition>) -> GraphDefinition {
    GraphDefinition {
        id: GraphId::from(id),
        version: "1.0.0".to_owned(),
        name: id.to_owned(),
        recursion_limit: None,
        channels: BTreeMap::new(),
        edges: nodes
            .windows(2)
            .map(|pair| edge(&pair[0].id.0, &pair[1].id.0, None))
            .collect(),
        entry_node_id: nodes[0].id.clone(),
        nodes,
        metadata: None,
    }
}

/// `work`, a gate, then `send`.
fn gated(id: &str) -> GraphDefinition {
    chain(id, vec![action("work"), gate("check"), action("send")])
}

fn gated_items() -> [GraphDefinition; 2] {
    [
        chain("main", vec![each_item("each", "item"), action("after")]),
        gated("item"),
    ]
}

fn plain_items() -> [GraphDefinition; 2] {
    [
        chain("main", vec![each_item("each", "item"), action("after")]),
        chain("item", vec![action("work"), action("send")]),
    ]
}

fn two_items() -> Value {
    json!({ "items": [{ "name": "a" }, { "name": "b" }] })
}

/// A runtime over the first graph, whose subgraphs are the others.
fn engine(host: &Arc<Host>, graphs: &[GraphDefinition]) -> GraphRuntime {
    let mut nodes = InMemoryNodeRegistry::new();
    for node in graphs.iter().flat_map(|graph| &graph.nodes) {
        if node.node_type == NodeType::Action {
            nodes.register(node.id.clone(), step(host, &node.id));
        }
    }
    let mut conditions = InMemoryConditionRegistry::new();
    conditions.register(
        "again".to_owned(),
        Box::new(|state| state.channels["passes"].as_u64() < Some(2)),
    );
    let runtime = GraphRuntime::new(graphs[0].clone(), nodes, conditions)
        .with_subgraphs(graphs[1..].to_vec())
        .with_clock(host.clone())
        .with_checkpoint_sink(host.clone());
    let host = host.clone();
    runtime.on_event(Box::new(move |event: &RunEvent| {
        let event = json!(event);
        let field = |name: &str| event[name].as_str().unwrap_or_default().to_owned();
        let line = ["timestamp", "type", "runId", "nodeId"]
            .map(field)
            .join(" ");
        host.trail.lock().unwrap().push(line.trim_end().to_owned());
    }));
    runtime
}

/// Poll one call to its end. `None`: it hangs, since everything else here answers within a turn.
fn drive(
    call: impl Future<Output = Result<GraphState, RuntimeError>>,
) -> Option<Result<GraphState, RuntimeError>> {
    let mut call = pin!(call);
    let mut cx = Context::from_waker(Waker::noop());
    (0..1000).find_map(|_| match call.as_mut().poll(&mut cx) {
        Poll::Ready(end) => Some(end),
        Poll::Pending => None,
    })
}

/// One call of the host: `start` until the run exists, then `resume`, which also approves the gates
/// the call before returned waiting. Tells whether the run goes on.
fn call(host: &Host, runtime: &GraphRuntime, data: &Value) -> bool {
    let run = RunId::from("run");
    let end = if runtime.checkpoints(&run).is_empty() {
        drive(runtime.start(run, serde_json::from_value(data.clone()).unwrap()))
    } else {
        drive(runtime.resume(&run))
    };
    let (line, goes_on) = match end {
        None => ("dropped".to_owned(), true),
        Some(Err(RuntimeError::CheckpointSaveFailed(..))) => ("refused".to_owned(), true),
        Some(Err(error)) => (error.to_string(), false),
        Some(Ok(state)) => (
            format!("{:?}", state.status),
            state.status == GraphStatus::Suspended,
        ),
    };
    host.trace.lock().unwrap().push(line);
    goes_on
}

/// Call the same runtime until the run ends.
fn finish(host: &Host, runtime: &GraphRuntime, data: &Value) -> Vec<String> {
    for _ in 0..9 {
        if !call(host, runtime, data) {
            break;
        }
    }
    host.trace()
}

/// Call a new process each time, as the other SDKs do, until the run ends.
fn finish_elsewhere(host: &Arc<Host>, graphs: &[GraphDefinition], data: &Value) -> Vec<String> {
    for _ in 0..9 {
        let runtime = engine(host, graphs);
        if let Some(last) = host.last() {
            runtime.checkpointer().save(last);
        }
        if !call(host, &runtime, data) {
            break;
        }
    }
    host.trace()
}

fn trace(graphs: &[GraphDefinition], faults: &[(&str, Fault)], data: Value) -> Vec<String> {
    let host = Host::new(faults);
    finish(&host, &engine(&host, graphs), &data)
}

#[test]
fn the_runtime_remembers_what_the_host_kept_and_nothing_else() {
    for at in ["#0", "#1", "#2"] {
        for (fault, _) in FAULTS {
            let host = Host::new(&[(at, fault)]);
            let graphs = [chain("main", vec![action("first"), action("last")])];
            let runtime = engine(&host, &graphs);
            call(&host, &runtime, &json!({}));
            assert_eq!(
                runtime.checkpoints(&RunId::from("run")),
                *host.kept.lock().unwrap(),
                "{fault:?} {at}"
            );
        }
    }
}

fn gate_lost(fault: Fault) -> Vec<String> {
    let nodes = vec![action("draft"), gate("review"), action("publish")];
    trace(
        &[chain("main", nodes)],
        &[("run review Suspended", fault)],
        json!({}),
    )
}

#[test]
fn a_gate_whose_checkpoint_is_refused_is_asked_again() {
    assert_eq!(
        gate_lost(Fault::Refuse),
        [
            "run/draft@0",
            "refused",
            "Suspended",
            "run/publish@1",
            "Completed"
        ]
    );
}

#[test]
fn a_gate_whose_checkpoint_never_gets_an_answer_is_asked_again() {
    assert_eq!(
        gate_lost(Fault::Hang),
        [
            "run/draft@0",
            "dropped",
            "Suspended",
            "run/publish@1",
            "Completed"
        ]
    );
}

#[test]
fn a_gate_refused_in_a_map_item_is_asked_again() {
    // The host drops the call while item 1 still works.
    let faults = [
        ("run:each:0 check Suspended", Fault::Refuse),
        ("run:each:1/work@0", Fault::Hang),
    ];
    assert_eq!(
        trace(&gated_items(), &faults, two_items()),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "dropped",
            "run:each:1/work@0",
            "Suspended",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "run/after@2",
            "Completed"
        ]
    );
}

#[test]
fn a_gate_kept_in_a_map_item_stays_shut_until_the_run_returns_waiting() {
    // Item 0 waits at its gate and the host holds that. The call stops before it says so.
    assert_eq!(
        trace(
            &gated_items(),
            &[("run:each:1/work@0", Fault::Hang)],
            two_items()
        ),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "dropped",
            "run:each:1/work@0",
            "Suspended",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "run/after@2",
            "Completed"
        ]
    );
    assert_eq!(
        trace(
            &gated_items(),
            &[("run:each:1 check Suspended", Fault::Refuse)],
            two_items()
        ),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "refused",
            "Suspended",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "run/after@2",
            "Completed"
        ]
    );
}

#[test]
fn a_gate_kept_in_a_subgraph_stays_shut_until_the_run_returns_waiting() {
    let graphs = [
        chain("main", vec![subgraph("sub", "child"), action("after")]),
        gated("child"),
    ];
    for (fault, end) in FAULTS {
        assert_eq!(
            trace(&graphs, &[("run sub Suspended", fault)], json!({})),
            [
                "run:sub/work@0",
                end,
                "Suspended",
                "run:sub/send@1",
                "run/after@2",
                "Completed"
            ]
        );
    }
}

#[test]
fn a_checkpoint_refused_in_a_map_item_stops_the_run() {
    let host = Host::new(&[("run:each:0 send Running", Fault::Refuse)]);
    let runtime = engine(&host, &plain_items());
    assert_eq!(
        finish(&host, &runtime, &two_items()),
        [
            "run:each:0/work@0",
            // It had started: it ends, its checkpoint is kept, and nothing starts after it.
            "run:each:1/work@0",
            "refused",
            "run:each:0/work@0",
            "run:each:1/send@1",
            "run:each:0/send@1",
            "run/after@1",
            "Completed"
        ]
    );
    assert_eq!(
        host.last().unwrap().graph_state.channels["results"],
        json!([{ "name": "a" }, { "name": "b" }])
    );
}

#[test]
fn a_checkpoint_refused_in_a_map_inside_a_map_stops_the_run() {
    let graphs = [
        chain("main", vec![each_item("outer", "middle"), action("after")]),
        chain("middle", vec![each_item("inner", "leaf")]),
        chain("leaf", vec![action("work")]),
    ];
    assert_eq!(
        trace(
            &graphs,
            &[("run:outer:0:inner:1 work Completed", Fault::Refuse)],
            json!({ "items": [two_items()] })
        ),
        [
            "run:outer:0:inner:0/work@0",
            "run:outer:0:inner:1/work@0",
            "refused",
            "run:outer:0:inner:1/work@0",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn an_item_still_queued_when_a_checkpoint_is_refused_does_not_start() {
    let host = Host::new(&[("run:each:0 send Running", Fault::Refuse)]);
    let one_at_a_time = FanOutLimits::new(2, 1, 2).unwrap();
    let runtime = engine(&host, &plain_items()).with_fan_out_limits(one_at_a_time);
    assert_eq!(
        finish(&host, &runtime, &two_items()),
        [
            "run:each:0/work@0",
            "refused",
            "run:each:0/work@0",
            "run:each:0/send@1",
            "run:each:1/work@0",
            "run:each:1/send@1",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn the_last_step_of_a_run_runs_again_under_the_same_key() {
    let graphs = [chain("main", vec![action("first"), action("last")])];
    for (fault, end) in FAULTS {
        assert_eq!(
            trace(&graphs, &[("run last Completed", fault)], json!({})),
            ["run/first@0", "run/last@1", end, "run/last@1", "Completed"]
        );
    }
}

#[test]
fn an_item_that_finished_does_not_run_again_on_the_same_runtime() {
    assert_eq!(
        trace(
            &plain_items(),
            &[("run:each:1/work@0", Fault::Hang)],
            two_items()
        ),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "dropped",
            "run:each:1/work@0",
            "run:each:1/send@1",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn an_item_that_finished_runs_again_under_the_same_keys_in_another_process() {
    let host = Host::new(&[("run:each:1 send Completed", Fault::Refuse)]);
    assert_eq!(
        finish_elsewhere(&host, &plain_items(), &two_items()),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "refused",
            "run:each:0/work@0 again",
            "run:each:1/work@0 again",
            "run:each:0/send@1 again",
            "run:each:1/send@1",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn an_item_that_finished_is_not_paired_with_the_item_that_replaced_it() {
    let host = Host::new(&[("run:each:1/work@0", Fault::Hang)]);
    let runtime = engine(&host, &plain_items());
    assert!(call(&host, &runtime, &two_items()));
    let items = json!([{ "name": "c" }, { "name": "b" }]);
    runtime
        .update_state(
            &RunId::from("run"),
            BTreeMap::from([("items".to_owned(), items)]),
        )
        .unwrap();
    assert_eq!(
        finish(&host, &runtime, &two_items()).last().unwrap(),
        "Failed"
    );
}

#[test]
fn a_step_that_runs_again_reads_the_same_queued_input() {
    let host = Host::new(&[("run/work@0<\"one\">", Fault::Hang)]);
    let graphs = [chain("main", vec![action("work"), action("after")])];
    let runtime = engine(&host, &graphs);
    for input in ["one", "two"] {
        runtime.send(&RunId::from("run"), &NodeId::from("work"), json!(input));
    }
    assert_eq!(
        finish(&host, &runtime, &json!({})),
        [
            "run/work@0<\"one\">",
            "dropped",
            "run/work@0<\"one\">",
            "run/after@1",
            "Completed"
        ]
    );
}

/// A map of gated items, a gated subgraph and `tally`, which goes round again until `passes` is 2.
/// Another process would not find the first round's subgraph runs, so there it is one round only.
fn tour(faults: &[(&str, Fault)], elsewhere: bool) -> Arc<Host> {
    let nodes = vec![
        each_item("each", "item"),
        subgraph("sub", "child"),
        action("tally"),
        action("done"),
    ];
    let mut main = chain("main", nodes);
    main.edges.insert(0, edge("tally", "each", Some("again")));
    let graphs = [main, gated("item"), gated("child")];
    let mut data = two_items();
    data["passes"] = json!(u8::from(elsewhere));

    let host = Host::new(faults);
    if elsewhere {
        finish_elsewhere(&host, &graphs, &data);
    } else {
        let runtime = engine(&host, &graphs);
        for input in ["one", "two"] {
            runtime.send(&RunId::from("run"), &NodeId::from("tally"), json!(input));
        }
        finish(&host, &runtime, &data);
    }
    host
}

#[test]
fn a_run_stopped_at_any_checkpoint_takes_the_same_steps_to_the_same_end() {
    let mut wrong = Vec::new();
    for elsewhere in [false, true] {
        // Every step with the number of decisions taken before it, and the state the run ends in.
        let outcome = |host: &Host| {
            let mut decisions = 0;
            let mut steps = BTreeSet::new();
            for line in host.trace() {
                if line == "Suspended" {
                    decisions += 1;
                } else if line.contains('@') {
                    // Another process runs the finished items again: the price of a crash.
                    let line = if elsewhere {
                        line.replace(" again", "")
                    } else {
                        line
                    };
                    steps.insert((decisions, line));
                }
            }
            let end = host.last().unwrap().graph_state;
            (steps, format!("{:?} {:?}", end.status, end.channels))
        };
        let whole = tour(&[], elsewhere);
        let expected = outcome(&whole);
        let checkpoints = whole.kept.lock().unwrap().len();
        for at in 0..checkpoints {
            let at = format!("#{at}");
            for (fault, _) in FAULTS {
                let got = outcome(&tour(&[(at.as_str(), fault)], elsewhere));
                if got != expected {
                    let steps: Vec<_> = got.0.symmetric_difference(&expected.0).collect();
                    wrong.push(format!(
                        "{fault:?} {at}, elsewhere: {elsewhere}: {steps:?}, {}",
                        got.1
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_host_that_keeps_every_checkpoint_sees_the_run_of_3_0_1() {
    let trail = tour(&[], false).trail.lock().unwrap().join("\n") + "\n";
    assert_eq!(trail, include_str!("refused_checkpoint.golden.txt"));
}
