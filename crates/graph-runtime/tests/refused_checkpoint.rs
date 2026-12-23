//! What a run does when its host refuses a checkpoint (ADR 0049 D1), through the public
//! `GraphRuntime` API.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{pending, poll_fn, ready, Future};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use ailu_graph_core::{
    EdgeDefinition, EdgeId, EdgeType, GraphDefinition, GraphId, GraphState, MapSubgraph,
    NodeDefinition, NodeId, NodeType, RunId,
};
use ailu_graph_runtime::{
    Checkpoint, CheckpointSink, Checkpointer, Clock, ConditionRegistry, FanOutLimits, GraphRuntime,
    InMemoryConditionRegistry, InMemoryNodeRegistry, NodeHandler, NodeOutput, NodeRegistry,
    RunEvent, RuntimeError, SUBGRAPH_STATES_KEY, SUSPEND_META_KEY,
};
use serde_json::{json, Value};

/// The run most tests are about.
const RUN: &str = "run";
/// How a call on it ends once the runtime has forgotten it.
const UNKNOWN: &str = "no checkpoint found for run 'run'";

/// What the host sees, in order.
#[derive(Clone)]
enum Seen {
    Event(RunEvent),
    Kept(Checkpoint),
    Refused,
    /// A step starts: `<run>/<node>@<version>`, what its effect key is made of, then the input
    /// sent to it.
    Step(String),
    /// A call ends: the status of its run, `refused` or another error.
    End(String),
}

/// A host: its checkpoint store, its steps and its clock.
#[derive(Default)]
struct Host {
    /// Where it fails, once each: at a checkpoint, which it refuses (`<run> <node> <status>`, or
    /// `#<n>` for the one that follows `n` kept ones), or in a step, which then never ends.
    faults: Mutex<Vec<String>>,
    seen: Mutex<Vec<Seen>>,
    readings: AtomicU64,
}

impl Host {
    fn new(faults: &[&str]) -> Arc<Self> {
        Arc::new(Host {
            faults: Mutex::new(faults.iter().map(|at| (*at).to_owned()).collect()),
            ..Host::default()
        })
    }

    fn fails(&self, at: &str) -> bool {
        let mut faults = self.faults.lock().unwrap();
        let index = faults.iter().position(|fault| fault == at);
        index.map(|index| faults.remove(index)).is_some()
    }

    fn sees(&self, seen: Seen) {
        self.seen.lock().unwrap().push(seen);
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self, which: fn(&&Seen) -> bool) -> usize {
        self.seen.lock().unwrap().iter().filter(which).count()
    }

    /// How many checkpoints it holds.
    fn kept(&self) -> usize {
        self.count(|seen| matches!(seen, Seen::Kept(_)))
    }

    /// How many checkpoints it refused.
    fn refused(&self) -> usize {
        self.count(|seen| matches!(seen, Seen::Refused))
    }

    /// The last checkpoint of the run itself, the one the host goes on from.
    fn last(&self) -> Option<Checkpoint> {
        let seen = self.seen.lock().unwrap();
        seen.iter().rev().find_map(|seen| match seen {
            Seen::Kept(kept) if kept.run_id.0 == RUN => Some(kept.clone()),
            _ => None,
        })
    }

    /// The steps it ran and how each call to the runtime ended.
    fn trace(&self) -> Vec<String> {
        let line = |seen: Seen| match seen {
            Seen::Step(line) | Seen::End(line) => Some(line),
            _ => None,
        };
        self.seen().into_iter().filter_map(line).collect()
    }
}

impl CheckpointSink for Host {
    fn keep(
        &self,
        checkpoint: Checkpoint,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let state = &checkpoint.graph_state;
        let place = format!(
            "{} {} {:?}",
            state.run_id, state.current_node_id, state.status
        );
        let answer = if self.fails(&place) || self.fails(&format!("#{}", self.kept())) {
            self.sees(Seen::Refused);
            Err("store unavailable".to_owned())
        } else {
            self.sees(Seen::Kept(checkpoint));
            Ok(())
        };
        Box::pin(ready(answer))
    }
}

/// Counts its readings, so each timestamp tells how many came before it.
impl Clock for Host {
    fn now_string(&self) -> String {
        self.readings.fetch_add(1, Ordering::Relaxed).to_string()
    }
}

/// Pending `turns` times, so that the other items of a map get theirs.
async fn wait(mut turns: u64) {
    poll_fn(|cx| {
        if turns == 0 {
            return Poll::Ready(());
        }
        turns -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// A step that takes the `turns` its run says, one by default, and counts a pass where its graph
/// counts them. The one named `wait` then waits for the signal `go`.
fn step(host: &Arc<Host>, id: &NodeId) -> NodeHandler {
    let (host, id) = (host.clone(), id.clone());
    Box::new(move |state| {
        let host = host.clone();
        let mut line = format!("{}/{id}@{}", state.run_id, state.version);
        if let Some(input) = state.channels.get("__injected") {
            line += &format!("<{input}>");
        }
        host.sees(Seen::Step(line.clone()));
        let waits = id.as_str() == "wait";
        Box::pin(async move {
            if host.fails(&line) {
                pending::<()>().await;
            }
            let number = |channel: &str| state.channels.get(channel).and_then(Value::as_u64);
            wait(number("turns").unwrap_or(1)).await;
            if waits {
                return NodeOutput::wait_for_signal("go");
            }
            let passes = number("passes").map(|passes| ("passes".to_owned(), json!(passes + 1)));
            NodeOutput::update(passes.into_iter().collect())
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

/// `first`, then a step.
fn main_graph(first: NodeDefinition) -> GraphDefinition {
    chain("main", vec![first, action("after")])
}

/// `first`, a gate, then `tally`, which goes round to `first` again until `passes` is 2.
fn looping(first: NodeDefinition) -> GraphDefinition {
    let back = edge("tally", &first.id.0, Some("again"));
    let nodes = vec![first, gate("check"), action("tally"), action("done")];
    let mut main = chain("main", nodes);
    main.edges.insert(0, back);
    main
}

fn plain(id: &str) -> GraphDefinition {
    chain(id, vec![action("work"), action("send")])
}

/// `work`, a gate, then `send`.
fn gated(id: &str) -> GraphDefinition {
    chain(id, vec![action("work"), gate("check"), action("send")])
}

fn two_items() -> Value {
    json!({ "items": [{ "name": "a" }, { "name": "b" }] })
}

/// A run: its graph then its subgraphs, its first channels, the inputs sent to its step `tally`,
/// how many items a map runs at a time, and whether a fork of it goes first or its host comes late
/// (see [`Case::begin`]).
struct Case {
    graphs: Vec<GraphDefinition>,
    channels: Value,
    inputs: &'static [&'static str],
    at_a_time: usize,
    forked: bool,
    late: bool,
}

impl Case {
    fn new(graphs: Vec<GraphDefinition>, channels: Value) -> Self {
        Case {
            graphs,
            channels,
            inputs: &[],
            at_a_time: 8,
            forked: false,
            late: false,
        }
    }

    /// A gated subgraph, which a fork of the run ends first.
    fn forked() -> Self {
        let graphs = vec![main_graph(subgraph("sub", "child")), gated("child")];
        Case {
            forked: true,
            ..Case::new(graphs, two_items())
        }
    }

    /// The same in each item of a map: the run names these children in the snapshots of its items
    /// only.
    fn forked_items() -> Self {
        let graphs = vec![
            main_graph(each_item("each", "middle")),
            chain("middle", vec![subgraph("deep", "child")]),
            gated("child"),
        ];
        Case {
            graphs,
            ..Case::forked()
        }
    }

    /// A subgraph that has ended when the run waits at its own gate, and that the run then enters
    /// again: only the list of its children names it.
    fn forked_loop() -> Self {
        Case {
            graphs: vec![looping(subgraph("sub", "child")), plain("child")],
            channels: json!({ "passes": 0 }),
            ..Case::forked()
        }
    }

    /// A map whose items have ended before the host comes, and that the run then enters again:
    /// the run names none of them.
    fn late_host() -> Self {
        let mut channels = two_items();
        channels["passes"] = json!(0);
        let graphs = vec![looping(each_item("each", "item")), plain("item")];
        Case {
            late: true,
            ..Case::new(graphs, channels)
        }
    }

    /// A map of gated items, a gated subgraph and `tally`, which goes round again until `passes`
    /// is 2.
    fn tour() -> Self {
        let nodes = vec![
            each_item("each", "item"),
            subgraph("sub", "child"),
            action("tally"),
            action("done"),
        ];
        let mut main = chain("main", nodes);
        main.edges.insert(0, edge("tally", "each", Some("again")));
        let mut channels = two_items();
        channels["passes"] = json!(0);
        Case {
            inputs: &["one", "two"],
            ..Case::new(vec![main, gated("item"), gated("child")], channels)
        }
    }

    /// A map whose items each run a map and a subgraph, all gated, then a wait for a signal.
    fn nested() -> Self {
        let middle = vec![each_item("inner", "item"), subgraph("deep", "item")];
        let nodes = vec![
            each_item("outer", "middle"),
            action("wait"),
            action("after"),
        ];
        Case::new(
            vec![chain("main", nodes), chain("middle", middle), gated("item")],
            json!({ "items": [two_items(), two_items()] }),
        )
    }

    fn engine(&self, host: &Arc<Host>) -> GraphRuntime {
        self.unkept(host).with_checkpoint_sink(host.clone())
    }

    /// A runtime whose checkpoints no host keeps yet.
    fn unkept(&self, host: &Arc<Host>) -> GraphRuntime {
        let mut nodes = InMemoryNodeRegistry::new();
        for node in self.graphs.iter().flat_map(|graph| &graph.nodes) {
            if node.node_type == NodeType::Action {
                nodes.register(node.id.clone(), step(host, &node.id));
            }
        }
        let mut conditions = InMemoryConditionRegistry::new();
        conditions.register(
            "again".to_owned(),
            Box::new(|state| state.channels["passes"].as_u64() < Some(2)),
        );
        let runtime = GraphRuntime::new(self.graphs[0].clone(), nodes, conditions)
            .with_subgraphs(self.graphs[1..].to_vec())
            .with_fan_out_limits(FanOutLimits::new(128, self.at_a_time, 512).unwrap())
            .with_clock(host.clone());
        let host = host.clone();
        runtime.on_event(Box::new(move |event: &RunEvent| {
            host.sees(Seen::Event(event.clone()));
        }));
        runtime
    }

    fn first_channels(&self) -> BTreeMap<String, Value> {
        serde_json::from_value(self.channels.clone()).unwrap()
    }

    /// The runtime that goes on with the run. When `forked`, the run waits already and this runtime
    /// is new: it is given the run back, and a fork of the run goes to its end first. When the host
    /// is `late`, this runtime has made the first call without it: it keeps the run as it stands.
    fn begin(&self, host: &Arc<Host>) -> GraphRuntime {
        let run = RunId::from(RUN);
        if self.late {
            let runtime = self.unkept(host);
            ended(host, runtime.start(run.clone(), self.first_channels()));
            host.sees(Seen::Kept(runtime.checkpointer().load(&run).unwrap()));
            return runtime.with_checkpoint_sink(host.clone());
        }
        let runtime = self.engine(host);
        if self.forked {
            ended(
                host,
                self.engine(host).start(run.clone(), self.first_channels()),
            );
            let waiting = host.last().unwrap();
            runtime.checkpointer().save(waiting.clone());
            let mut end = ended(host, runtime.replay_from(&run, &waiting.id));
            while end == "Suspended" {
                end = ended(host, runtime.resume(&RunId::from("run:fork:0")));
            }
        }
        runtime
    }

    /// Give `runtime` what the host holds of the run, then call it until the run ends or a
    /// checkpoint is refused. Each call decides what the one before returned waiting for.
    fn go(&self, host: &Host, runtime: &GraphRuntime) -> String {
        let last = host.last();
        let passes = last
            .as_ref()
            .and_then(|last| last.graph_state.channels.get("passes")?.as_u64());
        // Each kept pass read one input.
        for input in self.inputs.iter().skip(passes.unwrap_or(0) as usize) {
            runtime.send(&RunId::from(RUN), &NodeId::from("tally"), json!(input));
        }
        if let Some(last) = last {
            runtime.checkpointer().save(last);
        }
        let run = RunId::from(RUN);
        for _ in 0..9 {
            let end = match host.last() {
                None => ended(host, runtime.start(run.clone(), self.first_channels())),
                Some(last) if last.graph_state.channels.contains_key(SUSPEND_META_KEY) => {
                    ended(host, runtime.resume_with_signal(&run, "go", json!("now")))
                }
                Some(_) => ended(host, runtime.resume(&run)),
            };
            if end != "Suspended" {
                return end;
            }
        }
        "still waiting".to_owned()
    }
}

/// Whether a call has asked for another poll.
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Poll one call each time it is woken, as an executor does. `Err`: it hangs, or it is still
/// pending after the poll in which the host refused a checkpoint.
fn drive<T>(host: &Host, call: impl Future<Output = T>) -> Result<T, &'static str> {
    let refused = host.refused();
    let woken = Arc::new(Woken(AtomicBool::new(true)));
    let waker = Waker::from(woken.clone());
    let mut call = pin!(call);
    while woken.0.swap(false, Ordering::Relaxed) {
        match call.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(end) => return Ok(end),
            Poll::Pending if host.refused() > refused => return Err("goes on after a refusal"),
            Poll::Pending => {}
        }
    }
    Err("never ends")
}

/// How one call ends, and all that the host still sees of it once it has refused a checkpoint.
fn ended(host: &Host, call: impl Future<Output = Result<GraphState, RuntimeError>>) -> String {
    let before = host.seen().len();
    let mut end = match drive(host, call) {
        Err(how) => how.to_owned(),
        Ok(Err(RuntimeError::CheckpointSaveFailed(..))) => "refused".to_owned(),
        Ok(Err(error)) => error.to_string(),
        Ok(Ok(state)) => format!("{:?}", state.status),
    };
    let after: Vec<Value> = host
        .seen()
        .into_iter()
        .skip(before)
        .skip_while(|seen| !matches!(seen, Seen::Refused))
        .skip(1)
        .map(unnumbered)
        .collect();
    if !after.is_empty() {
        end += &format!(", then {}", json!(after));
    }
    host.sees(Seen::End(end.clone()));
    end
}

/// What the host saw, without the id of each checkpoint: it ends with a number that a new runtime
/// counts from zero.
fn unnumbered(seen: Seen) -> Value {
    fn clear(state: &mut Value) {
        state["checkpointId"] = Value::Null;
        if let Some(Value::Object(held)) = state["channels"].get_mut(SUBGRAPH_STATES_KEY) {
            held.values_mut().for_each(clear);
        }
    }
    match seen {
        Seen::Event(event) => json!(event),
        Seen::Kept(kept) => {
            let mut state = json!(kept.graph_state);
            clear(&mut state);
            json!([kept.created_at, state])
        }
        Seen::Refused => json!("a refusal"),
        Seen::Step(line) | Seen::End(line) => json!(line),
    }
}

/// The steps of a run and the ends of its calls. The host refuses the checkpoint `at`, calls the
/// runtime again as it is, then gives it the last checkpoint kept.
fn trace(graphs: Vec<GraphDefinition>, at: &str) -> Vec<String> {
    trace_of(Case::new(graphs, two_items()), at)
}

fn trace_of(case: Case, at: &str) -> Vec<String> {
    let host = Host::new(&[at]);
    let runtime = case.begin(&host);
    case.go(&host, &runtime);
    ended(&host, runtime.resume(&RunId::from(RUN)));
    case.go(&host, &runtime);
    host.trace()
}

#[test]
fn a_gate_whose_checkpoint_is_refused_is_asked_again() {
    let nodes = vec![action("draft"), gate("review"), action("publish")];
    assert_eq!(
        trace(vec![chain("main", nodes)], "run review Suspended"),
        [
            "run/draft@0",
            "refused",
            UNKNOWN,
            "Suspended",
            "run/publish@1",
            "Completed"
        ]
    );
}

#[test]
fn the_gates_of_map_items_are_asked_again_when_the_wait_of_their_run_is_refused() {
    let graphs = vec![main_graph(each_item("each", "item")), gated("item")];
    assert_eq!(
        trace(graphs, "run each Suspended"),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "refused",
            UNKNOWN,
            "run:each:0/work@0",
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
fn a_checkpoint_refused_in_a_map_item_stops_the_run() {
    let graphs = vec![main_graph(each_item("each", "item")), plain("item")];
    assert_eq!(
        trace(graphs, "run:each:0 send Running"),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "refused",
            UNKNOWN,
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn a_refused_item_ends_the_call_though_an_earlier_one_never_ends() {
    let graphs = vec![main_graph(each_item("each", "item")), plain("item")];
    let case = Case::new(graphs, two_items());
    let host = Host::new(&["run:each:0/work@0", "run:each:1 send Running"]);
    assert_eq!(case.go(&host, &case.engine(&host)), "refused");
}

#[test]
fn the_last_step_of_a_run_runs_again_under_the_same_key() {
    let nodes = vec![action("first"), action("last")];
    assert_eq!(
        trace(vec![chain("main", nodes)], "run last Completed"),
        [
            "run/first@0",
            "run/last@1",
            "refused",
            UNKNOWN,
            "run/last@1",
            "Completed"
        ]
    );
}

#[test]
fn a_finished_item_runs_again_under_the_same_keys() {
    let graphs = vec![main_graph(each_item("each", "item")), plain("item")];
    assert_eq!(
        trace(graphs, "run after Running"),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "refused",
            UNKNOWN,
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "run/after@1",
            "Completed"
        ]
    );
}

#[test]
fn a_child_of_an_earlier_call_counts_its_steps_from_zero_again() {
    // The child may take one step on each runtime, and its gate took it in the first call.
    let mut child = chain("child", vec![gate("check"), action("send")]);
    child.recursion_limit = Some(1);
    // The first checkpoint of the second call.
    assert_eq!(
        trace(vec![main_graph(subgraph("sub", "child")), child], "#4"),
        [
            "Suspended",
            "refused",
            UNKNOWN,
            "run:sub/send@0",
            "run/after@2",
            "Completed"
        ]
    );
}

#[test]
fn a_run_that_shares_a_child_with_the_refused_one_is_forgotten_too() {
    let graphs = vec![main_graph(subgraph("sub", "child")), gated("child")];
    let host = Host::new(&["run:sub send Running"]);
    let runtime = Case::new(graphs, json!({})).engine(&host);
    let run = RunId::from(RUN);
    ended(&host, runtime.start(run.clone(), BTreeMap::new()));
    // A fork of the waiting run enters the same child.
    let waiting = host.last().unwrap().id;
    ended(&host, runtime.replay_from(&run, &waiting));
    ended(&host, runtime.resume(&run));
    assert_eq!(
        host.trace(),
        ["run:sub/work@0", "Suspended", "refused", UNKNOWN]
    );
}

#[test]
fn a_child_that_a_fork_ended_is_forgotten_before_the_run_enters_it() {
    // The first checkpoint of the run after the fork.
    assert_eq!(
        trace_of(Case::forked(), "#10"),
        [
            "run:sub/work@0",
            "Suspended",
            "run:sub/send@1",
            "run:fork:0/after@2",
            "Completed",
            "refused",
            UNKNOWN,
            "run:sub/send@1",
            "run/after@2",
            "Completed"
        ]
    );
}

#[test]
fn a_child_of_an_item_that_a_fork_ended_is_forgotten_too() {
    // The first checkpoint of the run after the fork.
    assert_eq!(
        trace_of(Case::forked_items(), "#23"),
        [
            "run:each:0:deep/work@0",
            "run:each:1:deep/work@0",
            "Suspended",
            "run:each:0:deep/send@1",
            "run:each:1:deep/send@1",
            "run:fork:0/after@2",
            "Completed",
            "refused",
            UNKNOWN,
            "run:each:0:deep/send@1",
            "run:each:1:deep/send@1",
            "run/after@2",
            "Completed"
        ]
    );
}

#[test]
fn a_child_that_ended_before_the_host_came_is_forgotten_too() {
    assert_eq!(
        trace_of(Case::late_host(), "run each Running"),
        [
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "Suspended",
            // The host has come.
            "run/tally@1",
            "refused",
            UNKNOWN,
            "run/tally@1",
            "run:each:0/work@0",
            "run:each:1/work@0",
            "run:each:0/send@1",
            "run:each:1/send@1",
            "Suspended",
            "run/tally@3",
            "run/done@4",
            "Completed"
        ]
    );
}

#[test]
fn a_run_beside_the_refused_one_is_remembered() {
    let graphs = vec![main_graph(subgraph("sub", "child")), gated("child")];
    let host = Host::new(&["run sub Suspended"]);
    let runtime = Case::new(graphs, json!({})).engine(&host);
    // Its id starts as that of a child of the refused run would.
    let beside = RunId::from("run:beside");
    ended(&host, runtime.start(beside.clone(), BTreeMap::new()));
    runtime.send(&beside, &NodeId::from("after"), json!("input"));
    ended(&host, runtime.start(RunId::from(RUN), BTreeMap::new()));
    ended(&host, runtime.resume(&beside));
    assert_eq!(
        host.trace(),
        [
            "run:beside:sub/work@0",
            "Suspended",
            "run:sub/work@0",
            "refused",
            "run:beside:sub/send@1",
            "run:beside/after@2<\"input\">",
            "Completed"
        ]
    );
}

/// The steps behind a gate that ran before the run had returned waiting at it.
fn undecided(host: &Host) -> Vec<String> {
    let mut shut = BTreeSet::new();
    let mut undecided = Vec::new();
    for seen in host.seen() {
        match seen {
            Seen::Event(RunEvent::RunSuspended { run_id, .. }) => {
                shut.insert(format!("{run_id}/send"));
            }
            Seen::End(end) if end == "Suspended" => shut.clear(),
            Seen::Step(step) if shut.contains(step.split('@').next().unwrap()) => {
                undecided.push(step);
            }
            _ => {}
        }
    }
    undecided
}

/// Refuse each checkpoint of a run in turn. Given the last one kept, the same runtime goes on
/// exactly as a new one does: same steps, keys, events and checkpoints, to the same end.
#[test]
fn after_any_refusal_the_run_goes_on_as_on_a_new_runtime() {
    let end = |host: &Host| {
        let state = host.last().unwrap().graph_state;
        (state.status, state.channels)
    };
    let cases = [
        ("tour", Case::tour()),
        ("nested", Case::nested()),
        ("forked", Case::forked()),
        ("forked items", Case::forked_items()),
        ("forked loop", Case::forked_loop()),
        ("late host", Case::late_host()),
    ];
    let mut wrong = Vec::new();
    for (name, mut case) in cases {
        for at_a_time in [8, 1] {
            case.at_a_time = at_a_time;
            let whole = Host::new(&[]);
            let runtime = case.begin(&whole);
            let first = whole.kept();
            case.go(&whole, &runtime);
            for rank in first..whole.kept() {
                let at = format!("{name}, {at_a_time} at a time, checkpoint {rank}");
                let [same, new] = [false, true].map(|new| {
                    let host = Host::new(&[format!("#{rank}").as_str()]);
                    let mut runtime = case.begin(&host);
                    let refused = case.go(&host, &runtime);
                    if new {
                        runtime = case.engine(&host);
                    }
                    let alone = ended(&host, runtime.resume(&RunId::from(RUN)));
                    if refused != "refused" || alone != UNKNOWN {
                        wrong.push(format!("{at}: {refused}, then alone: {alone}"));
                    }
                    let from = host.seen().len();
                    case.go(&host, &runtime);
                    for step in undecided(&host) {
                        wrong.push(format!("{at}: {step} ran before its gate was decided"));
                    }
                    if end(&host) != end(&whole) {
                        wrong.push(format!("{at}: another end, {:?}", end(&host)));
                    }
                    let rest = host.seen().split_off(from);
                    rest.into_iter().map(unnumbered).collect::<Vec<_>>()
                });
                let apart =
                    (0..same.len().max(new.len())).find(|&index| same.get(index) != new.get(index));
                if let Some(index) = apart {
                    let (same, new) = (json!(same.get(index)), json!(new.get(index)));
                    wrong.push(format!("{at}: {same} is not {new}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// One line per event and per kept checkpoint of a whole run.
fn trail(case: &Case) -> String {
    let host = Host::new(&[]);
    case.go(&host, &case.engine(&host));
    let line = |seen: Seen| match seen {
        Seen::Event(event) => {
            let event = json!(event);
            let field = |name: &str| event[name].as_str().unwrap_or_default().to_owned();
            let line = ["timestamp", "type", "runId", "nodeId"]
                .map(field)
                .join(" ");
            Some(format!("{}\n", line.trim_end()))
        }
        Seen::Kept(Checkpoint {
            id,
            graph_state: state,
            created_at,
            ..
        }) => Some(format!(
            "{created_at} kept {} {} {:?} v{}\n",
            id.0, state.current_node_id, state.status, state.version
        )),
        _ => None,
    };
    host.seen().into_iter().filter_map(line).collect()
}

#[test]
fn a_host_that_keeps_every_checkpoint_sees_the_run_of_3_0_1() {
    // Two at a time, and the first item is the slowest: the third waits for it to end.
    let graphs = vec![main_graph(each_item("each", "item")), plain("item")];
    let queued = Case {
        at_a_time: 2,
        ..Case::new(graphs, json!({ "items": [{ "turns": 3 }, {}, {}] }))
    };
    assert_eq!(
        trail(&Case::tour()) + &trail(&queued),
        include_str!("refused_checkpoint.golden.txt")
    );
}
