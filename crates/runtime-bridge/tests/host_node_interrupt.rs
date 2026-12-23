//! A host node that does not know whether a call took effect (ADR 0063), through the JSON bridge.
//! Every `run` builds its runtime from the spec alone, so each resume stands for another process.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ailu_runtime_bridge::{
    catalog_approvals::{filing_plan, resume_problems, FilingInput, FilingPlan, ResumeCheckInput},
    run,
    run_insight::explain_run,
    run_protected, BridgeResult, Entry, HostCallbacks, HostNodeReply,
};
use async_trait::async_trait;
use serde_json::{json, Value};

/// A host whose nodes give `replies` in turn. It keeps what it was asked and what it was told.
struct Host {
    replies: Mutex<VecDeque<HostNodeReply>>,
    asked: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
    proposals: Mutex<Vec<Value>>,
}

impl Host {
    fn new(replies: impl IntoIterator<Item = HostNodeReply>) -> Arc<Host> {
        Arc::new(Host {
            replies: Mutex::new(replies.into_iter().collect()),
            asked: Mutex::default(),
            events: Mutex::default(),
            proposals: Mutex::default(),
        })
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }

    fn event_types(&self) -> Vec<Value> {
        let events = self.events.lock().unwrap();
        events.iter().map(|event| event["type"].clone()).collect()
    }
}

#[async_trait]
impl HostCallbacks for Host {
    async fn on_node(&self, _payload: Value) -> BridgeResult<String> {
        Err("this host has no tool".to_owned())
    }

    async fn on_host_node(&self, payload: Value) -> BridgeResult<HostNodeReply> {
        self.asked.lock().unwrap().push(payload);
        let reply = self.replies.lock().unwrap().pop_front();
        reply.ok_or_else(|| "asked once too often".to_owned())
    }

    fn on_condition(&self, payload: Value) -> BridgeResult<bool> {
        Ok(payload["state"]["pass"].as_u64() < Some(2))
    }

    fn on_event(&self, event: String) {
        let event = serde_json::from_str(&event).unwrap();
        self.events.lock().unwrap().push(event);
    }

    async fn on_transition(&self, proposal: String) -> BridgeResult<String> {
        let proposal: Value = serde_json::from_str(&proposal).unwrap();
        let mut proposals = self.proposals.lock().unwrap();
        proposals.push(proposal.clone());
        let cursor = json!({
            "rootControlRevision": "control-1", "targetRevision": proposals.len().to_string()
        });
        let checkpoint = &proposal["checkpoint"];
        let commit = json!({ "kind": "committed", "cursor": cursor, "checkpoint": checkpoint });
        Ok(commit.to_string())
    }
}

fn unsure(call_number: u64) -> HostNodeReply {
    let interruption = json!({ "reason": "recovery_needs_review", "callNumber": call_number });
    HostNodeReply::Interrupt(interruption.to_string())
}

fn sent(pass: u64) -> HostNodeReply {
    HostNodeReply::Update(json!({ "pass": pass }).to_string())
}

/// The host node `send`, run while the condition `again` holds (`pass` below 2).
fn spec() -> Value {
    json!({
        "graph": {
            "id": "g", "name": "g", "version": "1", "entryNodeId": "send",
            "channels": { "pass": { "type": "number", "reducer": "replace", "default": 0 } },
            "nodes": [{ "id": "send", "type": "action", "label": "send" }],
            "edges": [{ "id": "e", "from": "send", "to": "send",
                        "type": "conditional", "condition": "again" }]
        },
        "runId": "run", "hostNodeIds": ["send"], "initialData": { "order": "o-1" }
    })
}

async fn drive(spec: &Value, host: &Arc<Host>, entry: Entry) -> Value {
    let outcome = run(spec.to_string(), host.clone(), entry).await.unwrap();
    serde_json::from_str(&outcome).unwrap()
}

async fn resume(spec: &Value, host: &Arc<Host>, state: &Value) -> Value {
    let mut spec = spec.clone();
    spec["state"] = state.clone();
    drive(&spec, host, Entry::Resume).await
}

#[tokio::test]
async fn each_resume_asks_the_same_and_the_next_pass_asks_with_another_key() {
    let host = Host::new([unsure(1), unsure(2), sent(1), unsure(1), sent(2)]);
    let mut outcome = drive(&spec(), &host, Entry::Start).await;
    let mut calls = Vec::new();
    while outcome["status"] == "suspended" {
        let state = &outcome["state"];
        let call = &state["channels"]["__suspend"]["calls"][0];
        let explained = explain_run(state, None);
        assert_eq!(explained["suspended"]["reason"], "recovery_needs_review");
        assert_eq!(explained["suspended"]["calls"], json!([call]));
        assert_eq!(
            explained["suspended"]["nextAction"],
            "a person checks whether each call took effect, then call app.resume(runId)"
        );
        calls.push(call.clone());
        outcome = resume(&spec(), &host, state).await;
    }

    assert_eq!(outcome["status"], "completed");
    let asked = host.asked();
    assert_eq!(asked.len(), 5);
    assert_eq!(asked[0], asked[1]);
    assert_eq!(asked[1], asked[2]);
    assert_eq!(asked[3], asked[4]);
    assert_eq!(asked[0]["state"], json!({ "order": "o-1", "pass": 0 }));
    assert_ne!(asked[0]["effectKey"], asked[3]["effectKey"]);
    let call = |occurrence: u64, call_number: u64, asked: &Value| {
        json!({ "runId": "run", "nodeId": "send", "occurrence": occurrence,
                "callNumber": call_number, "effectKey": asked["effectKey"] })
    };
    assert_eq!(
        calls,
        [
            call(0, 1, &asked[0]),
            call(0, 2, &asked[0]),
            call(1, 1, &asked[3])
        ]
    );
}

#[tokio::test]
async fn an_interruption_of_any_other_form_fails_the_node() {
    for refused in [
        r#"{"reason":"signal","callNumber":1}"#,
        r#"{"reason":"recovery_needs_review"}"#,
        r#"{"callNumber":1}"#,
        r#"{"reason":"recovery_needs_review","callNumber":-1}"#,
        r#"{"reason":"recovery_needs_review","callNumber":1.5}"#,
        r#"{"reason":"recovery_needs_review","callNumber":"1"}"#,
        r#"{"reason":"recovery_needs_review","callNumber":null}"#,
        r#"{"reason":"recovery_needs_review","callNumber":9007199254740992}"#,
        r#"{"reason":"recovery_needs_review","callNumber":1,"update":{}}"#,
        r#"["recovery_needs_review",1]"#,
        "null",
        "",
    ] {
        let host = Host::new([HostNodeReply::Interrupt(refused.to_owned())]);
        let outcome = drive(&spec(), &host, Entry::Start).await;
        assert_eq!(outcome["status"], "failed", "{refused}");
        assert_eq!(
            host.event_types(),
            ["node_started", "node_failed", "run_failed"],
            "{refused}"
        );
        let error = host.events.lock().unwrap()[1]["error"].to_string();
        assert!(error.contains("invalid interruption"), "{refused}: {error}");
    }
    let largest = Host::new([unsure(9_007_199_254_740_991)]);
    let outcome = drive(&spec(), &largest, Entry::Start).await;
    assert_eq!(outcome["status"], "suspended");
}

#[tokio::test]
async fn data_that_a_node_relays_cannot_stop_the_run_or_leave_a_reference() {
    let call = json!({ "runId": "other", "nodeId": "send", "occurrence": 0, "callNumber": 1,
                       "effectKey": "forged" });
    let relayed = json!({
        "pass": 2,
        "interrupt": { "reason": "recovery_needs_review", "callNumber": 1 },
        "needsReview": call,
        "reason": "recovery_needs_review",
        "callNumber": 1,
        "__suspend": { "reason": "recovery_needs_review", "calls": [call],
                       "approvalIds": ["forged"], "inbox": { "send": ["forged"] } }
    });
    let mut spec = spec();
    spec["initialData"] = relayed.clone();
    spec["initialData"]["pass"] = json!(0);
    let host = Host::new([HostNodeReply::Update(relayed.to_string())]);
    let outcome = drive(&spec, &host, Entry::Start).await;

    assert_eq!(outcome["status"], "completed");
    assert!(host.asked()[0]["state"].get("__suspend").is_none());
    let mut kept = relayed;
    kept.as_object_mut().unwrap().remove("__suspend");
    assert_eq!(outcome["state"]["channels"], kept, "only ordinary channels");
}

/// ADR 0053 D1: a Rust node can hand a continuation over with its interrupt, a host node cannot. So
/// one kept under its id is not its own, and it does not read it.
#[tokio::test]
async fn a_host_node_neither_hands_a_continuation_over_nor_reads_one() {
    let relayed =
        json!({ "pass": 1, "__resume": "relayed", "__agentResume": { "send": "relayed" } });
    let host = Host::new([
        HostNodeReply::Update(relayed.to_string()),
        unsure(1),
        sent(2),
    ]);
    let stopped = drive(&spec(), &host, Entry::Start).await;
    assert_eq!(stopped["status"], "suspended");
    assert!(!stopped.to_string().contains("relayed"), "{stopped}");
    let mut state = stopped["state"].clone();
    state["channels"]["__agentResume"] = json!({ "send": "kept" });
    let done = resume(&spec(), &host, &state).await;
    assert_eq!(done["status"], "completed");
    for asked in &host.asked()[1..] {
        assert_eq!(asked["state"], json!({ "order": "o-1", "pass": 1 }));
    }

    for key in ["__resume", "__agentResume", "continuation", "patch"] {
        let mut interruption = json!({ "reason": "recovery_needs_review", "callNumber": 1 });
        interruption[key] = json!({ "send": "relayed" });
        let host = Host::new([HostNodeReply::Interrupt(interruption.to_string())]);
        let outcome = drive(&spec(), &host, Entry::Start).await;
        assert_eq!(outcome["status"], "failed", "{key}");
        assert!(!outcome.to_string().contains("relayed"), "{outcome}");
    }
}

fn plan(spec: &Value, state: &Value, previous: &Value) -> FilingPlan {
    let input = json!({ "graph": spec["graph"], "subgraphs": spec["subgraphs"], "state": state,
                        "previousState": previous });
    filing_plan(&serde_json::from_value::<FilingInput>(input).unwrap())
}

#[tokio::test]
async fn a_governed_host_files_nothing_for_the_stop_and_may_resume() {
    let mut spec = spec();
    spec["graph"]["entryNodeId"] = json!("review");
    let review = json!({ "id": "review", "type": "human-gate", "label": "review" });
    let nodes = spec["graph"]["nodes"].as_array_mut().unwrap();
    nodes.push(review);
    let approved = json!({ "id": "a", "from": "review", "to": "send", "type": "default" });
    spec["graph"]["edges"]
        .as_array_mut()
        .unwrap()
        .push(approved);

    let host = Host::new([unsure(1), sent(2)]);
    let mut waiting = drive(&spec, &host, Entry::Start).await["state"].clone();
    assert_eq!(plan(&spec, &waiting, &Value::Null).requests.len(), 1);
    waiting["channels"]["__approvalIds"] = json!(["approval-1"]);

    let stopped = resume(&spec, &host, &waiting).await["state"].clone();
    assert_eq!(stopped["status"], "suspended");
    assert_eq!(stopped["channels"]["__approvalIds"], json!([]));
    let plan = plan(&spec, &stopped, &waiting);
    assert_eq!((plan.requests.len(), plan.refusal), (0, None));
    let check = json!({ "graph": spec["graph"], "state": stopped, "approvals": {} });
    let check: ResumeCheckInput = serde_json::from_value(check).unwrap();
    assert_eq!(resume_problems(&check), Vec::<String>::new());

    let done = resume(&spec, &host, &stopped).await;
    assert_eq!(done["status"], "completed");
    let asked = host.asked();
    assert_eq!(asked[0]["state"]["__approvalIds"], json!(["approval-1"]));
    assert_eq!(asked[0], asked[1]);
}

/// Drives a governed run to its end. Gives what the host filed at each stop, every id being the
/// subject it was filed for.
async fn govern(spec: &Value, host: &Arc<Host>) -> Vec<Vec<String>> {
    let mut filed = Vec::new();
    let mut previous = Value::Null;
    let mut outcome = drive(spec, host, Entry::Start).await;
    while outcome["status"] == "suspended" {
        let mut state = outcome["state"].clone();
        let plan = plan(spec, &state, &previous);
        assert_eq!(plan.refusal, None);
        let requests = plan.requests.into_iter();
        let subjects: Vec<String> = requests
            .map(|request| request.subject.description)
            .collect();
        if plan.clear_approval_ids || !subjects.is_empty() {
            state["channels"]["__approvalIds"] = json!(subjects);
        }
        filed.push(subjects);
        outcome = resume(spec, host, &state).await;
        previous = state;
    }
    assert_eq!(outcome["status"], "completed");
    filed
}

/// An agent that asked for a gated tool and let the run go on: its output still lists the request.
fn with_an_unanswered_agent(graph: &mut Value) {
    graph["nodes"].as_array_mut().unwrap().push(json!({
        "id": "assistant", "type": "agent", "label": "assistant",
        "metadata": { "agent": { "toolNames": ["refund"] } }
    }));
}

fn unanswered() -> Value {
    json!({ "approvalRequests": [{ "subject": "tool:refund" }] })
}

#[tokio::test]
async fn the_stop_files_no_request_an_agent_left_behind() {
    let mut spec = spec();
    with_an_unanswered_agent(&mut spec["graph"]);
    spec["initialData"]["agentResult"] = unanswered();
    let host = Host::new([unsure(1), unsure(1), sent(2)]);
    let filed = govern(&spec, &host).await;

    assert_eq!(filed, [[""; 0]; 2], "nothing at either stop");
    let asked = host.asked();
    assert_eq!(asked.len(), 3);
    assert!(asked[0]["state"].get("__approvalIds").is_none());
    assert_eq!(asked[0], asked[1]);
    assert_eq!(asked[1], asked[2]);

    // Without a call, the reason alone is no such stop: the request is filed.
    let host = Host::new([unsure(1)]);
    let mut state = drive(&spec, &host, Entry::Start).await["state"].clone();
    assert!(plan(&spec, &state, &Value::Null).requests.is_empty());
    state["channels"]["__suspend"]["calls"] = json!([]);
    assert_eq!(plan(&spec, &state, &Value::Null).requests.len(), 1);
}

#[tokio::test]
async fn a_second_node_that_stops_reads_the_same_channels_at_each_entry() {
    let mut spec = spec();
    spec["graph"]["nodes"] = json!([
        { "id": "send", "type": "action", "label": "send" },
        { "id": "notify", "type": "action", "label": "notify" }
    ]);
    spec["graph"]["edges"] =
        json!([{ "id": "e", "from": "send", "to": "notify", "type": "default" }]);
    spec["hostNodeIds"] = json!(["send", "notify"]);
    let host = Host::new([unsure(1), sent(1), unsure(1), sent(2)]);
    let filed = govern(&spec, &host).await;

    assert_eq!(filed, [[""; 0]; 2]);
    let asked = host.asked();
    assert_eq!(asked[0], asked[1]);
    assert_eq!(asked[2]["nodeId"], "notify");
    assert_eq!(asked[2], asked[3]);
}

#[tokio::test]
async fn the_stop_of_a_child_run_is_not_refused_for_a_request_its_agent_left_behind() {
    let mut spec = spec();
    let mut child = spec["graph"].clone();
    child["id"] = json!("child");
    with_an_unanswered_agent(&mut child);
    spec["subgraphs"] = json!([child]);
    spec["graph"]["entryNodeId"] = json!("sub");
    spec["graph"]["nodes"] =
        json!([{ "id": "sub", "type": "subgraph", "label": "sub", "subgraphId": "child" }]);
    spec["graph"]["edges"] = json!([]);
    spec["initialData"]["agentResult"] = unanswered();
    let host = Host::new([unsure(1), unsure(1), sent(2)]);
    let filed = govern(&spec, &host).await;

    assert_eq!(filed, [[""; 0]; 2]);
    let asked = host.asked();
    assert_eq!(asked[0], asked[1]);
    assert_eq!(asked[1], asked[2]);
}

#[tokio::test]
async fn the_stop_still_files_the_gate_another_item_waits_at() {
    let mut spec = spec();
    let mut item = spec["graph"].clone();
    item["id"] = json!("item");
    let review = json!({ "id": "review", "type": "human-gate", "label": "review" });
    item["nodes"].as_array_mut().unwrap().push(review);
    item["edges"] = json!([{ "id": "e", "from": "send", "to": "review", "type": "default" }]);
    spec["subgraphs"] = json!([item]);
    spec["graph"]["entryNodeId"] = json!("each");
    spec["graph"]["nodes"] = json!([{
        "id": "each", "type": "subgraph", "label": "each", "subgraphId": "item",
        "mapSubgraph": { "overChannel": "items", "joinAt": "results" }
    }]);
    spec["graph"]["edges"] = json!([]);
    with_an_unanswered_agent(&mut spec["graph"]);
    spec["initialData"] = json!({ "items": [{ "n": 0 }, { "n": 1 }], "agentResult": unanswered() });
    // Item 0 is unsure twice, while item 1 waits at its gate, then passes it.
    let host = Host::new([unsure(1), sent(2), unsure(1), sent(2)]);
    let filed = govern(&spec, &host).await;

    assert_eq!(filed[0], ["gate:run:each:1:review"]);
    assert_eq!(filed[1], [""; 0]);
    // An ordinary wait again: the request the agent left is filed with the gate, as before.
    assert_eq!(filed[2], ["tool:refund", "gate:run:each:0:review"]);
    assert_eq!(filed.len(), 3);
}

#[tokio::test]
async fn the_stop_is_one_protected_transition() {
    for checkpoints in ["perNode", "entryAndOutcome"] {
        let mut spec = spec();
        spec["persistence"] = json!({
            "fence": { "rootRunId": "run", "epoch": 1 },
            "rootCursor": { "rootControlRevision": "control-1", "targetRevision": null },
            "childCursors": {}, "checkpoints": checkpoints, "approvalRecords": {}
        });
        let host = Host::new([unsure(1), unsure(1), sent(2)]);
        let mut entry = Entry::Start;
        for stop in [1, 2] {
            let outcome = run_protected(spec.to_string(), host.clone(), entry)
                .await
                .unwrap();
            assert_eq!(outcome["status"], "suspended", "{checkpoints}");
            let proposals = host.proposals.lock().unwrap();
            let last = proposals.last().unwrap();
            assert_eq!(last["checkpoint"]["graphState"], outcome["state"]);
            assert_eq!(last["gates"], json!([]));
            let announced = last["events"].as_array().unwrap().last().unwrap();
            assert_eq!(announced["type"], "run_suspended");
            assert_eq!(announced["reason"], "recovery_needs_review");
            let told = host.event_types();
            let stops = told.iter().filter(|kind| *kind == "run_suspended");
            assert_eq!(stops.count(), stop, "one for each stop");

            spec["state"] = outcome["state"].clone();
            let revision = proposals.len().to_string();
            spec["persistence"]["rootCursor"]["targetRevision"] = json!(revision);
            entry = Entry::Resume;
        }
        let done = run_protected(spec.to_string(), host.clone(), Entry::Resume)
            .await
            .unwrap();
        assert_eq!(done["status"], "completed");
        let asked = host.asked();
        assert_eq!(asked[0], asked[1]);
        assert_eq!(asked[1], asked[2]);
    }
}

/// A run recorded by the published 3.0.0 engine: `send` fails, is retried, runs a second pass, then
/// `wait` waits for a signal.
#[tokio::test]
async fn a_journal_recorded_by_3_0_0_replays_as_it_was() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/replay_journal_3_0_0.json")).unwrap();
    let mut spec = recorded["spec"].clone();
    spec["state"] = recorded["entryState"].clone();
    spec["replayJournal"] = json!(recorded["journal"].to_string());
    let host = Host::new([]);
    let entry = Entry::Replay {
        checkpoint_id: "entry".to_owned(),
    };
    let replayed = drive(&spec, &host, entry).await;

    assert_eq!(replayed.get("error"), None);
    assert!(
        host.asked().is_empty(),
        "a replay must never call a host node"
    );
    let expected = &recorded["outcome"];
    assert_eq!(replayed["status"], expected["status"]);
    for field in ["currentNodeId", "version", "channels"] {
        assert_eq!(replayed["state"][field], expected[field], "{field}");
    }
    let events = host.events.lock().unwrap();
    let expected = expected["events"].as_array().unwrap();
    assert_eq!(events.len(), expected.len());
    for (event, expected) in events.iter().zip(expected) {
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(&event[field], value, "{field} of {event}");
        }
    }
}
