//! Protected transitions through the public runtime API.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ailu_graph_core::{GraphDefinition, GraphId, NodeDefinition, NodeId, NodeType, RunId};
use ailu_graph_runtime::{
    sync_handler, AuthorityLossReason, GraphRuntime, InMemoryConditionRegistry,
    InMemoryNodeRegistry, NodeOutput, NodeRegistry, RunEvent, TransitionBoundary, TransitionError,
    TransitionEvents, TransitionFuture, TransitionMode, TransitionSink,
};

#[test]
fn authority_loss_names_its_reason() {
    for (reason, text) in [
        (AuthorityLossReason::Epoch, "epoch"),
        (AuthorityLossReason::Deadline, "deadline"),
        (AuthorityLossReason::Revision, "revision"),
        (AuthorityLossReason::Status, "status"),
    ] {
        assert_eq!(
            TransitionError::AuthorityLost(reason).to_string(),
            format!("run authority lost: {text}")
        );
    }
}

#[derive(Default)]
struct RecordingSink(Mutex<Vec<RunEvent>>);

impl TransitionSink for RecordingSink {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture {
        self.0
            .lock()
            .unwrap()
            .extend(boundary.events.iter().cloned());
        Box::pin(async move { Ok(boundary) })
    }
}

fn observation() -> RunEvent {
    RunEvent::NodeStarted {
        run_id: RunId::from("run"),
        node_id: NodeId::from("spawned-agent"),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
    }
}

#[tokio::test]
async fn a_staged_observation_reaches_the_observer_but_is_never_committed() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observer = Arc::clone(&observed);
    let events = Arc::new(TransitionEvents::new(Box::new(move |event: &RunEvent| {
        observer.lock().unwrap().push(event.clone());
    })));
    let sink = Arc::new(RecordingSink::default());

    let mut nodes = InMemoryNodeRegistry::new();
    let staging = Arc::clone(&events);
    nodes.register(
        NodeId::from("work"),
        sync_handler(move |_s| {
            staging.stage_observation(observation());
            NodeOutput::update(BTreeMap::new())
        }),
    );
    let def = GraphDefinition {
        id: GraphId::from("protected"),
        version: "0.0.0".to_owned(),
        name: "protected".to_owned(),
        recursion_limit: None,
        channels: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            id: NodeId::from("work"),
            node_type: NodeType::Action,
            label: "work".to_owned(),
            producer: None,
            subgraph_id: None,
            input_mapping: None,
            output_mapping: None,
            fan_out: None,
            map_subgraph: None,
            retry_policy: None,
            metadata: None,
        }],
        edges: vec![],
        entry_node_id: NodeId::from("work"),
        metadata: None,
    };
    let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
        .with_transition_sink(
            RunId::from("run"),
            TransitionMode::PerNode,
            Arc::clone(&sink) as Arc<dyn TransitionSink>,
            Arc::clone(&events),
        );

    runtime
        .start(RunId::from("run"), BTreeMap::new())
        .await
        .unwrap();

    assert_eq!(*observed.lock().unwrap(), vec![observation()]);
    let committed = sink.0.lock().unwrap();
    assert!(!committed.is_empty());
    assert!(!committed.contains(&observation()));
}
