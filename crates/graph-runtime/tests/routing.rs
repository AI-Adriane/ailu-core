//! Edge selection through the public runtime API: default, named conditional and error edges,
//! and the per-branch admission budget of a static fan-out.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ailu_graph_core::{
    ChannelDefinition, ChannelReducer, EdgeDefinition, EdgeId, EdgeType, FanOut, GraphDefinition,
    GraphId, GraphState, GraphStatus, NodeDefinition, NodeId, NodeType, RunId,
};
use ailu_graph_runtime::{
    fan_out_items, sync_handler, GraphRuntime, InMemoryConditionRegistry, InMemoryNodeRegistry,
    NodeOutput, NodeRegistry, RunEvent,
};
use serde_json::{json, Value};

fn node(id: &str) -> NodeDefinition {
    NodeDefinition {
        id: NodeId::from(id),
        node_type: NodeType::Action,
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

fn edge(
    id: &str,
    from: &str,
    to: &str,
    edge_type: EdgeType,
    condition: Option<&str>,
) -> EdgeDefinition {
    EdgeDefinition {
        id: EdgeId::from(id),
        from: NodeId::from(from),
        to: NodeId::from(to),
        edge_type,
        condition: condition.map(str::to_owned),
    }
}

fn graph(nodes: Vec<NodeDefinition>, edges: Vec<EdgeDefinition>, entry: &str) -> GraphDefinition {
    GraphDefinition {
        id: GraphId::from("routing"),
        version: "0.0.0".to_owned(),
        name: "routing".to_owned(),
        recursion_limit: None,
        channels: ["visited", "items"]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    ChannelDefinition {
                        channel_type: "json".to_owned(),
                        reducer: if name == "visited" {
                            ChannelReducer::Append
                        } else {
                            ChannelReducer::Replace
                        },
                        default: None,
                        no_log: false,
                    },
                )
            })
            .collect(),
        nodes,
        edges,
        entry_node_id: NodeId::from(entry),
        metadata: None,
    }
}

/// Every id in `ids` gets a handler that appends its own id to `visited`.
fn visiting(ids: &[&str]) -> InMemoryNodeRegistry {
    let mut nodes = InMemoryNodeRegistry::new();
    for id in ids {
        let id = (*id).to_owned();
        nodes.register(
            NodeId::from(id.as_str()),
            sync_handler(move |_s| {
                NodeOutput::update(BTreeMap::from([("visited".to_owned(), json!(id.clone()))]))
            }),
        );
    }
    nodes
}

fn failing(mut nodes: InMemoryNodeRegistry, id: &str) -> InMemoryNodeRegistry {
    nodes.register(
        NodeId::from(id),
        sync_handler(|_s| NodeOutput::failure("boom")),
    );
    nodes
}

fn visited(state: &GraphState) -> Value {
    state
        .channels
        .get("visited")
        .cloned()
        .unwrap_or(Value::Null)
}

async fn run(runtime: &GraphRuntime) -> GraphState {
    runtime
        .start(RunId::from("run"), BTreeMap::new())
        .await
        .expect("the run reaches a terminal state")
}

#[tokio::test]
async fn a_failing_node_does_not_borrow_another_nodes_error_edge() {
    let nodes = failing(visiting(&["other", "recover"]), "doomed");
    let def = graph(
        vec![node("doomed"), node("other"), node("recover")],
        vec![
            edge("e-next", "doomed", "other", EdgeType::Default, None),
            edge("e-other-error", "other", "recover", EdgeType::Error, None),
        ],
        "doomed",
    );
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

    let state = run(&runtime).await;

    assert_eq!(state.status, GraphStatus::Failed);
    assert_eq!(visited(&state), Value::Null);
    assert!(!runtime
        .events()
        .events()
        .iter()
        .any(|event| matches!(event, RunEvent::NodeErrorRouted { .. })));
}

#[tokio::test]
async fn retry_exhaustion_follows_the_error_edge_even_after_a_declared_default_edge() {
    let nodes = failing(visiting(&["next", "recover"]), "doomed");
    let def = graph(
        vec![node("doomed"), node("next"), node("recover")],
        vec![
            edge("e-next", "doomed", "next", EdgeType::Default, None),
            edge("e-error", "doomed", "recover", EdgeType::Error, None),
        ],
        "doomed",
    );
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

    let state = run(&runtime).await;

    assert_eq!(state.status, GraphStatus::Completed);
    assert_eq!(visited(&state), json!(["recover"]));
    assert_eq!(
        state.channels.get("__lastError"),
        Some(&json!({
            "nodeId": "doomed",
            "message": "boom",
            "category": "unknown",
            "attempt": 1
        }))
    );
    let routed: Vec<_> = runtime
        .events()
        .events()
        .into_iter()
        .filter_map(|event| match event {
            RunEvent::NodeErrorRouted {
                node_id,
                error_edge_id,
                to_node_id,
                error,
                ..
            } => Some((node_id, error_edge_id, to_node_id, error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        routed,
        vec![(
            NodeId::from("doomed"),
            EdgeId::from("e-error"),
            NodeId::from("recover"),
            "boom".to_owned()
        )]
    );
}

#[tokio::test]
async fn a_successful_node_never_takes_its_error_edge() {
    let nodes = visiting(&["start", "next", "recover"]);
    let def = graph(
        vec![node("start"), node("next"), node("recover")],
        vec![
            edge("e-error", "start", "recover", EdgeType::Error, None),
            edge("e-next", "start", "next", EdgeType::Default, None),
        ],
        "start",
    );
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

    let state = run(&runtime).await;

    assert_eq!(state.status, GraphStatus::Completed);
    assert_eq!(visited(&state), json!(["start", "next"]));
}

#[tokio::test]
async fn an_unregistered_condition_is_not_taken() {
    let nodes = visiting(&["start", "guarded", "fallback"]);
    let def = graph(
        vec![node("start"), node("guarded"), node("fallback")],
        vec![
            edge(
                "e-guarded",
                "start",
                "guarded",
                EdgeType::Conditional,
                Some("notRegistered"),
            ),
            edge("e-fallback", "start", "fallback", EdgeType::Default, None),
        ],
        "start",
    );
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

    let state = run(&runtime).await;

    assert_eq!(state.status, GraphStatus::Completed);
    assert_eq!(visited(&state), json!(["start", "fallback"]));
}

#[tokio::test]
async fn each_static_fan_out_branch_spends_its_own_admission_share() {
    // The default traversal budget (512) splits into two branch shares of 256. Each branch
    // admits two maps of 100 items: within its own share, over it if both spent the same one.
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let mut nodes = visiting(&["join"]);
    for id in ["b1", "b2"] {
        let admitted = Arc::clone(&admitted);
        nodes.register(
            NodeId::from(id),
            sync_handler(move |state| {
                let result: Result<usize, String> = (0..2)
                    .map(|_| fan_out_items("mapAgents", id, &state.channels, "items"))
                    .map(|items| items.map(|items| items.len()))
                    .sum();
                admitted.lock().unwrap().push((id, result));
                NodeOutput::update(BTreeMap::new())
            }),
        );
    }
    nodes.register(
        NodeId::from("start"),
        sync_handler(|_s| NodeOutput::update(BTreeMap::new())),
    );
    let start = NodeDefinition {
        fan_out: Some(FanOut {
            parallel_to: vec![NodeId::from("b1"), NodeId::from("b2")],
            join_at: NodeId::from("join"),
        }),
        ..node("start")
    };
    let def = graph(
        vec![start, node("b1"), node("b2"), node("join")],
        vec![],
        "start",
    );
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

    let state = runtime
        .start(
            RunId::from("run"),
            BTreeMap::from([("items".to_owned(), json!(vec![0; 100]))]),
        )
        .await
        .unwrap();

    assert_eq!(state.status, GraphStatus::Completed);
    let mut admitted = admitted.lock().unwrap().clone();
    admitted.sort_by_key(|(id, _)| *id);
    assert_eq!(admitted, vec![("b1", Ok(200)), ("b2", Ok(200))]);
}
