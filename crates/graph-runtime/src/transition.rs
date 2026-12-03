//! Awaited checkpoint and lifecycle boundaries for protected runs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use std::{future::Future, pin::Pin, sync::Mutex};

use crate::{Checkpoint, EventObserver, RunEvent};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransitionMode {
    PerNode,
    EntryAndOutcome,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthorityLossReason {
    Epoch,
    Deadline,
    Revision,
    Status,
}

impl std::fmt::Display for AuthorityLossReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Epoch => "epoch",
            Self::Deadline => "deadline",
            Self::Revision => "revision",
            Self::Status => "status",
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransitionCursor {
    pub root_control_revision: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub target_revision: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransitionReceipt {
    pub cursor: TransitionCursor,
    /// The original checkpoint document, including its exact wire shape.
    pub checkpoint: Value,
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum TransitionError {
    #[error("run authority lost: {0}")]
    AuthorityLost(AuthorityLossReason),
    #[error("transition already committed; an authorized read is required")]
    AlreadyCommitted(Box<TransitionReceipt>),
    #[error("invalid protected transition: {0}")]
    Protocol(String),
    #[error("protected transition storage failed: {0}")]
    Storage(String),
}

/// The checkpoint and the events made durable with it.
pub struct TransitionBoundary {
    pub checkpoint: Checkpoint,
    pub events: Vec<RunEvent>,
}

pub type TransitionFuture =
    Pin<Box<dyn Future<Output = Result<TransitionBoundary, TransitionError>> + Send>>;

/// Returns the authoritative checkpoint and events after the complete boundary commits.
pub trait TransitionSink: Send + Sync {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture;
}

/// Staging shared by the runtime and its handlers for one protected invocation.
pub struct TransitionEvents {
    pub(crate) pending: Mutex<Vec<PendingEvent>>,
    pub(crate) observer: EventObserver,
}

impl TransitionEvents {
    pub fn new(observer: EventObserver) -> Self {
        Self {
            pending: Mutex::default(),
            observer,
        }
    }

    /// Stage an observation for delivery after its run's boundary commits.
    pub fn stage_observation(&self, event: RunEvent) {
        self.push(event, EventDelivery::ObserverOnly);
    }

    pub(crate) fn push(&self, event: RunEvent, delivery: EventDelivery) {
        self.pending
            .lock()
            .expect("pending events mutex poisoned")
            .push(PendingEvent { event, delivery });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventDelivery {
    Durable,
    Deferred,
    ObserverOnly,
}

pub(crate) struct PendingEvent {
    pub(crate) event: RunEvent,
    pub(crate) delivery: EventDelivery,
}
