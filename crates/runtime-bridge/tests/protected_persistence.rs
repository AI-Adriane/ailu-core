use std::sync::{Arc, Mutex};

use ailu_runtime_bridge::{run_protected, BridgeResult, Entry, HostCallbacks};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::oneshot;

#[derive(Debug)]
enum StoreDecision {
    Commit,
    Refuse,
    Duplicate,
    ProtocolError,
    StorageError,
}

struct ProtectedHost {
    entered: Mutex<Option<oneshot::Sender<Value>>>,
    release: Mutex<Option<oneshot::Receiver<StoreDecision>>>,
    expected_node: &'static str,
    expected_status: &'static str,
    nodes: Mutex<Vec<String>>,
    events: Mutex<Vec<Value>>,
    proposals: Mutex<Vec<Value>>,
}

#[async_trait]
impl HostCallbacks for ProtectedHost {
    async fn on_node(&self, payload: Value) -> BridgeResult<String> {
        self.nodes.lock().unwrap().push(
            payload["nodeId"]
                .as_str()
                .expect("native node ID")
                .to_owned(),
        );
        Ok("{}".to_owned())
    }

    fn on_condition(&self, _payload: Value) -> BridgeResult<bool> {
        unreachable!("the fixture has no conditional edges")
    }

    fn on_event(&self, payload_json: String) {
        self.events
            .lock()
            .unwrap()
            .push(serde_json::from_str(&payload_json).unwrap());
    }

    async fn on_transition(&self, proposal_json: String) -> BridgeResult<String> {
        let proposal: Value = serde_json::from_str(&proposal_json).unwrap();
        let ordinal = {
            let mut proposals = self.proposals.lock().unwrap();
            proposals.push(proposal.clone());
            proposals.len()
        };
        let state = &proposal["checkpoint"]["graphState"];
        let hold =
            state["currentNodeId"] == self.expected_node && state["status"] == self.expected_status;
        let decision = if hold {
            let entered = self
                .entered
                .lock()
                .unwrap()
                .take()
                .expect("one held transition");
            let release = self.release.lock().unwrap().take().unwrap();
            entered.send(proposal.clone()).unwrap();
            release.await.unwrap()
        } else {
            StoreDecision::Commit
        };
        let kind = match decision {
            StoreDecision::Commit => "committed",
            StoreDecision::Refuse => {
                return Ok(json!({ "kind": "superseded", "reason": "epoch" }).to_string());
            }
            StoreDecision::Duplicate => "alreadyCommitted",
            StoreDecision::ProtocolError => return Ok("{}".to_owned()),
            StoreDecision::StorageError => return Err("synthetic store failure".to_owned()),
        };
        Ok(json!({
            "kind": kind,
            "cursor": { "rootControlRevision": "control-1", "targetRevision": ordinal.to_string() },
            "checkpoint": proposal["checkpoint"]
        })
        .to_string())
    }
}

fn spec(middle_kind: &str) -> Value {
    json!({
        "graph": {
            "id": "protected", "name": "protected", "version": "1", "channels": {},
            "nodes": [
                { "id": "first", "type": "action", "label": "first" },
                { "id": "middle", "type": middle_kind, "label": "middle" },
                { "id": "later", "type": "action", "label": "later" }
            ],
            "edges": [
                { "id": "e1", "from": "first", "to": "middle", "type": "default" },
                { "id": "e2", "from": "middle", "to": "later", "type": "default" }
            ],
            "entryNodeId": "first"
        },
        "runId": "protected-root",
        "hostNodeIds": if middle_kind == "action" { vec!["first", "middle", "later"] } else { vec!["first", "later"] },
        "persistence": {
            "fence": { "rootRunId": "protected-root", "epoch": 1 },
            "rootCursor": { "rootControlRevision": "control-1", "targetRevision": null },
            "childCursors": {},
            "checkpoints": "perNode"
        }
    })
}

async fn boundary(refuse: bool) {
    let (arrived, wait_for_commit) = oneshot::channel();
    let (accept, release) = oneshot::channel();
    let host = Arc::new(ProtectedHost {
        entered: Mutex::new(Some(arrived)),
        release: Mutex::new(Some(release)),
        expected_node: "middle",
        expected_status: if refuse { "running" } else { "suspended" },
        nodes: Mutex::default(),
        events: Mutex::default(),
        proposals: Mutex::default(),
    });
    let wire = spec(if refuse { "action" } else { "human-gate" });
    let invocation = run_protected(wire.to_string(), host.clone(), Entry::Start);
    tokio::pin!(invocation);

    let proposal = tokio::select! {
        proposal = wait_for_commit => proposal.expect("commit barrier sender"),
        outcome = &mut invocation => panic!("invocation finished before commit barrier: {outcome:?}"),
    };
    assert_eq!(*host.nodes.lock().unwrap(), ["first"]);
    assert!(!host
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "run_suspended"));
    if !refuse {
        assert_eq!(proposal["checkpoint"]["graphState"]["status"], "suspended");
        let approvals = &proposal["checkpoint"]["graphState"]["channels"]["__approvalIds"];
        assert_eq!(proposal["gates"].as_array().unwrap().len(), 1);
        assert_eq!(approvals, &json!([proposal["gates"][0]["id"]]));
        assert_eq!(
            proposal["gates"][0]["request"]["subject"]["description"],
            "gate:middle"
        );
        assert_eq!(
            proposal["events"].as_array().unwrap().last().unwrap()["type"],
            "run_suspended"
        );
    }
    let proposals_before_release = host.proposals.lock().unwrap().len();
    accept
        .send(if refuse {
            StoreDecision::Refuse
        } else {
            StoreDecision::Commit
        })
        .expect("commit barrier receiver");

    let result = invocation.await;
    assert_eq!(*host.nodes.lock().unwrap(), ["first"]);
    assert_eq!(
        host.proposals.lock().unwrap().len(),
        proposals_before_release
    );
    let closing: Vec<Value> = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("run_suspended" | "run_completed" | "run_failed" | "run_cancelled")
            )
        })
        .cloned()
        .collect();
    if refuse {
        let error = result.unwrap_err().to_wire();
        assert_eq!(error["kind"], "authorityLost");
        assert_eq!(error["reason"], "epoch");
        assert!(closing.is_empty());
    } else {
        let outcome = result.unwrap();
        assert_eq!(outcome["state"], proposal["checkpoint"]["graphState"]);
        assert_eq!(
            closing,
            vec![proposal["events"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .clone()]
        );
    }
}

#[tokio::test]
async fn bridge_awaits_the_complete_suspension_before_observers_see_it() {
    boundary(false).await;
}

#[tokio::test]
async fn refused_running_checkpoint_stops_the_runtime_before_its_successor() {
    boundary(true).await;
}

async fn map_checkpoint(checkpoints: &str, decision: StoreDecision, expected_error: Option<&str>) {
    let mut wire = spec("agent");
    wire["graph"]["channels"] = json!({
        "items": { "type": "json", "reducer": "replace" },
        "out": { "type": "json", "reducer": "replace" }
    });
    wire["initialData"] = json!({ "items": [{ "fixture": "synthetic" }] });
    wire["mapAgents"] = json!({ "middle": {
        "overChannel": "items", "joinAt": "out", "agent": { "provider": "mock" }
    } });
    wire["persistence"]["checkpoints"] = json!(checkpoints);

    let (map_checkpoint_arrived, wait_for_map_checkpoint) = oneshot::channel();
    let (release_map_checkpoint, release) = oneshot::channel();
    let per_node = checkpoints == "perNode";
    let host = Arc::new(ProtectedHost {
        entered: Mutex::new(Some(map_checkpoint_arrived)),
        release: Mutex::new(Some(release)),
        expected_node: "later",
        expected_status: if per_node { "running" } else { "completed" },
        nodes: Mutex::default(),
        events: Mutex::default(),
        proposals: Mutex::default(),
    });
    let invocation = run_protected(wire.to_string(), host.clone(), Entry::Start);
    tokio::pin!(invocation);
    let proposal = tokio::select! {
        proposal = wait_for_map_checkpoint => proposal.expect("map checkpoint barrier sender"),
        outcome = &mut invocation => panic!("invocation finished before map checkpoint: {outcome:?}"),
    };

    let durable_events = proposal["events"].as_array().unwrap();
    assert!(durable_events
        .iter()
        .all(|event| !event["type"].as_str().unwrap().starts_with("spawn_")));
    assert_eq!(
        durable_events
            .iter()
            .filter(|event| event["nodeId"] == "middle")
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["node_started", "node_completed"]
    );
    assert!(proposal["checkpoint"]["graphState"]["channels"]["out"][0].is_object());
    let before_ack = host.events.lock().unwrap().clone();
    assert!(
        before_ack.iter().all(|event| event["nodeId"] != "middle"),
        "map lifecycle escaped before its checkpoint was acknowledged: {before_ack:?}"
    );
    if per_node {
        assert_eq!(*host.nodes.lock().unwrap(), ["first"]);
    }

    release_map_checkpoint
        .send(decision)
        .expect("map checkpoint barrier receiver");
    let result = invocation.await;
    let observed = host.events.lock().unwrap();
    if let Some(kind) = expected_error {
        assert_eq!(result.unwrap_err().to_wire()["kind"], kind);
        assert_eq!(*observed, before_ack);
        assert_eq!(*host.nodes.lock().unwrap(), ["first"]);
        return;
    }

    assert_eq!(result.unwrap()["status"], "completed");
    let map_events: Vec<_> = observed
        .iter()
        .filter(|event| event["nodeId"] == "middle")
        .collect();
    assert_eq!(
        map_events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "node_started",
            "spawn_started",
            "spawn_completed",
            "node_completed"
        ]
    );
    assert_eq!(map_events[1]["item"], json!({ "fixture": "synthetic" }));
    assert_eq!(
        map_events[2]["output"],
        proposal["checkpoint"]["graphState"]["channels"]["out"][0]
    );
}

#[tokio::test]
async fn map_spawn_events_wait_for_the_acknowledged_checkpoint_in_observer_order() {
    for mode in ["perNode", "entryAndOutcome"] {
        map_checkpoint(mode, StoreDecision::Commit, None).await;
    }
}

#[tokio::test]
async fn unacknowledged_map_checkpoint_discards_staged_observer_events() {
    for (decision, kind) in [
        (StoreDecision::Refuse, "authorityLost"),
        (StoreDecision::Duplicate, "alreadyCommitted"),
        (StoreDecision::ProtocolError, "protocol"),
        (StoreDecision::StorageError, "storage"),
    ] {
        map_checkpoint("perNode", decision, Some(kind)).await;
    }
}
