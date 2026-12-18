//! The approval engine: file requests, resolve them (no self-approval), query.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use ailu_graph_core::{NodeId, RunId};
use serde_json::Value;

use crate::error::ApprovalError;
use crate::types::{ApprovalId, ApprovalRequest, ApprovalStatus};

pub(crate) fn now_string() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        .to_string()
}

pub struct RequestApprovalParams {
    pub run_id: RunId,
    pub node_id: NodeId,
    pub requested_by: String,
    pub subject: Value,
    pub producer: Option<NodeId>,
    pub supersedes_approval_id: Option<ApprovalId>,
    pub change_round: u8,
}

pub trait ApprovalEngine {
    /// Assign an opaque ID distinct from the parent. For a revision, persist the parent and
    /// round and return the same successor on retries, even after resolution (ADR 0062).
    fn request(&self, params: RequestApprovalParams) -> ApprovalRequest;
    fn approve(&self, id: &ApprovalId, resolved_by: &str)
        -> Result<ApprovalRequest, ApprovalError>;
    fn reject(
        &self,
        id: &ApprovalId,
        resolved_by: &str,
        reason: &str,
    ) -> Result<ApprovalRequest, ApprovalError>;
    /// Return a human gate proposal to its producer with `comment` (ADR 0062): resolved as
    /// `changes_requested`, by another principal than the requester, with a non-blank comment.
    /// Adapters without revision support leave the approval pending.
    fn request_changes(
        &self,
        _id: &ApprovalId,
        _resolved_by: &str,
        _comment: &str,
    ) -> Result<ApprovalRequest, ApprovalError> {
        Err(ApprovalError::ChangesUnsupported)
    }
    fn get_pending(&self, run_id: Option<&RunId>) -> Vec<ApprovalRequest>;
    fn get_by_id(&self, id: &ApprovalId) -> Option<ApprovalRequest>;
}

#[derive(Default)]
pub struct InMemoryApprovalEngine {
    approvals: RefCell<HashMap<String, ApprovalRequest>>,
    seq: Cell<u64>,
}

impl InMemoryApprovalEngine {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_can_resolve(
        request: &ApprovalRequest,
        resolved_by: &str,
    ) -> Result<(), ApprovalError> {
        if request.status != ApprovalStatus::Pending {
            return Err(ApprovalError::AlreadyResolved(request.id.0.clone()));
        }
        // An agent never approves its own request — the resolver must be a different
        // principal. This is the core governance invariant.
        if request.requested_by == resolved_by {
            return Err(ApprovalError::SelfApproval(request.id.0.clone()));
        }
        Ok(())
    }
}

impl ApprovalEngine for InMemoryApprovalEngine {
    fn request(&self, params: RequestApprovalParams) -> ApprovalRequest {
        let n = self.seq.get();
        self.seq.set(n + 1);
        let id = params.supersedes_approval_id.as_ref().map_or_else(
            || ApprovalId(format!("approval-{n}")),
            |previous| ApprovalId(format!("{}:revision", previous.0)),
        );
        if let Some(existing) = self.get_by_id(&id) {
            return existing;
        }
        let request = ApprovalRequest {
            id,
            producer: params.producer,
            supersedes_approval_id: params.supersedes_approval_id,
            change_round: params.change_round,
            run_id: params.run_id,
            node_id: params.node_id,
            requested_by: params.requested_by,
            subject: params.subject,
            status: ApprovalStatus::Pending,
            resolved_by: None,
            resolved_at: None,
            rejection_reason: None,
            change_request: None,
            created_at: now_string(),
        };
        self.approvals
            .borrow_mut()
            .insert(request.id.0.clone(), request.clone());
        request
    }

    fn approve(
        &self,
        id: &ApprovalId,
        resolved_by: &str,
    ) -> Result<ApprovalRequest, ApprovalError> {
        let mut approvals = self.approvals.borrow_mut();
        let request = approvals
            .get(id.0.as_str())
            .ok_or_else(|| ApprovalError::NotFound(id.0.clone()))?
            .clone();
        Self::ensure_can_resolve(&request, resolved_by)?;
        let resolved = ApprovalRequest {
            status: ApprovalStatus::Approved,
            resolved_by: Some(resolved_by.to_owned()),
            resolved_at: Some(now_string()),
            rejection_reason: None,
            ..request
        };
        approvals.insert(id.0.clone(), resolved.clone());
        Ok(resolved)
    }

    fn reject(
        &self,
        id: &ApprovalId,
        resolved_by: &str,
        reason: &str,
    ) -> Result<ApprovalRequest, ApprovalError> {
        let mut approvals = self.approvals.borrow_mut();
        let request = approvals
            .get(id.0.as_str())
            .ok_or_else(|| ApprovalError::NotFound(id.0.clone()))?
            .clone();
        Self::ensure_can_resolve(&request, resolved_by)?;
        let resolved = ApprovalRequest {
            status: ApprovalStatus::Rejected,
            resolved_by: Some(resolved_by.to_owned()),
            resolved_at: Some(now_string()),
            rejection_reason: Some(reason.to_owned()),
            ..request
        };
        approvals.insert(id.0.clone(), resolved.clone());
        Ok(resolved)
    }

    fn request_changes(
        &self,
        id: &ApprovalId,
        resolved_by: &str,
        comment: &str,
    ) -> Result<ApprovalRequest, ApprovalError> {
        let mut approvals = self.approvals.borrow_mut();
        let request = approvals
            .get(id.0.as_str())
            .ok_or_else(|| ApprovalError::NotFound(id.0.clone()))?
            .clone();
        Self::ensure_can_resolve(&request, resolved_by)?;
        let gate = request.subject["description"]
            .as_str()
            .is_some_and(|s| s.starts_with("gate:"));
        if resolved_by.trim().is_empty()
            || comment.trim().is_empty()
            || comment.chars().count() > 500
            || !gate
            || request.producer.is_none()
            || request.change_round >= 3
        {
            return Err(ApprovalError::InvalidChangeRequest(id.0.clone()));
        }
        let resolved = ApprovalRequest {
            status: ApprovalStatus::ChangesRequested,
            resolved_by: Some(resolved_by.to_owned()),
            resolved_at: Some(now_string()),
            rejection_reason: None,
            change_request: Some(comment.to_owned()),
            ..request
        };
        approvals.insert(id.0.clone(), resolved.clone());
        Ok(resolved)
    }

    fn get_pending(&self, run_id: Option<&RunId>) -> Vec<ApprovalRequest> {
        self.approvals
            .borrow()
            .values()
            .filter(|request| request.status == ApprovalStatus::Pending)
            .filter(|request| run_id.map(|id| &request.run_id == id).unwrap_or(true))
            .cloned()
            .collect()
    }

    fn get_by_id(&self, id: &ApprovalId) -> Option<ApprovalRequest> {
        self.approvals.borrow().get(id.0.as_str()).cloned()
    }
}

#[cfg(test)]
mod tests {
    use ailu_graph_core::{NodeId, RunId};
    use serde_json::json;

    use super::*;

    fn params() -> RequestApprovalParams {
        RequestApprovalParams {
            run_id: RunId::from("run-1"),
            node_id: NodeId::from("assistant"),
            requested_by: "assistant".to_owned(),
            subject: json!({ "description": "tool:refund" }),
            producer: None,
            supersedes_approval_id: None,
            change_round: 0,
        }
    }

    #[test]
    fn legacy_engine_declines_changes_and_keeps_the_gate_pending() {
        struct Legacy(InMemoryApprovalEngine);
        impl ApprovalEngine for Legacy {
            fn request(&self, params: RequestApprovalParams) -> ApprovalRequest {
                self.0.request(params)
            }
            fn approve(&self, id: &ApprovalId, by: &str) -> Result<ApprovalRequest, ApprovalError> {
                self.0.approve(id, by)
            }
            fn reject(
                &self,
                id: &ApprovalId,
                by: &str,
                reason: &str,
            ) -> Result<ApprovalRequest, ApprovalError> {
                self.0.reject(id, by, reason)
            }
            fn get_pending(&self, run: Option<&RunId>) -> Vec<ApprovalRequest> {
                self.0.get_pending(run)
            }
            fn get_by_id(&self, id: &ApprovalId) -> Option<ApprovalRequest> {
                self.0.get_by_id(id)
            }
        }

        let engine = Legacy(InMemoryApprovalEngine::new());
        let gate = engine.request(gate_params());
        assert_eq!(
            engine.request_changes(&gate.id, "reviewer", "revise"),
            Err(ApprovalError::ChangesUnsupported)
        );
        assert_eq!(engine.get_pending(None), vec![gate]);
    }

    #[test]
    fn null_round_deserializes_as_zero() {
        let request = InMemoryApprovalEngine::new().request(params());
        let mut wire = json!(request);
        wire["changeRound"] = Value::Null;
        assert_eq!(
            serde_json::from_value::<ApprovalRequest>(wire).unwrap(),
            request
        );
    }

    #[test]
    fn a_tool_stays_pending_when_a_reviewer_requests_changes() {
        let engine = InMemoryApprovalEngine::new();
        let tool = engine.request(RequestApprovalParams {
            producer: Some(NodeId::from("draft")),
            ..params()
        });
        assert!(matches!(
            engine.request_changes(&tool.id, "reviewer", "revise"),
            Err(ApprovalError::InvalidChangeRequest(_))
        ));
        assert_eq!(engine.get_pending(None), vec![tool]);
    }

    #[test]
    fn a_gate_without_a_producer_stays_pending() {
        let engine = InMemoryApprovalEngine::new();
        let gate = engine.request(RequestApprovalParams {
            subject: json!({"description": "gate:assistant"}),
            ..params()
        });
        assert!(matches!(
            engine.request_changes(&gate.id, "reviewer", "revise"),
            Err(ApprovalError::InvalidChangeRequest(_))
        ));
        assert_eq!(engine.get_pending(None), vec![gate]);
    }

    #[test]
    fn files_and_lists_pending_requests() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(params());
        assert_eq!(request.status, ApprovalStatus::Pending);
        assert_eq!(engine.get_pending(Some(&RunId::from("run-1"))).len(), 1);
        assert_eq!(engine.get_pending(Some(&RunId::from("other"))).len(), 0);
    }

    #[test]
    fn approves_when_resolved_by_a_different_principal() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(params());
        let resolved = engine.approve(&request.id, "alice").unwrap();
        assert_eq!(resolved.status, ApprovalStatus::Approved);
        assert_eq!(resolved.resolved_by.as_deref(), Some("alice"));
        assert!(resolved.resolved_at.is_some());
        assert!(engine.get_pending(None).is_empty());
    }

    #[test]
    fn rejects_with_the_reason_when_resolved_by_a_different_principal() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(params());
        let resolved = engine
            .reject(&request.id, "bob", "Amount too high.")
            .unwrap();
        assert_eq!(resolved.status, ApprovalStatus::Rejected);
        assert_eq!(resolved.resolved_by.as_deref(), Some("bob"));
        assert_eq!(
            resolved.rejection_reason.as_deref(),
            Some("Amount too high.")
        );
        assert_eq!(engine.get_by_id(&request.id), Some(resolved));
        assert!(engine.get_pending(None).is_empty());
    }

    #[test]
    fn each_request_gets_its_own_id() {
        let engine = InMemoryApprovalEngine::new();
        let first = engine.request(params());
        let second = engine.request(params());
        assert_ne!(first.id, second.id);
        assert_eq!(engine.get_pending(None).len(), 2);
    }

    #[test]
    fn a_resolved_request_reports_already_resolved_even_to_its_requester() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(params());
        engine.approve(&request.id, "alice").unwrap();
        assert_eq!(
            engine.approve(&request.id, "assistant"),
            Err(ApprovalError::AlreadyResolved(request.id.0.clone()))
        );
    }

    #[test]
    fn a_revision_returns_one_successor_that_keeps_its_parent_and_round() {
        let engine = InMemoryApprovalEngine::new();
        let parent = engine.request(gate_params());
        let revision = || RequestApprovalParams {
            supersedes_approval_id: Some(parent.id.clone()),
            change_round: 1,
            ..gate_params()
        };
        let successor = engine.request(revision());
        assert_eq!(successor.id.0, format!("{}:revision", parent.id.0));
        assert_eq!(successor.supersedes_approval_id, Some(parent.id.clone()));
        assert_eq!(successor.change_round, 1);
        let approved = engine.approve(&successor.id, "alice").unwrap();
        // A retry after resolution gets the resolved successor back, not a new pending one.
        assert_eq!(engine.request(revision()), approved);
        assert_eq!(engine.get_pending(None), vec![parent]);
    }

    #[test]
    fn a_gate_takes_change_requests_until_its_third_round() {
        let engine = InMemoryApprovalEngine::new();
        let second = engine.request(RequestApprovalParams {
            change_round: 2,
            ..gate_params()
        });
        assert!(engine
            .request_changes(&second.id, "alice", "Again.")
            .is_ok());
        let third = engine.request(RequestApprovalParams {
            change_round: 3,
            ..gate_params()
        });
        assert_eq!(
            engine.request_changes(&third.id, "alice", "Again."),
            Err(ApprovalError::InvalidChangeRequest(third.id.0.clone()))
        );
        assert_eq!(engine.get_pending(None), vec![third]);
    }

    #[test]
    fn a_change_request_comment_counts_characters_up_to_500() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(gate_params());
        // 500 characters, 1000 bytes in UTF-8.
        let comment = "é".repeat(500);
        let resolved = engine
            .request_changes(&request.id, "alice", &comment)
            .unwrap();
        assert_eq!(resolved.change_request, Some(comment));
    }

    #[test]
    fn only_a_gate_prefix_marks_a_gate() {
        let engine = InMemoryApprovalEngine::new();
        let tool = engine.request(RequestApprovalParams {
            subject: json!({"description": "tool:gate:refund"}),
            ..gate_params()
        });
        assert_eq!(
            engine.request_changes(&tool.id, "alice", "revise"),
            Err(ApprovalError::InvalidChangeRequest(tool.id.0.clone()))
        );
        assert_eq!(engine.get_pending(None), vec![tool]);
    }

    #[test]
    fn forbids_self_approval() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(params());
        // requested_by == "assistant"
        assert_eq!(
            engine.approve(&request.id, "assistant"),
            Err(ApprovalError::SelfApproval(request.id.0.clone()))
        );
    }

    #[test]
    fn rejects_unknown_and_double_resolution() {
        let engine = InMemoryApprovalEngine::new();
        assert!(matches!(
            engine.approve(&ApprovalId("nope".to_owned()), "alice"),
            Err(ApprovalError::NotFound(_))
        ));
        let request = engine.request(params());
        engine.approve(&request.id, "alice").unwrap();
        assert!(matches!(
            engine.reject(&request.id, "bob", "too late"),
            Err(ApprovalError::AlreadyResolved(_))
        ));
    }

    fn gate_params() -> RequestApprovalParams {
        RequestApprovalParams {
            subject: json!({"description": "gate:assistant"}),
            producer: Some(NodeId::from("draft")),
            ..params()
        }
    }

    #[test]
    fn requests_changes_with_a_comment_and_resolves_the_request() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(gate_params());
        let resolved = engine
            .request_changes(&request.id, "alice", "Refund 40, not 400.")
            .unwrap();
        assert_eq!(resolved.status, ApprovalStatus::ChangesRequested);
        assert_eq!(resolved.resolved_by.as_deref(), Some("alice"));
        assert_eq!(
            resolved.change_request.as_deref(),
            Some("Refund 40, not 400.")
        );
        assert_eq!(resolved.rejection_reason, None);
        assert!(engine.get_pending(None).is_empty());
        assert!(matches!(
            engine.approve(&request.id, "bob"),
            Err(ApprovalError::AlreadyResolved(_))
        ));
    }

    #[test]
    fn a_change_request_needs_a_comment_and_another_principal() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(gate_params());
        assert_eq!(
            engine.request_changes(&request.id, "alice", "   "),
            Err(ApprovalError::InvalidChangeRequest(request.id.0.clone()))
        );
        assert_eq!(
            engine.request_changes(&request.id, "alice", &"x".repeat(501)),
            Err(ApprovalError::InvalidChangeRequest(request.id.0.clone()))
        );
        assert_eq!(
            engine.request_changes(&request.id, "   ", "Smaller amount."),
            Err(ApprovalError::InvalidChangeRequest(request.id.0.clone()))
        );
        assert_eq!(
            engine.request_changes(&request.id, "assistant", "Smaller amount."),
            Err(ApprovalError::SelfApproval(request.id.0.clone()))
        );
        assert_eq!(engine.get_pending(None).len(), 1);
    }

    #[test]
    fn the_status_reads_and_writes_as_changes_requested() {
        let engine = InMemoryApprovalEngine::new();
        let request = engine.request(gate_params());
        let resolved = engine
            .request_changes(&request.id, "alice", "Smaller amount.")
            .unwrap();
        let wire = serde_json::to_value(&resolved).unwrap();
        assert_eq!(wire["status"], "changes_requested");
        assert_eq!(wire["changeRequest"], "Smaller amount.");
        let back: ApprovalRequest = serde_json::from_value(wire).unwrap();
        assert_eq!(back, resolved);
    }
}
