//! The bridge is the only guard of a revision's lineage: it files the gate's round and parent
//! from the checkpoint, and refuses a resume whose stored request disagrees or may not return
//! to the producer (ADR 0062).

use ailu_runtime_bridge::catalog_approvals::{
    filing_plan, resume_problems, FilingInput, ResumeCheckInput,
};
use serde_json::{json, Value};

fn graph() -> Value {
    json!({
        "id": "g", "version": "1", "name": "g", "channels": {}, "entryNodeId": "draft",
        "nodes": [
            { "id": "draft", "type": "action", "label": "draft" },
            { "id": "review", "type": "human-gate", "label": "review", "producer": "draft" }
        ],
        "edges": [{ "id": "e", "from": "draft", "to": "review", "type": "default" }]
    })
}

fn suspended(current: &str, channels: Value) -> Value {
    json!({ "runId": "run-1", "graphId": "g", "currentNodeId": current, "status": "suspended",
            "channels": channels, "version": 1, "createdAt": "0", "updatedAt": "0" })
}

fn gate_record(status: &str) -> Value {
    json!({ "status": status, "subject": { "description": "gate:review" },
            "runId": "run-1", "nodeId": "review", "requestedBy": "review",
            "resolvedBy": "reviewer", "producer": "draft" })
}

fn problems(graph: Value, state: Value, approvals: Value) -> Vec<String> {
    resume_problems(
        &serde_json::from_value::<ResumeCheckInput>(json!({
            "graph": graph, "state": state, "approvals": approvals
        }))
        .unwrap(),
    )
}

fn plan(graph: Value, subgraphs: Option<Vec<Value>>, state: Value) -> Vec<Value> {
    let plan = filing_plan(&FilingInput {
        graph,
        subgraphs,
        state,
        previous_state: None,
    });
    assert_eq!(plan.refusal, None);
    plan.requests
        .iter()
        .map(|request| serde_json::to_value(request).unwrap())
        .collect()
}

#[test]
fn a_revision_of_another_gate_is_not_this_gates_lineage() {
    let revision = |gate: &str| {
        suspended(
            "review",
            json!({ "__approvalIds": ["g2"],
                    "__gateRevision": { "nodeId": gate, "supersedesApprovalId": "g1", "changeRound": 2 } }),
        )
    };
    // A state still to file: its ids are not stashed yet.
    let unfiled = |gate: &str| {
        let mut state = revision(gate);
        state["channels"]
            .as_object_mut()
            .unwrap()
            .remove("__approvalIds");
        state
    };
    let filed = plan(graph(), None, unfiled("review"));
    assert_eq!(filed[0]["supersedesApprovalId"], "g1");
    assert_eq!(filed[0]["changeRound"], 2);
    assert_eq!(filed[0]["producer"], "draft");

    let filed = plan(graph(), None, unfiled("elsewhere"));
    assert!(filed[0].get("supersedesApprovalId").is_none());
    assert!(filed[0].get("changeRound").is_none());

    // The same stale revision does not become the lineage the store must confirm.
    let mut stored = gate_record("approved");
    assert!(problems(
        graph(),
        revision("elsewhere"),
        json!({ "g2": stored.clone() })
    )
    .is_empty());
    stored["supersedesApprovalId"] = json!("g1");
    stored["changeRound"] = json!(2);
    assert_eq!(
        problems(graph(), revision("elsewhere"), json!({ "g2": stored })),
        vec!["request g2 has inconsistent revision history"]
    );
}

#[test]
fn an_initial_approval_is_round_zero_and_only_as_a_number() {
    let state = suspended("review", json!({ "__approvalIds": ["g1"] }));
    let resume = |round: Value| {
        let mut record = gate_record("approved");
        record["changeRound"] = round;
        problems(graph(), state.clone(), json!({ "g1": record }))
    };
    assert!(resume(json!(0)).is_empty());
    assert!(resume(json!(null)).is_empty());
    for wrong in [json!(1), json!("0")] {
        assert_eq!(
            resume(wrong),
            vec!["request g1 has inconsistent revision history"]
        );
    }
}

#[test]
fn a_gate_goes_back_to_its_producer_for_three_rounds_only() {
    let resume = |round: u8| {
        let (channels, lineage) = if round == 0 {
            (json!({ "__approvalIds": ["g"] }), None)
        } else {
            (
                json!({ "__approvalIds": ["g"],
                        "__gateRevision": { "nodeId": "review",
                            "supersedesApprovalId": "prev", "changeRound": round } }),
                Some("prev"),
            )
        };
        let mut record = gate_record("changes_requested");
        record["changeRequest"] = json!("Add the totals.");
        record["changeRound"] = json!(round);
        if let Some(parent) = lineage {
            record["supersedesApprovalId"] = json!(parent);
        }
        problems(
            graph(),
            suspended("review", channels),
            json!({ "g": record }),
        )
    };
    for round in 0..3 {
        assert!(resume(round).is_empty(), "round {round} may go back");
    }
    assert_eq!(
        resume(3),
        vec!["request g (gate:review) cannot return to its producer"]
    );
}

#[test]
fn a_gate_is_sent_back_by_a_named_other_reviewer_with_a_bounded_comment() {
    let resume = |edit: &dyn Fn(&mut Value)| {
        let mut record = gate_record("changes_requested");
        record["changeRequest"] = json!("Add the totals.");
        edit(&mut record);
        problems(
            graph(),
            suspended("review", json!({ "__approvalIds": ["g"] })),
            json!({ "g": record }),
        )
    };
    let refused = vec!["request g (gate:review) cannot return to its producer".to_owned()];
    assert!(resume(&|_| {}).is_empty());
    // The reviewer must be named, and not the gate itself.
    assert_eq!(
        resume(&|r| {
            r.as_object_mut().unwrap().remove("resolvedBy");
        }),
        refused
    );
    assert_eq!(resume(&|r| r["resolvedBy"] = json!("  ")), refused);
    assert_eq!(resume(&|r| r["resolvedBy"] = json!("review")), refused);
    // The comment must say something, within 500 characters (not bytes).
    assert_eq!(
        resume(&|r| {
            r.as_object_mut().unwrap().remove("changeRequest");
        }),
        refused
    );
    assert_eq!(resume(&|r| r["changeRequest"] = json!("  \n ")), refused);
    assert!(resume(&|r| r["changeRequest"] = json!("é".repeat(500))).is_empty());
    assert_eq!(
        resume(&|r| r["changeRequest"] = json!("é".repeat(501))),
        refused
    );
    // The store's producer must be the one the checkpoint's graph declares.
    assert_eq!(resume(&|r| r["producer"] = json!("other")), refused);
    assert_eq!(
        resume(&|r| {
            r.as_object_mut().unwrap().remove("producer");
        }),
        refused
    );
}

#[test]
fn a_gate_sent_back_alongside_another_pending_request_is_refused() {
    let graph = json!({
        "id": "g", "version": "1", "name": "g", "channels": {}, "entryNodeId": "assistant",
        "nodes": [
            { "id": "assistant", "type": "agent", "label": "assistant",
              "metadata": { "agent": { "toolNames": ["refund"], "suspendForApproval": true } } },
            { "id": "review", "type": "human-gate", "label": "review", "producer": "assistant" }
        ],
        "edges": [{ "id": "e", "from": "assistant", "to": "review", "type": "default" }]
    });
    let state = suspended(
        "review",
        json!({ "__approvalIds": ["t", "g"],
                "agentResult": { "approvalRequests": [{ "subject": "tool:refund" }] } }),
    );
    let mut gate = gate_record("changes_requested");
    gate["producer"] = json!("assistant");
    gate["changeRequest"] = json!("Add the totals.");
    let tool = json!({ "status": "approved", "subject": { "description": "tool:refund" },
        "runId": "run-1", "nodeId": "assistant", "requestedBy": "assistant", "resolvedBy": "alice" });
    assert_eq!(
        problems(graph, state, json!({ "t": tool, "g": gate })),
        vec!["request g (gate:review) cannot return to its producer"]
    );
}

#[test]
fn a_child_gate_never_returns_to_a_producer() {
    let child = json!({ "id": "child", "version": "1", "name": "child", "channels": {},
        "entryNodeId": "draft",
        "nodes": [{ "id": "draft", "type": "action", "label": "draft" },
                  { "id": "review", "type": "human-gate", "label": "review", "producer": "draft" }],
        "edges": [{ "id": "e", "from": "draft", "to": "review", "type": "default" }] });
    let parent = json!({ "id": "g", "version": "1", "name": "g", "channels": {},
        "entryNodeId": "sub",
        "nodes": [{ "id": "sub", "type": "subgraph", "label": "sub", "subgraphId": "child" }],
        "edges": [] });
    let state = suspended(
        "sub",
        json!({ "__approvalIds": ["c"], "__subgraphStates": { "run-1:sub": {
            "runId": "run-1:sub", "graphId": "child", "currentNodeId": "review",
            "status": "suspended", "channels": {}, "version": 1,
            "createdAt": "0", "updatedAt": "0" } } }),
    );
    let mut unfiled = state.clone();
    unfiled["channels"]
        .as_object_mut()
        .unwrap()
        .remove("__approvalIds");
    let filed = plan(parent.clone(), Some(vec![child.clone()]), unfiled);
    assert_eq!(filed[0]["nodeId"], "run-1:sub:review");
    assert!(filed[0].get("producer").is_none());

    let record = json!({ "status": "changes_requested",
        "subject": { "description": "gate:run-1:sub:review" },
        "runId": "run-1:sub", "nodeId": "run-1:sub:review", "requestedBy": "run-1:sub:review",
        "resolvedBy": "reviewer", "producer": "draft", "changeRequest": "Add the totals." });
    let check = resume_problems(
        &serde_json::from_value::<ResumeCheckInput>(json!({
            "graph": parent, "subgraphs": [child], "state": state, "approvals": { "c": record }
        }))
        .unwrap(),
    );
    assert_eq!(
        check,
        vec!["request c (gate:run-1:sub:review) cannot return to its producer"]
    );
}
