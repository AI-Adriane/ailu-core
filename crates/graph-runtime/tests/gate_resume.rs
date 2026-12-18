//! Human gate suspension, resume and change requests, through the public `GraphRuntime` API.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ailu_graph_core::{
    ChannelDefinition, ChannelReducer, EdgeDefinition, EdgeId, EdgeType, GraphDefinition, GraphId,
    GraphStatus, NodeDefinition, NodeId, NodeType, RunId,
};
use ailu_graph_runtime::{
    sync_handler, Checkpoint, CheckpointId, Checkpointer, GateRevision, GraphRuntime,
    InMemoryConditionRegistry, InMemoryNodeRegistry, NodeOutput, NodeRegistry, RunEvent,
    RuntimeError, APPROVAL_IDS_CHANNEL, GATE_REVISION,
};
use serde_json::{json, Value};

type Log = Arc<Mutex<Vec<String>>>;

fn node(id: &str, node_type: NodeType, producer: Option<&str>) -> NodeDefinition {
    NodeDefinition {
        id: NodeId::from(id),
        node_type,
        label: id.to_owned(),
        producer: producer.map(NodeId::from),
        subgraph_id: None,
        input_mapping: None,
        output_mapping: None,
        fan_out: None,
        map_subgraph: None,
        retry_policy: None,
        metadata: None,
    }
}

fn edge(from: &str, to: &str) -> EdgeDefinition {
    EdgeDefinition {
        id: EdgeId::from(format!("{from}-{to}").as_str()),
        from: NodeId::from(from),
        to: NodeId::from(to),
        edge_type: EdgeType::Default,
        condition: None,
    }
}

/// `fetch -> draft -> review (gate, producer: draft) -> publish`. `proposal` appends, so a
/// revision that merged instead of replacing would keep the old draft. `draft` also tries to
/// write `humanFeedback` itself, and logs whether it can see the engine's `__gateRevision`.
fn gated_runtime(log: &Log) -> GraphRuntime {
    let mut nodes = InMemoryNodeRegistry::new();
    for id in ["fetch", "publish"] {
        let log = log.clone();
        nodes.register(
            NodeId::from(id),
            sync_handler(move |_| {
                log.lock().unwrap().push(id.to_owned());
                NodeOutput::default()
            }),
        );
    }
    let draft_log = log.clone();
    nodes.register(
        NodeId::from("draft"),
        sync_handler(move |state| {
            let mut log = draft_log.lock().unwrap();
            let feedback = state.channels.get("humanFeedback").cloned();
            let revision = match state.channels.get(GATE_REVISION) {
                Some(_) => " (sees __gateRevision)",
                None => "",
            };
            log.push(format!(
                "draft:{}{revision}",
                feedback.unwrap_or(Value::Null)
            ));
            let version = log.iter().filter(|line| line.starts_with("draft")).count();
            NodeOutput::update(BTreeMap::from([
                ("proposal".to_owned(), json!([format!("v{version}")])),
                ("humanFeedback".to_owned(), json!("forged by the node")),
            ]))
        }),
    );
    let graph = GraphDefinition {
        id: GraphId::from("gated"),
        version: "1.0.0".to_owned(),
        name: "gated".to_owned(),
        recursion_limit: None,
        channels: BTreeMap::from([(
            "proposal".to_owned(),
            ChannelDefinition {
                channel_type: "json".to_owned(),
                reducer: ChannelReducer::Append,
                default: None,
                no_log: false,
            },
        )]),
        nodes: vec![
            node("fetch", NodeType::Action, None),
            node("draft", NodeType::Action, None),
            node("review", NodeType::HumanGate, Some("draft")),
            node("publish", NodeType::Action, None),
        ],
        edges: vec![
            edge("fetch", "draft"),
            edge("draft", "review"),
            edge("review", "publish"),
        ],
        entry_node_id: NodeId::from("fetch"),
        metadata: None,
    };
    GraphRuntime::new(graph, nodes, InMemoryConditionRegistry::new())
}

/// What a governed host does after filing the suspension: record the approval id on the
/// suspended checkpoint, keeping it suspended.
fn file_approval(runtime: &GraphRuntime, run_id: &RunId, approval_id: &str) -> u64 {
    let mut state = runtime.checkpointer().load(run_id).unwrap().graph_state;
    assert_eq!(state.status, GraphStatus::Suspended);
    state
        .channels
        .insert(APPROVAL_IDS_CHANNEL.to_owned(), json!([approval_id]));
    runtime.checkpointer().save(Checkpoint {
        id: CheckpointId(format!("{}:filed:{approval_id}", run_id.0)),
        run_id: run_id.clone(),
        graph_state: state.clone(),
        created_at: "0".to_owned(),
    });
    state.version
}

fn revision(approval_id: &str, change_round: u8, comment: &str) -> GateRevision {
    GateRevision {
        approval_id: approval_id.to_owned(),
        change_round,
        comment: comment.to_owned(),
    }
}

async fn suspended_at_review(log: &Log, run: &str) -> (GraphRuntime, RunId) {
    let runtime = gated_runtime(log);
    let run_id = RunId::from(run);
    let state = runtime
        .start(run_id.clone(), BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(state.status, GraphStatus::Suspended);
    assert_eq!(state.current_node_id, NodeId::from("review"));
    // Only a change request writes the comment; a node cannot.
    assert_eq!(state.channels.get("humanFeedback"), None);
    (runtime, run_id)
}

/// Each emitted event as its kind and node, in emission order.
fn trail(runtime: &GraphRuntime) -> Vec<String> {
    runtime
        .events()
        .events()
        .iter()
        .map(|event| match event {
            RunEvent::NodeStarted { node_id, .. } => format!("started:{}", node_id.0),
            RunEvent::NodeCompleted { node_id, .. } => format!("completed:{}", node_id.0),
            RunEvent::RunSuspended {
                node_id, reason, ..
            } => format!("suspended:{}:{reason}", node_id.0),
            RunEvent::RunResumed { node_id, .. } => format!("resumed:{}", node_id.0),
            RunEvent::ApprovalChangesRequested {
                node_id,
                producer,
                approval_id,
                change_round,
                ..
            } => format!(
                "changes:{}:{}:{approval_id}:{change_round}",
                node_id.0, producer.0
            ),
            RunEvent::RunCompleted { .. } => "run_completed".to_owned(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn approving_a_gate_resumes_after_it_without_repeating_earlier_nodes() {
    let log: Log = Arc::default();
    let (runtime, run_id) = suspended_at_review(&log, "approve").await;

    let done = runtime.resume(&run_id).await.unwrap();

    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(
        *log.lock().unwrap(),
        ["fetch", "draft:null", "publish"].map(str::to_owned)
    );
    assert_eq!(
        trail(&runtime),
        [
            "started:fetch",
            "completed:fetch",
            "started:draft",
            "completed:draft",
            "started:review",
            "suspended:review:human-gate",
            "resumed:publish",
            "started:publish",
            "completed:publish",
            "run_completed",
        ]
        .map(str::to_owned)
    );
}

#[tokio::test]
async fn a_change_request_reruns_the_producer_with_the_comment_and_suspends_again() {
    let log: Log = Arc::default();
    let (runtime, run_id) = suspended_at_review(&log, "revise").await;
    let filed_version = file_approval(&runtime, &run_id, "ap-1");
    let events_before = runtime.events().events().len();

    let again = runtime
        .resume_for_changes(&run_id, revision("ap-1", 0, "tighten the intro"))
        .await
        .unwrap();

    assert_eq!(again.status, GraphStatus::Suspended);
    assert_eq!(again.current_node_id, NodeId::from("review"));
    // The producer runs again with the comment, and its new proposal replaces the old one.
    assert_eq!(
        *log.lock().unwrap(),
        ["fetch", "draft:null", "draft:\"tighten the intro\""].map(str::to_owned)
    );
    assert_eq!(again.channels.get("proposal"), Some(&json!(["v2"])));
    // The comment is consumed, the filed approval is superseded, the round is recorded.
    assert_eq!(again.channels.get("humanFeedback"), None);
    assert_eq!(again.channels.get(APPROVAL_IDS_CHANNEL), None);
    assert_eq!(
        again.channels.get(GATE_REVISION),
        Some(&json!({ "nodeId": "review", "supersedesApprovalId": "ap-1", "changeRound": 1 }))
    );
    assert_eq!(
        trail(&runtime)[events_before..],
        [
            "changes:review:draft:ap-1:0",
            "resumed:draft",
            "started:draft",
            "completed:draft",
            "started:review",
            "suspended:review:human-gate",
        ]
        .map(str::to_owned)
    );
    // The change request is a state mutation: it is checkpointed before the producer runs.
    let checkpoints = runtime.checkpoints(&run_id);
    let resumed = checkpoints
        .iter()
        .find(|checkpoint| {
            checkpoint.graph_state.current_node_id == NodeId::from("draft")
                && checkpoint.graph_state.channels.contains_key(GATE_REVISION)
        })
        .unwrap();
    assert_eq!(resumed.graph_state.version, filed_version + 1);
    assert_eq!(resumed.graph_state.status, GraphStatus::Running);

    // The superseded approval cannot request changes a second time.
    assert_eq!(
        runtime
            .resume_for_changes(&run_id, revision("ap-1", 1, "again"))
            .await
            .unwrap_err(),
        RuntimeError::InvalidRevision("review".to_owned())
    );

    // Approving the revised draft drops the revision marker and runs the rest once.
    let done = runtime.resume(&run_id).await.unwrap();
    assert_eq!(done.status, GraphStatus::Completed);
    assert_eq!(done.channels.get(GATE_REVISION), None);
    assert_eq!(log.lock().unwrap().last().unwrap(), "publish");
}

async fn try_revision(run: &str, filed: &str, revision: GateRevision) -> Result<(), RuntimeError> {
    let log: Log = Arc::default();
    let (runtime, run_id) = suspended_at_review(&log, run).await;
    file_approval(&runtime, &run_id, filed);
    runtime
        .resume_for_changes(&run_id, revision)
        .await
        .map(|state| assert_eq!(state.status, GraphStatus::Suspended))
}

fn invalid() -> Result<(), RuntimeError> {
    Err(RuntimeError::InvalidRevision("review".to_owned()))
}

#[tokio::test]
async fn a_gate_takes_change_requests_until_its_third_round() {
    let log: Log = Arc::default();
    let (runtime, run_id) = suspended_at_review(&log, "rounds").await;
    for round in 0..=3u8 {
        let approval_id = format!("ap-{round}");
        file_approval(&runtime, &run_id, &approval_id);
        let outcome = runtime
            .resume_for_changes(&run_id, revision(&approval_id, round, "ok"))
            .await
            .map(|state| assert_eq!(state.status, GraphStatus::Suspended));
        assert_eq!(
            outcome,
            if round < 3 { Ok(()) } else { invalid() },
            "round {round}"
        );
    }
}

#[tokio::test]
async fn a_change_request_comment_is_non_blank_and_at_most_500_characters() {
    // 500 two-byte characters: the limit counts characters, not bytes.
    let longest = "é".repeat(500);
    assert_eq!(
        try_revision("c500", "ap", revision("ap", 0, &longest)).await,
        Ok(())
    );
    let too_long = "é".repeat(501);
    assert_eq!(
        try_revision("c501", "ap", revision("ap", 0, &too_long)).await,
        invalid()
    );
    assert_eq!(
        try_revision("blank", "ap", revision("ap", 0, " \t\n")).await,
        invalid()
    );
}

#[tokio::test]
async fn a_change_request_must_name_the_approval_filed_for_the_suspension() {
    assert_eq!(
        try_revision("other", "ap-filed", revision("ap-other", 0, "ok")).await,
        invalid()
    );
}

#[tokio::test]
async fn a_gate_that_is_no_longer_suspended_takes_no_change_request() {
    let log: Log = Arc::default();
    let (runtime, run_id) = suspended_at_review(&log, "running").await;
    let patched = runtime
        .update_state(
            &run_id,
            BTreeMap::from([(APPROVAL_IDS_CHANNEL.to_owned(), json!(["ap"]))]),
        )
        .unwrap();
    assert_eq!(patched.status, GraphStatus::Running);

    assert_eq!(
        runtime
            .resume_for_changes(&run_id, revision("ap", 0, "ok"))
            .await
            .unwrap_err(),
        RuntimeError::InvalidRevision("review".to_owned())
    );

    // A plain resume of the running gate asks the gate again instead of stepping past it.
    let state = runtime.resume(&run_id).await.unwrap();
    assert_eq!(state.status, GraphStatus::Suspended);
    assert_eq!(state.current_node_id, NodeId::from("review"));
    assert!(!log.lock().unwrap().contains(&"publish".to_owned()));
}
