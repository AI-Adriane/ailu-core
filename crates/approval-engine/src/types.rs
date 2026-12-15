//! Approval domain types.

use ailu_graph_core::{NodeId, RunId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    /// The reviewer sent the action back to the agent with a comment (ADR 0062): the request is
    /// resolved, nothing ran, and the agent may propose again.
    #[serde(rename = "changes_requested")]
    ChangesRequested,
}

/// A request for human approval, filed by an agent/node. `subject` is free-form
/// (e.g. `{ "description": "tool:refund" }`), mirroring the TS model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: ApprovalId,
    pub run_id: RunId,
    pub node_id: NodeId,
    pub requested_by: String,
    pub subject: Value,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_approval_id: Option<ApprovalId>,
    #[serde(default)]
    pub change_round: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
    /// What the reviewer asked to change, set only when `status` is `changes_requested`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_request: Option<String>,
    pub created_at: String,
}
