//! Ailu graph-runtime (Rust).
//!
//! Execution engine over a validated `GraphDefinition` — the Rust port of
//! `@ailu-ai/graph-runtime`. The deterministic, checkpoint-after-every-node,
//! resumable run loop with human-gate suspension lives here.

#![forbid(unsafe_code)]

pub mod fan_out;
pub mod interfaces;
pub mod runtime;
mod transition;
pub mod types;
pub use fan_out::{FanOutLimits, FanOutLimitsError};

pub use interfaces::{
    sync_handler, BoxFuture, CallReference, CheckpointSink, Checkpointer, Clock, ConditionFn,
    ConditionRegistry, EventBus, EventObserver, FallibleConditionFn, InMemoryCheckpointer,
    InMemoryConditionRegistry, InMemoryEventBus, InMemoryNodeRegistry, Interrupt, NodeHandler,
    NodeOutput, NodeRegistry, RecordedClock, RecordingClock, SystemClock,
};
pub use runtime::{
    fan_out_items, logical_run_id, CancelCheck, GateRevision, GraphRuntime, RuntimeError,
    AGENT_RESUME_KEY, APPROVAL_IDS_CHANNEL, APPROVED_TOOLS_CHANNEL, GATE_REVISION, MAP_RESULTS_KEY,
    RECOVERY_NEEDS_REVIEW, RESUME_KEY, SIGNALS_KEY, SUBGRAPH_RUNS_KEY, SUBGRAPH_STATES_KEY,
    SUSPEND_META_KEY,
};
pub use transition::{
    AuthorityLossReason, TransitionBoundary, TransitionCursor, TransitionError, TransitionEvents,
    TransitionFuture, TransitionMode, TransitionReceipt, TransitionSink,
};
pub use types::{Checkpoint, CheckpointId, RunEvent};
