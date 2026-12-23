//! `GraphRuntime` — the deterministic executor. Honours the core contract: checkpoint
//! after every node, emit a lifecycle event per transition, and suspend cleanly on a
//! human gate so the run resumes from the latest checkpoint.
//!
//! Node execution is **async** (handlers return a future), so handlers can do real
//! I/O — LLM calls, tools — once the agent crates land. Covered: start / resume /
//! suspend, default + conditional edges, channel reducers, DynamicInterrupt +
//! `update_state`, fan-out → join (branches run CONCURRENTLY off a shared
//! pre-fan-out snapshot, updates merged in declared order — deterministic; see
//! ADR 0015), recursion limit, retries (`retryPolicy` —
//! backoff *timing* is deferred: the crate stays async-runtime-agnostic with no
//! timer dependency, so `backoffMs` round-trips but no sleep happens between
//! attempts), time-travel (`checkpoints` / `replay_from`), subgraphs (a
//! `subgraph`-type node runs a registered child graph, sharing this runtime's
//! registries / checkpointer / event bus; child suspension propagates to the
//! parent and a parent resume re-attaches to the child — see `execute_subgraph`),
//! and live event observation via `on_event` (the TS `stream()` modes stay
//! deferred; embedders build them on top of this callback).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Default cap on node executions per run when the graph declares no `recursionLimit`.
const DEFAULT_RECURSION_LIMIT: u64 = 1000;

/// Channel key holding the per-node child run ids of subgraph nodes
/// (`{ <nodeId>: <childRunId> }`). Mirrors the TS `SUBGRAPH_RUNS_KEY`. Lets a
/// resumed parent re-attach to the SAME suspended child run instead of starting
/// a fresh one.
pub const SUBGRAPH_RUNS_KEY: &str = "__subgraphRuns";

/// Channel key holding the reason a run is suspended, with any durable-timer /
/// signal-wait metadata: `{ reason, wakeAt?, awaitingSignal? }`. `reason` is one of
/// `"human-gate" | "interrupt" | "timer" | "signal"`. The control-plane scheduler
/// reads `wakeAt` to know when to resume a timer; `awaitingSignal` names the signal a
/// `resume_with_signal` must deliver. Cleared on resume. A [`RECOVERY_NEEDS_REVIEW`] wait
/// keeps `{ reason, calls, injected?, approvalIds?, previous? }` instead: the state saved
/// when a run is resumed, or cancelled before the node runs, still names its calls here.
pub const SUSPEND_META_KEY: &str = "__suspend";

/// The reason of a run stopped by a node that does not know whether a call it made took effect
/// (ADR 0063). Under [`SUSPEND_META_KEY`], `calls` holds each [`CallReference`] to settle, own or
/// from a child run; `injected`, `approvalIds` and `previous` hold what the resume puts back so the
/// node reads what it read the first time.
pub const RECOVERY_NEEDS_REVIEW: &str = "recovery_needs_review";

/// Channel holding delivered external-signal payloads, keyed by signal name
/// (`{ <signalName>: <payload> }`). A node that waited on a signal reads its payload
/// here after [`GraphRuntime::resume_with_signal`].
pub const SIGNALS_KEY: &str = "__signals";

/// Reserved channel exposing a [`GraphRuntime::send`]-injected input to a node handler
/// for the current execution only. It joins no channel, but a node that stops its run on a call
/// keeps it in `__suspend.injected` (ADR 0063). The dynamic-message /
/// map-reduce primitive: pre-queue inputs for a node, each execution consumes the next one.
const INJECTED_KEY: &str = "__injected";

/// Channel key holding the suspended child snapshots of subgraph nodes
/// (`{ <childRunId>: <GraphState> }`). The parent state carries them so a resume on a
/// FRESH runtime (each napi call rebuilds the checkpointer) can re-seed the child and
/// re-attach to it, instead of restarting the child from scratch. Cleared once the
/// child completes. In-process runs (CLI, tests) don't need it — the shared
/// checkpointer already holds the child — but writing it is harmless there.
pub const SUBGRAPH_STATES_KEY: &str = "__subgraphStates";

/// Channel holding the join element of each `mapSubgraph` item that finished while a sibling still
/// waits (ADR 0045 rev. 1 R4): `{ <itemRunId>: { "itemHash": <hex>, "result": <element> } }`. It
/// is written in the same mutation as the node's suspension (or cancellation), so the resume that
/// re-enters the node reuses the element instead of running the item again — its gate is not asked
/// twice, its steps do not run twice. The node's entries are dropped when it completes, the whole
/// channel when the run completes or fails — not when it is cancelled, since a cancelled run can
/// be resumed (ADR 0044). Engine-owned, and hidden from every node handler and named condition,
/// nested child states included ([`handler_view`]).
pub const MAP_RESULTS_KEY: &str = "__mapResults";

/// Channel holding the continuation each interrupted node handed over (ADR 0053 D1): `{ <nodeId>:
/// <continuation> }`, for an agent its conversation and the call it stopped at. It is written in
/// the mutation of the interrupt ([`crate::NodeOutput::with_continuation`]), and its node reads it
/// under [`RESUME_KEY`]. A node's entry is dropped in the mutation that ends the node, or by its
/// next interrupt; the whole channel when the run completes, child states included. A cancelled or
/// failed run keeps it, since it can be resumed (ADR 0044). Engine-owned, hidden from every node
/// handler and named condition ([`handler_view`]), and masked in events ([`mask_no_log`]).
pub const AGENT_RESUME_KEY: &str = "__agentResume";

/// Reserved channel giving a node its own continuation back (ADR 0053 D1), for the current
/// execution only. Like [`INJECTED_KEY`], it is a copy for the call, made for each attempt and
/// never kept. A channel of that name found in a state is not one: it is dropped or hidden.
pub const RESUME_KEY: &str = "__resume";

/// Engine-owned channels no node handler receives (ADR 0045 rev. 1 N3; ADR 0053 D1): they can be
/// large and personal (a finished item's whole result, an agent's transcript), and an agent's seed
/// serializes the state it is given.
const HIDDEN_FROM_HANDLERS: &[&str] =
    &[MAP_RESULTS_KEY, AGENT_RESUME_KEY, RESUME_KEY, GATE_REVISION];

/// Channel holding the human-granted tool approvals an agent node checks before running a
/// gated tool (re-exported by `ailu-agents-core`). Written only through the control plane's
/// validated approve/resume path or [`GraphRuntime::update_state`].
pub const APPROVED_TOOLS_CHANNEL: &str = "__approvedTools";

pub const GATE_REVISION: &str = "__gateRevision";
const HUMAN_FEEDBACK: &str = "humanFeedback";

/// A decision validated against the suspended gate by the catalog bridge.
pub struct GateRevision {
    pub approval_id: String,
    pub change_round: u8,
    pub comment: String,
}

/// Request IDs written by a governed host after filing the current suspension.
pub const APPROVAL_IDS_CHANNEL: &str = "__approvalIds";

/// Channels only the engine (or the control plane, through [`GraphRuntime::update_state`] and
/// the approve/resume entry) may write. They are dropped from a run's input and from every
/// node's returned update or interrupt patch: otherwise the input of a run, or any node relaying
/// untrusted data (an LLM's JSON, a request body), could pre-approve a gated tool, fake a
/// signal payload, or rewrite suspension / subgraph bookkeeping. Graph defaults and
/// subgraph mappings cannot establish this state either.
const ENGINE_OWNED_CHANNELS: &[&str] = &[
    APPROVED_TOOLS_CHANNEL,
    HUMAN_FEEDBACK,
    GATE_REVISION,
    APPROVAL_IDS_CHANNEL,
    SUSPEND_META_KEY,
    SIGNALS_KEY,
    SUBGRAPH_RUNS_KEY,
    SUBGRAPH_STATES_KEY,
    MAP_RESULTS_KEY,
    AGENT_RESUME_KEY,
    RESUME_KEY,
];

/// Apply `change` to the channels of every child state kept under `__subgraphStates` (a serialized
/// [`GraphState`]), at any depth.
fn each_child(
    subgraph_states: Option<&mut Value>,
    change: &dyn Fn(&mut serde_json::Map<String, Value>),
) {
    let Some(Value::Object(children)) = subgraph_states else {
        return;
    };
    for child in children.values_mut() {
        if let Some(Value::Object(channels)) = child.get_mut("channels") {
            change(channels);
            each_child(channels.get_mut(SUBGRAPH_STATES_KEY), change);
        }
    }
}

/// Whether a child state kept under `__subgraphStates` holds a hidden channel, at any depth.
fn children_hold_hidden(subgraph_states: Option<&Value>) -> bool {
    let Some(Value::Object(children)) = subgraph_states else {
        return false;
    };
    children.values().any(|child| match child.get("channels") {
        Some(Value::Object(channels)) => {
            HIDDEN_FROM_HANDLERS
                .iter()
                .any(|key| channels.contains_key(*key))
                || children_hold_hidden(channels.get(SUBGRAPH_STATES_KEY))
        }
        _ => false,
    })
}

/// Drop the [`HIDDEN_FROM_HANDLERS`] channels from a channel map and from every child state it
/// keeps, at any depth.
fn strip_hidden(channels: &mut BTreeMap<String, Value>) {
    for key in HIDDEN_FROM_HANDLERS {
        channels.remove(*key);
    }
    each_child(channels.get_mut(SUBGRAPH_STATES_KEY), &|child| {
        for key in HIDDEN_FROM_HANDLERS {
            child.remove(*key);
        }
    });
}

/// Whether a channel map, or a child state it keeps, holds a [`HIDDEN_FROM_HANDLERS`] channel.
fn holds_hidden(channels: &BTreeMap<String, Value>) -> bool {
    HIDDEN_FROM_HANDLERS
        .iter()
        .any(|key| channels.contains_key(*key))
        || children_hold_hidden(channels.get(SUBGRAPH_STATES_KEY))
}

/// The state a node handler, a named condition or a child run's input mapping receives: the run's
/// state without the [`HIDDEN_FROM_HANDLERS`] channels, in it or in any child state it keeps (ADR
/// 0045 rev. 1 N3). The one place the engine hides its sensitive bookkeeping from host code.
fn handler_view(state: &GraphState) -> GraphState {
    let mut view = state.clone();
    strip_hidden(&mut view.channels);
    view
}

/// A JSON value with every object's keys in sorted order, so equal values serialize the same.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), canonical(&fields[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// The sha256 of an item's canonical JSON, in hex: what a kept `mapSubgraph` result is bound to.
fn item_hash(item: &Value) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(canonical(item).to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Drop the [`ENGINE_OWNED_CHANNELS`] from a caller- or node-supplied channel map.
fn without_engine_owned(mut update: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    for key in ENGINE_OWNED_CHANNELS {
        update.remove(*key);
    }
    update
}

use crate::fan_out::{
    admit_items, fan_out_concurrency, with_fan_out_limits_scope, FanOutBatch, FanOutLimits,
};
use ailu_graph_core::{
    ChannelDefinition, ChannelReducer, EdgeDefinition, EdgeType, FailureCategory, GraphDefinition,
    GraphState, GraphStatus, MapSubgraph, NodeDefinition, NodeId, NodeType, RunId,
};
use futures_util::StreamExt;
use serde_json::Value;

/// ADR 0032: sentinel a `no_log` channel's value is masked to in emitted run events / logs.
const NO_LOG_SENTINEL: &str = "[REDACTED_NO_LOG]";

/// Mask `no_log` channels for the EVENT view only (ADR 0032 phase 10). Replaces (not omits) a
/// no-log channel's value with [`NO_LOG_SENTINEL`] so streaming UIs still see the channel
/// changed. Operates on a clone destined for the event — `apply_update`/checkpoint keep the
/// unmasked values, so determinism + resume are unaffected (durability ≠ observability).
///
/// No graph declares [`AGENT_RESUME_KEY`], so it is masked here, at any depth (ADR 0053 D1).
fn mask_no_log(
    output: BTreeMap<String, Value>,
    channels: &BTreeMap<String, ChannelDefinition>,
) -> BTreeMap<String, Value> {
    let mut masked: BTreeMap<String, Value> = output
        .into_iter()
        .map(|(key, value)| {
            let no_log = channels.get(&key).map(|c| c.no_log).unwrap_or(false);
            if no_log || key == AGENT_RESUME_KEY {
                (key, Value::String(NO_LOG_SENTINEL.to_owned()))
            } else {
                (key, value)
            }
        })
        .collect();
    each_child(masked.get_mut(SUBGRAPH_STATES_KEY), &|child| {
        if let Some(continuations) = child.get_mut(AGENT_RESUME_KEY) {
            *continuations = Value::String(NO_LOG_SENTINEL.to_owned());
        }
    });
    masked
}

/// ADR 0076 — the node's outgoing `"error"` edge, if any. At most one is enforced at
/// validation time (`ValidationErrorCode::MultipleErrorEdges`), so the first match is
/// unambiguous.
fn find_error_edge<'a>(graph: &'a GraphDefinition, node_id: &NodeId) -> Option<&'a EdgeDefinition> {
    graph
        .edges
        .iter()
        .find(|edge| edge.from == *node_id && edge.edge_type == EdgeType::Error)
}

use crate::interfaces::{
    CheckpointSink, Checkpointer, Clock, EventBus, EventObserver, InMemoryCheckpointer,
    InMemoryConditionRegistry, InMemoryEventBus, InMemoryNodeRegistry, NodeRegistry, SystemClock,
};
use crate::transition::{EventDelivery, PendingEvent};
use crate::types::{Checkpoint, CheckpointId, RunEvent};
use crate::{
    TransitionBoundary, TransitionError, TransitionEvents, TransitionMode, TransitionSink,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RuntimeError {
    #[error("node '{0}' is not declared in graph")]
    NodeNotFound(String),
    #[error("no node handler registered for '{0}'")]
    NoHandler(String),
    #[error("invalid change request for gate {0}")]
    InvalidRevision(String),
    #[error("no checkpoint found for run '{0}'")]
    NoCheckpoint(String),
    #[error("checkpoint '{0}' not found for run '{1}'")]
    CheckpointNotFound(String, String),
    #[error("recursion limit exceeded for run '{0}'")]
    RecursionLimit(String),
    #[error("subgraph node '{0}' has no subgraphId / the subgraph is not registered")]
    SubgraphNotResolvable(String),
    #[error("subgraph '{0}' is not registered with the runtime")]
    SubgraphNotFound(String),
    #[error("subgraph '{0}' failed")]
    SubgraphFailed(String),
    #[error("run '{0}' is not waiting for signal '{1}'")]
    SignalNotAwaited(String, String),
    /// ADR 0049 D1: the host's checkpoint sink could not keep a checkpoint, so the run stopped
    /// there rather than go on past a state the host does not hold.
    #[error("the host could not keep checkpoint '{0}': {1}")]
    CheckpointSaveFailed(String, String),
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

/// The items a fan-out node (`kind` is `mapAgents` or `mapSubgraph`) runs over (ADR 0050).
/// An absent, `null` or empty `over_channel` is no items — a deterministic no-op. A present
/// value that is not a JSON array is an error naming the node, the channel and the type got.
pub fn fan_out_items(
    kind: &str,
    node_id: &str,
    channels: &BTreeMap<String, Value>,
    over_channel: &str,
) -> Result<Vec<Value>, String> {
    let got = match channels.get(over_channel) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => {
            admit_items(items.len()).map_err(|error| {
                format!("{kind} node '{node_id}': overChannel '{over_channel}': {error}")
            })?;
            return Ok(items.clone());
        }
        Some(Value::String(_)) => "string",
        Some(Value::Object(_)) => "object",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
    };
    Err(format!(
        "{kind} node '{node_id}': overChannel '{over_channel}' must be a JSON array, got {got}"
    ))
}

/// Build the id→node index for a graph (used for both the top-level graph and each
/// registered subgraph).
fn index_nodes(graph: &GraphDefinition) -> HashMap<String, NodeDefinition> {
    graph
        .nodes
        .iter()
        .map(|node| (node.id.0.clone(), node.clone()))
        .collect()
}

/// Project parent channels into a child's initial data. With no mapping the child
/// receives a copy of every parent channel; with a mapping each `childKey ←
/// parentKey` is carried over (absent parent keys are skipped so the child falls
/// back to its own channel defaults). Mirrors the TS `applyInputMapping`.
fn apply_input_mapping(
    parent: &BTreeMap<String, Value>,
    mapping: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, Value> {
    match mapping {
        None => parent.clone(),
        Some(map) => {
            let mut out = BTreeMap::new();
            for (child_key, parent_key) in map {
                if let Some(value) = parent.get(parent_key) {
                    out.insert(child_key.clone(), value.clone());
                }
            }
            out
        }
    }
}

/// Merge a completed child's ordinary channels back into the parent (child wins
/// on collisions); with a mapping each ordinary `parentKey ← childKey` is written.
/// Engine-owned destinations are never overwritten by child output.
fn apply_output_mapping(
    parent: &mut BTreeMap<String, Value>,
    child: &BTreeMap<String, Value>,
    mapping: Option<&BTreeMap<String, String>>,
) {
    match mapping {
        None => {
            for (key, value) in child {
                if ENGINE_OWNED_CHANNELS.contains(&key.as_str()) {
                    continue;
                }
                parent.insert(key.clone(), value.clone());
            }
        }
        Some(map) => {
            for (parent_key, child_key) in map {
                if ENGINE_OWNED_CHANNELS.contains(&parent_key.as_str()) {
                    continue;
                }
                let value = child.get(child_key).cloned().unwrap_or(Value::Null);
                parent.insert(parent_key.clone(), value);
            }
        }
    }
}

/// Project ONE completed child's channels into its `join_at` array element (ADR 0042 D2/D3) — the
/// per-item analog of `apply_output_mapping`, which instead MERGES a single child into the parent.
/// With no mapping, the child's full channel set is the element; with a mapping, only the named
/// keys are extracted (`elementKey ← childKey`), letting a map_subgraph node produce a small,
/// deliberately-shaped result per item instead of leaking every internal child channel.
fn project_output(
    child: &BTreeMap<String, Value>,
    mapping: Option<&BTreeMap<String, String>>,
) -> Value {
    match mapping {
        None => Value::Object(child.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Some(map) => Value::Object(
            map.iter()
                .map(|(element_key, child_key)| {
                    (
                        element_key.clone(),
                        child.get(child_key).cloned().unwrap_or(Value::Null),
                    )
                })
                .collect(),
        ),
    }
}

/// Record a subgraph node's child run id under `__subgraphRuns[nodeId]`.
fn set_subgraph_run_id(
    channels: &mut BTreeMap<String, Value>,
    node_id: &NodeId,
    child_run_id: &RunId,
) {
    let mut map = match channels.get(SUBGRAPH_RUNS_KEY) {
        Some(Value::Object(existing)) => existing.clone(),
        _ => serde_json::Map::new(),
    };
    map.insert(node_id.0.clone(), Value::String(child_run_id.0.clone()));
    channels.insert(SUBGRAPH_RUNS_KEY.to_owned(), Value::Object(map));
}

/// The child run id for a subgraph node: the one already recorded in
/// `__subgraphRuns` (so a resume re-attaches), else a deterministic
/// `<parentRunId>:<nodeId>`. Mirrors the TS `getOrCreateSubgraphRunId`.
fn subgraph_run_id(state: &GraphState, node_id: &NodeId) -> RunId {
    if let Some(Value::Object(map)) = state.channels.get(SUBGRAPH_RUNS_KEY) {
        if let Some(Value::String(existing)) = map.get(node_id.as_str()) {
            return RunId(existing.clone());
        }
    }
    RunId(format!("{}:{}", state.run_id.0, node_id.0))
}

/// Store a child run's suspended snapshot under `__subgraphStates[childRunId]`.
fn set_subgraph_state(
    channels: &mut BTreeMap<String, Value>,
    child_run_id: &RunId,
    child_state: &GraphState,
) {
    let Ok(value) = serde_json::to_value(child_state) else {
        return;
    };
    let mut map = match channels.get(SUBGRAPH_STATES_KEY) {
        Some(Value::Object(existing)) => existing.clone(),
        _ => serde_json::Map::new(),
    };
    map.insert(child_run_id.0.clone(), value);
    channels.insert(SUBGRAPH_STATES_KEY.to_owned(), Value::Object(map));
}

/// Read a child run's round-trip snapshot from `__subgraphStates`, if present.
fn get_subgraph_state(state: &GraphState, child_run_id: &RunId) -> Option<GraphState> {
    if let Some(Value::Object(map)) = state.channels.get(SUBGRAPH_STATES_KEY) {
        if let Some(value) = map.get(child_run_id.0.as_str()) {
            return serde_json::from_value(value.clone()).ok();
        }
    }
    None
}

/// Drop a completed child's snapshot from `__subgraphStates`.
fn clear_subgraph_state(channels: &mut BTreeMap<String, Value>, child_run_id: &RunId) {
    if let Some(Value::Object(map)) = channels.get_mut(SUBGRAPH_STATES_KEY) {
        map.remove(child_run_id.0.as_str());
    }
}

/// Strip every `fork:<n>` replay-fork segment (ADR 0043), wherever it falls in the id, not
/// just at the end. `GraphRuntime::replay_from` gives a replayed TOP-level run a NEW `run_id`
/// (`create_fork_run_id`, `<run>:fork:<n>`), and a subgraph child's id is derived
/// by APPENDING `:{node_id}` onto whatever run_id it's given (`subgraph_run_id`) — so a child of
/// a replayed run reads `<run>:fork:<n>:<node_id>`, with the fork segment in the MIDDLE, not
/// trailing. For LLM request journal-tagging purposes a replay's calls are logically the SAME
/// run/subgraph as the record pass that produced the journal; untagged, `ReplayGateway`'s
/// request-equality match (which now includes `run_id`) would miss. This keeps tagging
/// fork-invariant while leaving `state.run_id` itself (checkpoints, subgraph child ids, event
/// routing) untouched everywhere else. A `mapSubgraph` node uses it too, to find the item runs a
/// forked state records ([`adopt_recorded_items`], ADR 0045 rev. 1 PR 1b).
pub fn logical_run_id(run_id: &str) -> String {
    let segments: Vec<&str> = run_id.split(':').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(segments.len());
    let mut i = 0;
    while i < segments.len() {
        let is_fork_pair = segments[i] == "fork"
            && segments
                .get(i + 1)
                .is_some_and(|seq| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()));
        if is_fork_pair {
            i += 2;
        } else {
            kept.push(segments[i]);
            i += 1;
        }
    }
    kept.join(":")
}

/// The key a state records an item run under, when it is not the item's own id: a key that ends
/// with the item's `:<node>:<index>` and whose run part is the same logical run (ADR 0043) — what
/// a state forked by [`GraphRuntime::replay_from`] holds for the item runs of the run it forks.
fn recorded_item_key<'a>(
    keys: impl Iterator<Item = &'a String>,
    logical_run: &str,
    suffix: &str,
) -> Option<String> {
    keys.filter(|key| {
        key.strip_suffix(suffix)
            .is_some_and(|run| logical_run_id(run) == logical_run)
    })
    .min()
    .cloned()
}

/// ADR 0045 rev. 1 PR 1b: a forked run (`<run>:fork:<n>`) derives its item run ids from its own
/// id, while the state it forks from records the item runs under the original's
/// (`<run>:<node>:<index>`). Before a `mapSubgraph` node looks for its items' snapshots and kept
/// results, each record of the same logical item is moved under the item's own id (a snapshot's
/// `runId` with it), so the replay of a resume re-attaches to the item runs the state records
/// instead of starting them again. A fork adopts only what its own state records: an item it
/// does not hold runs afresh under its own id, never attached to the original's runs. A state
/// that already records an item under its id is left as it is — every run that is not a fork.
fn adopt_recorded_items(
    channels: &mut BTreeMap<String, Value>,
    run_id: &RunId,
    node_id: &NodeId,
    child_run_ids: &[RunId],
) {
    let logical_run = logical_run_id(&run_id.0);
    for (index, child_run_id) in child_run_ids.iter().enumerate() {
        let suffix = format!(":{}:{}", node_id.0, index);
        if let Some(Value::Object(snapshots)) = channels.get_mut(SUBGRAPH_STATES_KEY) {
            if !snapshots.contains_key(&child_run_id.0) {
                if let Some(key) = recorded_item_key(snapshots.keys(), &logical_run, &suffix) {
                    if let Some(mut snapshot) = snapshots.remove(&key) {
                        if let Some(fields) = snapshot.as_object_mut() {
                            fields
                                .insert("runId".to_owned(), Value::String(child_run_id.0.clone()));
                        }
                        snapshots.insert(child_run_id.0.clone(), snapshot);
                    }
                }
            }
        }
        if let Some(Value::Object(results)) = channels.get_mut(MAP_RESULTS_KEY) {
            if !results.contains_key(&child_run_id.0) {
                if let Some(key) = recorded_item_key(results.keys(), &logical_run, &suffix) {
                    if let Some(entry) = results.remove(&key) {
                        results.insert(child_run_id.0.clone(), entry);
                    }
                }
            }
        }
    }
}

/// The join elements kept for a `mapSubgraph` node's items (ADR 0045 rev. 1 R4), by item index:
/// the entries of `__mapResults` keyed `<run id>:<node id>:<index>`. An entry whose index is out
/// of `items`, or whose item no longer hashes the same, is refused (the list changed while the
/// node waited).
fn kept_map_results(
    state: &GraphState,
    node_id: &NodeId,
    items: &[Value],
) -> Result<BTreeMap<usize, Value>, String> {
    let mut kept = BTreeMap::new();
    let Some(Value::Object(results)) = state.channels.get(MAP_RESULTS_KEY) else {
        return Ok(kept);
    };
    let prefix = format!("{}:{}:", state.run_id.0, node_id.0);
    for (key, entry) in results {
        let Some(index) = key
            .strip_prefix(&prefix)
            .filter(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|index| index.parse::<usize>().ok())
        else {
            continue;
        };
        let Some(item) = items.get(index) else {
            return Err(format!(
                "mapSubgraph node '{}': a result is kept for item {index}, which is no longer in the list",
                node_id.0
            ));
        };
        if entry.get("itemHash").and_then(Value::as_str) != Some(item_hash(item).as_str()) {
            return Err(format!(
                "mapSubgraph node '{}': item {index} changed while the node waited; its kept result does not match it",
                node_id.0
            ));
        }
        kept.insert(index, entry.get("result").cloned().unwrap_or(Value::Null));
    }
    Ok(kept)
}

/// Keep one finished item's join element under `__mapResults[<item run id>]`, bound to its hash.
fn keep_map_result(
    channels: &mut BTreeMap<String, Value>,
    child_run_id: &RunId,
    item: &Value,
    element: Value,
) {
    let mut results = match channels.get(MAP_RESULTS_KEY) {
        Some(Value::Object(existing)) => existing.clone(),
        _ => serde_json::Map::new(),
    };
    results.insert(
        child_run_id.0.clone(),
        serde_json::json!({ "itemHash": item_hash(item), "result": element }),
    );
    channels.insert(MAP_RESULTS_KEY.to_owned(), Value::Object(results));
}

/// Drop the results kept for a completed node's items; the channel goes when nothing is left.
fn drop_map_results(channels: &mut BTreeMap<String, Value>, child_run_ids: &[RunId]) {
    let Some(Value::Object(results)) = channels.get_mut(MAP_RESULTS_KEY) else {
        return;
    };
    for child_run_id in child_run_ids {
        results.remove(child_run_id.0.as_str());
    }
    if results.is_empty() {
        channels.remove(MAP_RESULTS_KEY);
    }
}

/// Keep the continuation an interrupted node handed over (ADR 0053 D1), under the node's id.
fn keep_continuation(
    channels: &mut BTreeMap<String, Value>,
    node_id: &NodeId,
    continuation: Value,
) {
    let mut kept = match channels.remove(AGENT_RESUME_KEY) {
        Some(Value::Object(existing)) => existing,
        _ => serde_json::Map::new(),
    };
    kept.insert(node_id.0.clone(), continuation);
    channels.insert(AGENT_RESUME_KEY.to_owned(), Value::Object(kept));
}

/// Drop a node's continuation; the channel goes when nothing is left.
fn drop_continuation(channels: &mut BTreeMap<String, Value>, node_id: &NodeId) {
    let Some(Value::Object(kept)) = channels.get_mut(AGENT_RESUME_KEY) else {
        return;
    };
    kept.remove(node_id.as_str());
    if kept.is_empty() {
        channels.remove(AGENT_RESUME_KEY);
    }
}

/// Record why a run suspended (durable timer / signal wait), with the scheduler hints
/// the control plane needs: `wakeAt` (when to resume a timer) and `awaitingSignal`
/// (the signal name a `resume_with_signal` must deliver).
fn set_suspend_meta(
    channels: &mut BTreeMap<String, Value>,
    reason: &str,
    wake_at: Option<&str>,
    awaiting_signal: Option<&str>,
) {
    let mut meta = serde_json::Map::new();
    meta.insert("reason".to_owned(), Value::String(reason.to_owned()));
    if let Some(wake_at) = wake_at {
        meta.insert("wakeAt".to_owned(), Value::String(wake_at.to_owned()));
    }
    if let Some(signal) = awaiting_signal {
        meta.insert(
            "awaitingSignal".to_owned(),
            Value::String(signal.to_owned()),
        );
    }
    channels.insert(SUSPEND_META_KEY.to_owned(), Value::Object(meta));
}

/// The `reason` of the current suspend metadata, if any (`"timer"` / `"signal"`).
fn read_suspend_reason(channels: &BTreeMap<String, Value>) -> Option<String> {
    if let Some(Value::Object(meta)) = channels.get(SUSPEND_META_KEY) {
        if let Some(Value::String(reason)) = meta.get("reason") {
            return Some(reason.clone());
        }
    }
    None
}

/// The signal name a signal-wait suspension is awaiting (`awaitingSignal`), if any.
fn read_awaited_signal(channels: &BTreeMap<String, Value>) -> Option<String> {
    if let Some(Value::Object(meta)) = channels.get(SUSPEND_META_KEY) {
        if let Some(Value::String(signal)) = meta.get("awaitingSignal") {
            return Some(signal.clone());
        }
    }
    None
}

/// Drop the suspend metadata once the suspension is resolved.
fn clear_suspend_meta(channels: &mut BTreeMap<String, Value>) {
    channels.remove(SUSPEND_META_KEY);
}

/// The calls a run waits on a person to settle (ADR 0063); `None` when it waits on anything else.
fn review_calls(channels: &BTreeMap<String, Value>) -> Option<Vec<Value>> {
    let meta = channels.get(SUSPEND_META_KEY)?;
    let calls = meta.get("calls")?.as_array().filter(|c| !c.is_empty())?;
    (meta.get("reason")?.as_str()? == RECOVERY_NEEDS_REVIEW).then(|| calls.clone())
}

/// Name the `calls` a run waits on a person to settle (ADR 0063). `meta` is what its node read and
/// must read again ([`enter_again`]); empty for a parent.
fn name_calls(
    channels: &mut BTreeMap<String, Value>,
    calls: Vec<Value>,
    mut meta: serde_json::Map<String, Value>,
) {
    meta.insert("reason".to_owned(), Value::from(RECOVERY_NEEDS_REVIEW));
    meta.insert("calls".to_owned(), Value::Array(calls));
    // A graph that declares this channel can read it, so its value is set aside too.
    if let Some(previous) = channels.remove(SUSPEND_META_KEY) {
        meta.insert("previous".to_owned(), previous);
    }
    channels.insert(SUSPEND_META_KEY.to_owned(), Value::Object(meta));
}

/// Undo [`name_calls`] for the node that enters again. Gives the queued input it had read, `None`
/// inside if it had read nothing; `None` for a node that enters for the first time.
fn enter_again(channels: &mut BTreeMap<String, Value>) -> Option<Option<Value>> {
    review_calls(channels)?;
    let mut meta = channels.remove(SUSPEND_META_KEY)?;
    let meta = meta.as_object_mut()?;
    if let Some(ids) = meta.remove("approvalIds") {
        channels.insert(APPROVAL_IDS_CHANNEL.to_owned(), ids);
    }
    if let Some(previous) = meta.remove("previous") {
        channels.insert(SUSPEND_META_KEY.to_owned(), previous);
    }
    Some(meta.remove("injected"))
}

/// Inject a delivered signal's payload under `__signals[name]`.
fn set_signal_payload(channels: &mut BTreeMap<String, Value>, name: &str, payload: Value) {
    let mut map = match channels.get(SIGNALS_KEY) {
        Some(Value::Object(existing)) => existing.clone(),
        _ => serde_json::Map::new(),
    };
    map.insert(name.to_owned(), payload);
    channels.insert(SIGNALS_KEY.to_owned(), Value::Object(map));
}

/// Clone `state`, exposing a `send`-injected input under the reserved `__injected`
/// channel when present, and the continuation of `node_id` under [`RESUME_KEY`] when it
/// has one. Used only for the handler call; the returned state is never persisted.
fn with_injected(state: &GraphState, node_id: &NodeId, injected: Option<&Value>) -> GraphState {
    let mut clone = handler_view(state);
    if let Some(value) = injected {
        clone
            .channels
            .insert(INJECTED_KEY.to_owned(), value.clone());
    }
    let kept = state.channels.get(AGENT_RESUME_KEY);
    if let Some(continuation) = kept.and_then(|kept| kept.get(node_id.as_str())) {
        clone
            .channels
            .insert(RESUME_KEY.to_owned(), continuation.clone());
    }
    clone
}

/// A registered subgraph: its definition plus a pre-built id→node index, so a
/// subgraph node can run the child without rebuilding the lookup each time.
struct SubgraphEntry {
    graph: GraphDefinition,
    node_by_id: HashMap<String, NodeDefinition>,
}

/// The active graph context a traversal runs against — the top-level graph for an
/// ordinary run, or a child's graph while a subgraph node executes. The node
/// handlers, conditions, checkpointer and event bus are SHARED across levels (they
/// live on `self`); only the graph structure being walked differs.
#[derive(Clone, Copy)]
struct GraphCtx<'a> {
    graph: &'a GraphDefinition,
    node_by_id: &'a HashMap<String, NodeDefinition>,
}

/// The cooperative-cancellation seam (ADR 0044): consulted by the run loop at every node
/// BOUNDARY. Returning `true` stops the run cleanly with [`GraphStatus::Cancelled`]. It is
/// polled, never pre-emptive — a node already executing always runs to completion, which is
/// precisely what keeps checkpoint-per-node meaningful.
pub type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

struct ProtectedTransitions {
    root: RunId,
    mode: TransitionMode,
    sink: Arc<dyn TransitionSink>,
    events: Arc<TransitionEvents>,
}

pub struct GraphRuntime {
    graph: GraphDefinition,
    node_by_id: HashMap<String, NodeDefinition>,
    nodes: InMemoryNodeRegistry,
    conditions: InMemoryConditionRegistry,
    checkpointer: InMemoryCheckpointer,
    events: InMemoryEventBus,
    /// Subgraphs reachable from `subgraph`-type nodes, keyed by their graph id.
    /// Child runs share this runtime's registries, checkpointer and event bus.
    subgraphs: HashMap<String, SubgraphEntry>,
    /// Dynamic-message inbox (`send`): FIFO inputs queued per `<runId>|<nodeId>`, each
    /// consumed by the target node's next execution (the reserved `__injected` channel).
    inbox: Mutex<HashMap<String, Vec<Value>>>,
    seq: AtomicU64,
    /// The wall-clock seam (ADR 0038, replay-as-evidence). Defaults to `SystemClock` (live
    /// runs unchanged); a replay injects a `RecordedClock` so re-execution reproduces the
    /// original run's timestamps. The only non-determinism source — ids are seq-based.
    clock: Arc<dyn Clock>,
    steps: Mutex<HashMap<String, u64>>,
    /// Cooperative cancellation (ADR 0044). `None` — the default — means no embedder asked
    /// for cancellation, so the loop behaves exactly as before.
    cancel: Option<CancelCheck>,
    /// The host's checkpoint store (ADR 0049 D1). `None` — the default — keeps checkpoints in
    /// memory only, exactly as before.
    checkpoint_sink: Option<Arc<dyn CheckpointSink>>,
    transitions: Option<ProtectedTransitions>,
    /// Validated host options, never taken from a graph or its channels.
    fan_out_limits: FanOutLimits,
}

impl GraphRuntime {
    pub fn new(
        graph: GraphDefinition,
        nodes: InMemoryNodeRegistry,
        conditions: InMemoryConditionRegistry,
    ) -> Self {
        let node_by_id = index_nodes(&graph);
        GraphRuntime {
            graph,
            node_by_id,
            nodes,
            conditions,
            checkpointer: InMemoryCheckpointer::new(),
            events: InMemoryEventBus::new(),
            subgraphs: HashMap::new(),
            inbox: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
            clock: Arc::new(SystemClock),
            steps: Mutex::new(HashMap::new()),
            cancel: None,
            checkpoint_sink: None,
            transitions: None,
            fan_out_limits: FanOutLimits::default(),
        }
    }

    /// Set validated dynamic fan-out host limits. Construct them with [`FanOutLimits::new`];
    /// invalid values are rejected there with a typed error, before any run starts.
    pub fn with_fan_out_limits(mut self, limits: FanOutLimits) -> Self {
        self.fan_out_limits = limits;
        self
    }

    /// Queue an input for `node_id` in run `run_id` (the dynamic-message `send`). Each
    /// queued input is consumed, FIFO, by the node's next execution and exposed under the
    /// reserved `__injected` channel, visible to the handler only. It joins no channel, but a node
    /// that stops its run on a call keeps it in `__suspend.injected` (ADR 0063).
    /// The primitive map-reduce / dynamic-dispatch seam: pre-queue N inputs for a
    /// worker node (typically inside a cycle) and each pass processes the next one.
    pub fn send(&self, run_id: &RunId, node_id: &NodeId, input: Value) {
        let key = format!("{}|{}", run_id.0, node_id.0);
        self.inbox
            .lock()
            .expect("inbox mutex poisoned")
            .entry(key)
            .or_default()
            .push(input);
    }

    /// Pop the next queued input for a node (FIFO), if any.
    fn consume_injected_input(&self, run_id: &RunId, node_id: &NodeId) -> Option<Value> {
        let key = format!("{}|{}", run_id.0, node_id.0);
        let mut inbox = self.inbox.lock().expect("inbox mutex poisoned");
        let queue = inbox.get_mut(&key)?;
        if queue.is_empty() {
            None
        } else {
            Some(queue.remove(0))
        }
    }

    /// Register the subgraphs that `subgraph`-type nodes resolve into, keyed by
    /// graph id. Child runs share this runtime's node/condition registries (so the
    /// child's node handlers must be registered alongside the parent's, by global
    /// node id), its checkpointer and its event bus — matching the TS engine, where
    /// the child `GraphRuntime` is built from the parent's seams.
    pub fn with_subgraphs(mut self, subgraphs: Vec<GraphDefinition>) -> Self {
        self.subgraphs = subgraphs
            .into_iter()
            .map(|graph| {
                let node_by_id = index_nodes(&graph);
                (graph.id.0.clone(), SubgraphEntry { graph, node_by_id })
            })
            .collect();
        self
    }

    /// Inject a [`Clock`] (ADR 0038). Live runs keep the default `SystemClock`; a replay
    /// passes a `RecordedClock` of the original run's timestamps so re-execution reproduces
    /// them instead of re-reading the wall clock. Mirrors `with_subgraphs`.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Install the cooperative-cancellation seam (ADR 0044). The run loop polls `check` at
    /// every node boundary; the first `true` stops the run with [`GraphStatus::Cancelled`].
    /// Mirrors `with_clock`/`with_subgraphs`. Child (subgraph) runs share this runtime, so
    /// they observe the same seam and a cancelled child propagates to its parent.
    pub fn with_cancel_check(mut self, check: CancelCheck) -> Self {
        self.cancel = Some(check);
        self
    }

    /// Hand every checkpoint to a host store and await it before the run goes on (ADR 0049 D1):
    /// node completion, state mutation, suspension, cancellation, failure. A checkpoint the sink
    /// cannot keep stops the run with [`RuntimeError::CheckpointSaveFailed`]. Child (subgraph)
    /// runs share this runtime, so their checkpoints reach the same sink. Mirrors `with_clock`.
    pub fn with_checkpoint_sink(mut self, sink: Arc<dyn CheckpointSink>) -> Self {
        self.checkpoint_sink = Some(sink);
        self
    }

    /// Whether the embedder has asked for this run to stop. `false` when no seam is
    /// installed — the default for every existing embedder.
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|check| check())
    }

    /// The run's wall-clock timestamp (millis-since-epoch String), through the injected
    /// [`Clock`] seam. The sole non-determinism source the replay path overrides.
    fn now_string(&self) -> String {
        self.clock.now_string()
    }

    /// Emitted events, for inspection / tests.
    pub fn events(&self) -> &InMemoryEventBus {
        &self.events
    }

    /// Register a live event observer, invoked synchronously for every emitted
    /// event — the embedder-facing streaming seam. The TS `stream()` modes
    /// (values / updates / messages) stay deferred; embedders build them on top
    /// of this callback.
    pub fn on_event(&self, callback: EventObserver) {
        self.events.on_event(callback);
    }

    /// Select awaited protected boundaries for one root and its descendants.
    pub fn with_transition_sink(
        mut self,
        root: RunId,
        mode: TransitionMode,
        sink: Arc<dyn TransitionSink>,
        events: Arc<TransitionEvents>,
    ) -> Self {
        self.transitions = Some(ProtectedTransitions {
            root,
            mode,
            sink,
            events,
        });
        self
    }

    /// The checkpoint store, for inspection / tests.
    pub fn checkpointer(&self) -> &InMemoryCheckpointer {
        &self.checkpointer
    }

    /// The active context for an ordinary (top-level) run.
    fn top_ctx(&self) -> GraphCtx<'_> {
        GraphCtx {
            graph: &self.graph,
            node_by_id: &self.node_by_id,
        }
    }

    /// Start a fresh run from the entry node and execute until completion or suspension.
    pub async fn start(
        &self,
        run_id: RunId,
        initial_data: BTreeMap<String, Value>,
    ) -> Result<GraphState, RuntimeError> {
        self.check_transition_root(&run_id)?;
        self.start_with_ctx(run_id, without_engine_owned(initial_data), self.top_ctx())
            .await
    }

    /// Start a run against a specific graph context (the top-level graph, or a
    /// child's graph when launched from a subgraph node).
    async fn start_with_ctx(
        &self,
        run_id: RunId,
        initial_data: BTreeMap<String, Value>,
        ctx: GraphCtx<'_>,
    ) -> Result<GraphState, RuntimeError> {
        let now = self.now_string();
        let state = GraphState {
            run_id,
            graph_id: ctx.graph.id.clone(),
            current_node_id: ctx.graph.entry_node_id.clone(),
            status: GraphStatus::Running,
            channels: self.build_initial_channels(initial_data, ctx.graph),
            version: 0,
            checkpoint_id: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let state = self.persist_boundary(state, true, |_| None).await?;
        self.run_loop(state, ctx).await
    }

    /// Build the **entry** [`GraphState`] of a fresh top-level run — the initial state
    /// (`status: Running`, channels seeded from `initial_data`, `current_node_id` = the entry
    /// node, `version: 0`) **without executing or persisting it**.
    ///
    /// Surfaced for replay-as-evidence (ADR 0040): a control plane persists this as the checkpoint
    /// a later [`Self::replay_from`] seeds from, so a recorded run can be re-derived from its very
    /// start. Deliberately **does not** call `now_string()` or `persist_checkpoint` — both would
    /// consume a recorded clock tick / the `seq` counter and desync a record-mode run's journal
    /// from its replay. The cosmetic timestamps are fixed (`"0"`); `replay_from` overwrites
    /// `updated_at` and assigns a fresh fork id + checkpoint id anyway.
    pub fn entry_state(&self, run_id: RunId, initial_data: BTreeMap<String, Value>) -> GraphState {
        let ctx = self.top_ctx();
        GraphState {
            run_id,
            graph_id: ctx.graph.id.clone(),
            current_node_id: ctx.graph.entry_node_id.clone(),
            status: GraphStatus::Running,
            channels: self.build_initial_channels(without_engine_owned(initial_data), ctx.graph),
            version: 0,
            checkpoint_id: None,
            created_at: "0".to_owned(),
            updated_at: "0".to_owned(),
        }
    }

    /// Resume a previously suspended run from its latest checkpoint.
    pub async fn resume(&self, run_id: &RunId) -> Result<GraphState, RuntimeError> {
        self.check_transition_root(run_id)?;
        self.resume_with_ctx(run_id, self.top_ctx(), None).await
    }

    /// Re-enter the declared producer under the same checkpoint and event boundary as resume.
    pub async fn resume_for_changes(
        &self,
        run_id: &RunId,
        revision: GateRevision,
    ) -> Result<GraphState, RuntimeError> {
        self.check_transition_root(run_id)?;
        self.resume_with_ctx(run_id, self.top_ctx(), Some(revision))
            .await
    }

    /// Resume a run against a specific graph context. The public [`Self::resume`]
    /// passes the top-level context; a subgraph node re-attaching to a suspended
    /// child passes the child's context (so the human gate that suspended the child
    /// is advanced against the child's edges, not the parent's).
    async fn resume_with_ctx(
        &self,
        run_id: &RunId,
        ctx: GraphCtx<'_>,
        revision: Option<GateRevision>,
    ) -> Result<GraphState, RuntimeError> {
        let checkpoint = self
            .checkpointer
            .load(run_id)
            .ok_or_else(|| RuntimeError::NoCheckpoint(run_id.0.clone()))?;
        let mut state = checkpoint.graph_state;

        // Resume ADVANCES past the suspended node for a human gate (it has no handler to
        // re-run) and for a durable timer / external signal (one-shot — the wait is
        // over). A dynamic interrupt (e.g. an agent awaiting approval) instead RE-RUNS
        // the node, so it is not in this set.
        let is_gate = ctx
            .node_by_id
            .get(state.current_node_id.as_str())
            .map(|node| node.node_type == NodeType::HumanGate)
            .unwrap_or(false);
        let suspend_reason = read_suspend_reason(&state.channels);
        let advance = state.status == GraphStatus::Suspended
            && (is_gate || matches!(suspend_reason.as_deref(), Some("timer") | Some("signal")));

        // The suspension is being resolved — drop its metadata before continuing. A node stopped on
        // a call does so itself when it enters again: until then, the run still names the call.
        if advance || review_calls(&state.channels).is_none() {
            clear_suspend_meta(&mut state.channels);
        }

        let next = if let Some(revision) = revision {
            let gate = &state.current_node_id;
            let producer = ctx
                .graph
                .revision_producer(gate)
                .cloned()
                .filter(|_| {
                    is_gate
                        && advance
                        && revision.change_round < 3
                        && !revision.comment.trim().is_empty()
                        && revision.comment.chars().count() <= 500
                        && state.channels.get(APPROVAL_IDS_CHANNEL)
                            == Some(&serde_json::json!([revision.approval_id]))
                })
                .ok_or_else(|| RuntimeError::InvalidRevision(gate.0.clone()))?;
            state
                .channels
                .insert(HUMAN_FEEDBACK.into(), Value::String(revision.comment));
            state.channels.insert(GATE_REVISION.into(), serde_json::json!({
                "nodeId":gate,"supersedesApprovalId":revision.approval_id,"changeRound":revision.change_round+1
            }));
            state.channels.remove(APPROVAL_IDS_CHANNEL);
            state.version += 1;
            self.emit(RunEvent::ApprovalChangesRequested {
                run_id: state.run_id.clone(),
                node_id: gate.clone(),
                producer: producer.clone(),
                approval_id: revision.approval_id,
                change_round: revision.change_round,
                timestamp: self.now_string(),
            });
            Some(producer)
        } else if advance {
            if is_gate {
                state.channels.remove(GATE_REVISION);
            }
            match self.next_node(&state.current_node_id.clone(), &state, ctx.graph) {
                Ok(next) => next,
                Err(error) => return self.fail_run(state, error).await,
            }
        } else {
            Some(state.current_node_id.clone())
        };

        match next {
            Some(node_id) => {
                state.current_node_id = node_id;
                state.status = GraphStatus::Running;
            }
            None => state.status = GraphStatus::Completed,
        }
        state.updated_at = self.now_string();

        self.emit(RunEvent::RunResumed {
            run_id: state.run_id.clone(),
            node_id: state.current_node_id.clone(),
            timestamp: self.now_string(),
        });

        let state = self.persist_boundary(state, true, |_| None).await?;
        self.run_loop(state, ctx).await
    }

    /// Patch a suspended run's channels and mark it runnable again — the seam a
    /// control plane uses to inject a decision (e.g. an approval) before `resume`. It advances the
    /// state version, so after a [`RECOVERY_NEEDS_REVIEW`] stop the node would get another effect
    /// key: resume that run without it (ADR 0063).
    pub fn update_state(
        &self,
        run_id: &RunId,
        patch: BTreeMap<String, Value>,
    ) -> Result<GraphState, RuntimeError> {
        if self.transitions.is_some() {
            return Err(TransitionError::Protocol(
                "protected persistence supports start and resume".to_owned(),
            )
            .into());
        }

        let checkpoint = self
            .checkpointer
            .load(run_id)
            .ok_or_else(|| RuntimeError::NoCheckpoint(run_id.0.clone()))?;
        let mut state = checkpoint.graph_state;
        let mut channels = state.channels.clone();
        self.apply_update(&mut channels, patch, &self.graph);
        state.channels = channels;
        state.status = GraphStatus::Running;
        state.version += 1;
        state.updated_at = self.now_string();
        // In memory only: `update_state` is the host's own call, and the `resume` that follows
        // writes the resumed state and hands that checkpoint to the sink (ADR 0049 D1).
        Ok(self.write_checkpoint(state).0)
    }

    /// Deliver an external signal to a suspended run, then resume it: inject `payload`
    /// into the `__signals` channel under `name` and continue. The run ADVANCES past the
    /// node that was awaiting the signal (the signal-wait suspension is one-shot). The
    /// twin of [`Self::update_state`] + [`Self::resume`] for the signal reason — the seam
    /// a control plane uses to wake a run on an external event.
    ///
    /// The status is left `Suspended` across the re-persist so `resume` recognises the
    /// signal-wait and advances (rather than re-running the node, the way an approval
    /// `update_state` → `resume` does). A signal targets the top-level run; delivering a
    /// signal awaited *inside* a subgraph is not yet modelled.
    pub async fn resume_with_signal(
        &self,
        run_id: &RunId,
        name: &str,
        payload: Value,
    ) -> Result<GraphState, RuntimeError> {
        if self.transitions.is_some() {
            return Err(TransitionError::Protocol(
                "protected persistence supports start and resume".to_owned(),
            )
            .into());
        }

        let checkpoint = self
            .checkpointer
            .load(run_id)
            .ok_or_else(|| RuntimeError::NoCheckpoint(run_id.0.clone()))?;
        let mut state = checkpoint.graph_state;
        // Only a run suspended on a wait for THIS signal may be woken by it. Resuming advances past
        // the current node, so accepting any signal would let a late or misdirected delivery step
        // over whatever the run is parked on now — a human gate or an approval interrupt included.
        let awaiting = state.status == GraphStatus::Suspended
            && read_suspend_reason(&state.channels).as_deref() == Some("signal")
            && read_awaited_signal(&state.channels).as_deref() == Some(name);
        if !awaiting {
            return Err(RuntimeError::SignalNotAwaited(
                run_id.0.clone(),
                name.to_owned(),
            ));
        }
        set_signal_payload(&mut state.channels, name, payload);
        state.version += 1;
        state.updated_at = self.now_string();
        // Keep the Suspended status so `resume` advances past the waiting node.
        self.persist_checkpoint(state).await?;
        self.resume(run_id).await
    }

    /// All checkpoints recorded for a run, oldest first (the TS `getCheckpoints`).
    pub fn checkpoints(&self, run_id: &RunId) -> Vec<Checkpoint> {
        self.checkpointer.list(run_id)
    }

    /// Time-travel: fork a **new** run from one of `run_id`'s checkpoints and
    /// re-execute it to completion or suspension. The original run is untouched;
    /// the fork gets its own run id and its own checkpoint history.
    ///
    /// Mirrors the TS `replayFrom`. One divergence: TS `createForkRunId` derives
    /// the fork id from `Date.now()` + `Math.random()` (`<run>:fork:<ts>:<rand>`);
    /// this port keeps the runtime deterministic and uses the shared `seq`
    /// counter instead: `<run>:fork:<seq>`.
    pub async fn replay_from(
        &self,
        run_id: &RunId,
        checkpoint_id: &CheckpointId,
    ) -> Result<GraphState, RuntimeError> {
        if self.transitions.is_some() {
            return Err(TransitionError::Protocol(
                "protected persistence supports start and resume".to_owned(),
            )
            .into());
        }

        let checkpoint = self
            .checkpointer
            .load_by_id(checkpoint_id)
            .filter(|checkpoint| checkpoint.run_id == *run_id)
            .ok_or_else(|| {
                RuntimeError::CheckpointNotFound(checkpoint_id.0.clone(), run_id.0.clone())
            })?;

        let mut state = checkpoint.graph_state;
        state.run_id = self.create_fork_run_id(run_id);
        state.status = GraphStatus::Running;
        state.checkpoint_id = None;
        state.updated_at = self.now_string();

        let state = self.persist_checkpoint(state).await?;
        // A fork replays the TOP-level graph (time-travel is a top-run concern).
        self.run_loop(state, self.top_ctx()).await
    }

    fn create_fork_run_id(&self, run_id: &RunId) -> RunId {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        RunId(format!("{}:fork:{}", run_id.0, n))
    }

    fn consume_step(&self, run_id: &RunId, graph: &GraphDefinition) -> Result<(), RuntimeError> {
        let limit = graph
            .recursion_limit
            .map(u64::from)
            .unwrap_or(DEFAULT_RECURSION_LIMIT);
        let mut steps = self.steps.lock().expect("steps mutex poisoned");
        let count = steps.entry(run_id.0.clone()).or_insert(0);
        *count += 1;
        if *count > limit {
            return Err(RuntimeError::RecursionLimit(run_id.0.clone()));
        }
        Ok(())
    }

    async fn run_loop(
        &self,
        state: GraphState,
        ctx: GraphCtx<'_>,
    ) -> Result<GraphState, RuntimeError> {
        with_fan_out_limits_scope(self.run_loop_scoped(state, ctx), self.fan_out_limits).await
    }

    async fn run_loop_scoped(
        &self,
        mut state: GraphState,
        ctx: GraphCtx<'_>,
    ) -> Result<GraphState, RuntimeError> {
        while state.status == GraphStatus::Running {
            // Cooperative cancellation (ADR 0044). A node BOUNDARY is the only place a run can
            // stop without losing anything: the previous node's checkpoint is already durable
            // (`execute_node` ends with `persist_checkpoint`, and `start`/`resume` checkpoint
            // before entering this loop) and the next node has not been scheduled yet. So the
            // last checkpoint stays authoritative and the run remains resumable + replayable.
            // A node that is already executing is NEVER interrupted — that is what makes this
            // safe, and why a hard abort is the embedder's problem, not the engine's.
            if self.is_cancelled() {
                state.status = GraphStatus::Cancelled;
                // A node stopped on a call has not run again: it keeps its effect key (ADR 0063).
                if review_calls(&state.channels).is_none() {
                    state.version += 1;
                }
                state.updated_at = self.now_string();
                // Checkpoint FIRST, then emit — a consumer that reacts to the event must never
                // observe it before the state it describes is durable.
                let state = self
                    .persist_boundary(state, false, |state| {
                        Some(RunEvent::RunCancelled {
                            run_id: state.run_id.clone(),
                            node_id: state.current_node_id.clone(),
                            timestamp: self.now_string(),
                        })
                    })
                    .await?;
                return Ok(state);
            }
            let node_id = state.current_node_id.clone();
            state = self.execute_node(node_id, state, ctx).await?;
        }
        if self.transitions.is_none() && state.status == GraphStatus::Completed {
            self.emit(RunEvent::RunCompleted {
                run_id: state.run_id.clone(),
                timestamp: self.now_string(),
            });
        }
        Ok(state)
    }

    async fn execute_node(
        &self,
        node_id: NodeId,
        mut state: GraphState,
        ctx: GraphCtx<'_>,
    ) -> Result<GraphState, RuntimeError> {
        let node = ctx
            .node_by_id
            .get(node_id.as_str())
            .cloned()
            .ok_or_else(|| RuntimeError::NodeNotFound(node_id.0.clone()))?;

        // A node that enters again for its call is the same step (ADR 0063).
        let read_before = enter_again(&mut state.channels);
        if read_before.is_none() {
            self.consume_step(&state.run_id, ctx.graph)?;
        }

        self.emit(RunEvent::NodeStarted {
            run_id: state.run_id.clone(),
            node_id: node_id.clone(),
            timestamp: self.now_string(),
        });

        if node.node_type == NodeType::HumanGate {
            return self.suspend(state, &node_id, "human-gate").await;
        }

        // A subgraph node runs a registered child graph to completion or suspension,
        // mapping channels in and out. Child runs share this runtime's registries,
        // checkpointer and event bus (see `execute_subgraph`). A `map_subgraph`-bearing
        // node instead fans out N children over an array channel (ADR 0042 D2/D3,
        // product ADR 0068) — checked first since it's the more specific case.
        if node.node_type == NodeType::Subgraph {
            if let Some(map_spec) = node.map_subgraph.clone() {
                return self
                    .execute_map_subgraph(&node, node_id, state, ctx, &map_spec)
                    .await;
            }
            return self.execute_subgraph(&node, node_id, state, ctx).await;
        }

        // Retry policy: attempt up to maxAttempts (default 1). Backoff *timing* is
        // deferred — the crate is async-runtime-agnostic and carries no timer
        // dependency — but backoffMs is still read so the policy round-trips.
        let max_attempts = node
            .retry_policy
            .as_ref()
            .map(|policy| policy.max_attempts.max(1))
            .unwrap_or(1);
        let _backoff_ms = node
            .retry_policy
            .as_ref()
            .map(|policy| policy.backoff_ms)
            .unwrap_or(0);

        // Dynamic-message inbox (`send`): consume one queued input for this node, if any,
        // and expose it to the handler under the reserved `__injected` channel. Consumed
        // ONCE per execution and reused across retry attempts (a deliberate simplification
        // over the TS port, which re-consumes per attempt). The injected value is visible
        // only to the handler. It joins the checkpoint only if the node stops its run on a call,
        // in `__suspend.injected` (ADR 0063).
        let injected =
            read_before.unwrap_or_else(|| self.consume_injected_input(&state.run_id, &node_id));

        let mut attempt: u32 = 1;
        let mut output = loop {
            // Build the handler future, releasing the registry borrow before awaiting.
            let future = {
                let handler = self
                    .nodes
                    .resolve(&node_id)
                    .ok_or_else(|| RuntimeError::NoHandler(node_id.0.clone()))?;
                handler(with_injected(&state, &node_id, injected.as_ref()))
            };
            let output = future.await;

            // A failed attempt never applies its update, never advances routing.
            let Some(error) = output.failure.clone() else {
                break output;
            };
            let category = output.failure_category.unwrap_or(FailureCategory::Unknown);
            self.emit(RunEvent::NodeFailed {
                run_id: state.run_id.clone(),
                node_id: node_id.clone(),
                error: error.clone(),
                attempt,
                category,
                timestamp: self.now_string(),
            });

            if attempt >= max_attempts {
                // ADR 0076: retries are exhausted. A node with a declared "error" outgoing
                // edge reroutes there (a real, auditable branch) instead of failing the
                // whole run — absent one, behavior is UNCHANGED (fail the run), exactly as
                // before this feature existed.
                if let Some(error_edge) = find_error_edge(ctx.graph, &node_id) {
                    let mut last_error = serde_json::Map::new();
                    last_error.insert("nodeId".to_owned(), Value::String(node_id.0.clone()));
                    last_error.insert("message".to_owned(), Value::String(error.clone()));
                    last_error.insert(
                        "category".to_owned(),
                        serde_json::to_value(category).unwrap_or(Value::Null),
                    );
                    last_error.insert("attempt".to_owned(), Value::from(attempt));
                    state
                        .channels
                        .insert("__lastError".to_owned(), Value::Object(last_error));
                    drop_continuation(&mut state.channels, &node_id);
                    state.current_node_id = error_edge.to.clone();
                    state.version += 1;
                    state.updated_at = self.now_string();
                    let persisted = self
                        .persist_boundary(state, false, |persisted| {
                            Some(RunEvent::NodeErrorRouted {
                                run_id: persisted.run_id.clone(),
                                node_id: node_id.clone(),
                                error_edge_id: error_edge.id.clone(),
                                to_node_id: error_edge.to.clone(),
                                category,
                                error,
                                timestamp: self.now_string(),
                            })
                        })
                        .await?;
                    return Ok(persisted);
                }

                // Attempts exhausted: the run fails. A Failed status stops the
                // run loop and must NOT produce a RunCompleted event.
                state.status = GraphStatus::Failed;
                state.version += 1;
                state.updated_at = self.now_string();
                let persisted = self
                    .persist_boundary(state, false, |persisted| {
                        Some(RunEvent::RunFailed {
                            run_id: persisted.run_id.clone(),
                            error,
                            timestamp: self.now_string(),
                        })
                    })
                    .await?;
                return Ok(persisted);
            }
            // No sleep between attempts (see backoff note above).
            attempt += 1;
        };
        // ADR 0063: the node does not know whether a call it made took effect. It is not done, so
        // nothing it returned is applied, and the version does not move: the resume enters it as
        // the same occurrence, with the same channels, queued input and effect key.
        if let Some(call) = output.take_review_call() {
            let mut read = serde_json::Map::new();
            if let Some(input) = injected {
                read.insert("injected".to_owned(), input);
            }
            // Approvals already answered are no request of this wait, so a governed host clears
            // the channel. The node read them, so they are set aside for its resume.
            if let Some(Value::Array(ids)) = state.channels.get_mut(APPROVAL_IDS_CHANNEL) {
                if !ids.is_empty() {
                    read.insert("approvalIds".to_owned(), Value::Array(std::mem::take(ids)));
                }
            }
            return self
                .suspend_for_review(state, &node_id, vec![serde_json::json!(call)], read)
                .await;
        }

        // A node's update / interrupt patch never writes engine-owned channels. The patch only
        // brings the node's own continuation (ADR 0053 D1).
        output.update = without_engine_owned(output.update);
        let mut continuation = None;
        if let Some(interrupt) = output.interrupt.as_mut() {
            continuation = interrupt.patch.remove(AGENT_RESUME_KEY);
            interrupt.patch = without_engine_owned(std::mem::take(&mut interrupt.patch));
        }

        // A handler-raised interrupt suspends the run (the DynamicInterrupt analogue):
        // apply its patch, then suspend without completing the node. Resume re-runs it.
        if let Some(interrupt) = output.interrupt {
            let mut channels = state.channels.clone();
            self.apply_update(&mut channels, interrupt.patch, ctx.graph);
            match continuation {
                Some(value) => keep_continuation(&mut channels, &node_id, value),
                None => drop_continuation(&mut channels, &node_id),
            }
            state.channels = channels;
            state.version += 1;
            state.updated_at = self.now_string();
            return self.suspend(state, &node_id, &interrupt.reason).await;
        }

        // Durable timer / external signal: the node ran and produced its update; the RUN
        // then waits. Apply the update, emit completion, record the suspend reason (+
        // wakeAt / awaitingSignal for the scheduler), then suspend. Unlike a dynamic
        // interrupt, resume ADVANCES past this node (one-shot — see `resume_with_ctx`).
        if output.sleep_until.is_some() || output.wait_for_signal.is_some() {
            let mut channels = state.channels.clone();
            self.apply_update(&mut channels, output.update.clone(), ctx.graph);
            let reason = if output.wait_for_signal.is_some() {
                "signal"
            } else {
                "timer"
            };
            set_suspend_meta(
                &mut channels,
                reason,
                output.sleep_until.as_deref(),
                output.wait_for_signal.as_deref(),
            );
            drop_continuation(&mut channels, &node_id);
            state.channels = channels;
            self.emit(RunEvent::NodeCompleted {
                run_id: state.run_id.clone(),
                node_id: node_id.clone(),
                output: mask_no_log(output.update, &ctx.graph.channels),
                timestamp: self.now_string(),
            });
            state.version += 1;
            state.updated_at = self.now_string();
            return self.suspend(state, &node_id, reason).await;
        }

        let mut channels = state.channels.clone();
        if channels
            .remove(HUMAN_FEEDBACK)
            .is_some_and(|v| v.is_string())
        {
            // A revision replaces the previous proposal even on append/merge channels.
            channels.extend(output.update.clone());
        } else {
            self.apply_update(&mut channels, output.update.clone(), ctx.graph);
        }

        self.emit(RunEvent::NodeCompleted {
            run_id: state.run_id.clone(),
            node_id: node_id.clone(),
            output: mask_no_log(output.update, &ctx.graph.channels),
            timestamp: self.now_string(),
        });

        state.channels = channels;
        state.version += 1;
        state.updated_at = self.now_string();

        // Fan-out: run the parallel branches CONCURRENTLY, then continue at the
        // declared join node. Two invariants make this deterministic despite the
        // concurrency (see ADR 0015):
        //   1. Every branch handler is called with the SAME pre-fan-out snapshot —
        //      no branch observes another's update mid-flight (map-reduce, not a
        //      chain). This matches the TS `executeFanOut` semantics; the previous
        //      sequential port wrongly let branch N+1 see branch N's writes.
        //   2. Branch updates are merged into the channels in DECLARED order (the
        //      order of `parallel_to`), so `append`/`merge` reducers fold the same
        //      way on every run regardless of which branch's future settles first.
        let next = if let Some(fan) = node.fan_out.clone() {
            let snapshot = handler_view(&state);
            // Announce all branches up front (they run concurrently from here).
            for parallel_id in &fan.parallel_to {
                self.emit(RunEvent::NodeStarted {
                    run_id: state.run_id.clone(),
                    node_id: parallel_id.clone(),
                    timestamp: self.now_string(),
                });
            }
            // Defer handler construction until its branch scope is active. A handler can
            // capture its scope when constructing its future (including before a spawn).
            // Every branch still receives the same pre-fan-out snapshot.
            let branch_budgets = FanOutBatch::new(fan.parallel_to.len(), false);
            let mut branch_ids: Vec<NodeId> = Vec::with_capacity(fan.parallel_to.len());
            let mut branch_futures = Vec::with_capacity(fan.parallel_to.len());
            for parallel_id in &fan.parallel_to {
                // A branch with no handler is a wiring error, exactly as for a plain node —
                // never silently skipped.
                let handler = self
                    .nodes
                    .resolve(parallel_id)
                    .ok_or_else(|| RuntimeError::NoHandler(parallel_id.0.clone()))?;
                branch_ids.push(parallel_id.clone());
                let branch_state = snapshot.clone();
                branch_futures.push(branch_budgets.run(branch_ids.len() - 1, async move {
                    handler(branch_state).await
                }));
            }
            let mut outputs = futures_util::future::join_all(branch_futures).await;
            // A failed branch is retried per its OWN node's retry policy (against the same
            // snapshot); once its attempts are exhausted the run fails — a join must never
            // proceed as if a branch had succeeded. A branch cannot suspend the run (the join
            // has no way to resume a single branch), so an interrupt / timer / signal wait from
            // one fails the run loudly instead of being dropped (it may be an approval request).
            for (index, parallel_id) in branch_ids.iter().enumerate() {
                let max_attempts = ctx
                    .node_by_id
                    .get(parallel_id.as_str())
                    .and_then(|branch| branch.retry_policy.as_ref())
                    .map(|policy| policy.max_attempts.max(1))
                    .unwrap_or(1);
                let mut attempt: u32 = 1;
                while let Some(error) = outputs[index].failure.clone() {
                    self.emit(RunEvent::NodeFailed {
                        run_id: state.run_id.clone(),
                        node_id: parallel_id.clone(),
                        error: error.clone(),
                        attempt,
                        category: outputs[index]
                            .failure_category
                            .unwrap_or(FailureCategory::Unknown),
                        timestamp: self.now_string(),
                    });
                    if attempt >= max_attempts {
                        return self
                            .fail_run(
                                state,
                                format!("fan-out branch '{}' failed: {error}", parallel_id.0),
                            )
                            .await;
                    }
                    attempt += 1;
                    let retry = {
                        let handler = self
                            .nodes
                            .resolve(parallel_id)
                            .ok_or_else(|| RuntimeError::NoHandler(parallel_id.0.clone()))?;
                        let branch_state = snapshot.clone();
                        async move { handler(branch_state).await }
                    };
                    outputs[index] = branch_budgets.run(index, retry).await;
                }
                let branch = &outputs[index];
                if branch.interrupt.is_some()
                    || branch.sleep_until.is_some()
                    || branch.wait_for_signal.is_some()
                {
                    return self.fail_run(
                        state,
                        format!(
                            "fan-out branch '{}' tried to suspend the run (interrupt / timer / signal wait); a parallel branch cannot suspend",
                            parallel_id.0
                        ),
                    ).await;
                }
            }
            // Merge in declared branch order (deterministic), emitting completion per
            // branch as its update lands.
            for (parallel_id, branch) in branch_ids.into_iter().zip(outputs) {
                let update = without_engine_owned(branch.update);
                self.apply_update(&mut state.channels, update.clone(), ctx.graph);
                self.emit(RunEvent::NodeCompleted {
                    run_id: state.run_id.clone(),
                    node_id: parallel_id,
                    output: mask_no_log(update, &ctx.graph.channels),
                    timestamp: self.now_string(),
                });
            }
            Some(fan.join_at)
        } else {
            match output.goto {
                Some(targets) => targets.into_iter().next(),
                None => match self.next_node(&node_id, &state, ctx.graph) {
                    Ok(next) => next,
                    Err(error) => {
                        state.current_node_id = node_id;
                        return self.fail_run(state, error).await;
                    }
                },
            }
        };
        // The node is done, and so is its continuation (ADR 0053 D1). A run that failed above
        // keeps it: it can be resumed.
        drop_continuation(&mut state.channels, &node_id);
        match next {
            Some(target) => {
                state.current_node_id = target;
                state.status = GraphStatus::Running;
            }
            None => {
                state.current_node_id = node_id;
                state.status = GraphStatus::Completed;
            }
        }

        self.persist_checkpoint(state).await
    }

    async fn suspend(
        &self,
        mut state: GraphState,
        node_id: &NodeId,
        reason: &str,
    ) -> Result<GraphState, RuntimeError> {
        state.status = GraphStatus::Suspended;
        state.updated_at = self.now_string();
        let persisted = self
            .persist_boundary(state, false, |persisted| {
                Some(RunEvent::RunSuspended {
                    run_id: persisted.run_id.clone(),
                    node_id: node_id.clone(),
                    reason: reason.to_owned(),
                    timestamp: self.now_string(),
                })
            })
            .await?;
        Ok(persisted)
    }

    /// Suspend until a person has settled `calls` ([`name_calls`]).
    async fn suspend_for_review(
        &self,
        mut state: GraphState,
        node_id: &NodeId,
        calls: Vec<Value>,
        meta: serde_json::Map<String, Value>,
    ) -> Result<GraphState, RuntimeError> {
        name_calls(&mut state.channels, calls, meta);
        self.suspend(state, node_id, RECOVERY_NEEDS_REVIEW).await
    }

    /// Run a `subgraph`-type node: resolve the registered child graph, map the
    /// parent's channels in, run the child to completion or suspension (sharing this
    /// runtime's registries / checkpointer / event bus), then map the child's
    /// channels back out and route on in the PARENT graph. Mirrors the TS subgraph
    /// branch of `executeNode`.
    ///
    /// Suspension propagation: if the child suspends (e.g. an internal human gate),
    /// the parent suspends "during" at this node, recording the child run id in
    /// `__subgraphRuns`. A later parent resume re-enters this node, finds the child
    /// checkpoint, and resumes the child rather than restarting it.
    async fn execute_subgraph(
        &self,
        node: &NodeDefinition,
        node_id: NodeId,
        mut state: GraphState,
        parent_ctx: GraphCtx<'_>,
    ) -> Result<GraphState, RuntimeError> {
        let subgraph_id = node
            .subgraph_id
            .as_ref()
            .ok_or_else(|| RuntimeError::SubgraphNotResolvable(node_id.0.clone()))?;
        let entry = self
            .subgraphs
            .get(subgraph_id.0.as_str())
            .ok_or_else(|| RuntimeError::SubgraphNotFound(subgraph_id.0.clone()))?;
        let child_ctx = GraphCtx {
            graph: &entry.graph,
            node_by_id: &entry.node_by_id,
        };

        let child_run_id = subgraph_run_id(&state, &node_id);
        let child_initial =
            apply_input_mapping(&handler_view(&state).channels, node.input_mapping.as_ref());

        // Across a napi boundary every call rebuilds the checkpointer, so a child that
        // suspended on a prior call is absent from `self.checkpointer`. The parent state
        // carries the child's suspended snapshot in `__subgraphStates` (written on the
        // suspend path below); reseed it here so the in-process AND cross-call paths both
        // resume the child rather than restarting it.
        let resume_child = self.restore_child(&state, &child_run_id, child_ctx.graph)?;

        // Re-attach to a suspended child if one exists; otherwise start it fresh.
        // The recursive child run is boxed to break the async-recursion cycle
        // (execute_node → execute_subgraph → start/resume → run_loop → execute_node).
        let child_state = if resume_child {
            Box::pin(self.resume_with_ctx(&child_run_id, child_ctx, None)).await?
        } else {
            Box::pin(self.start_with_ctx(child_run_id.clone(), child_initial, child_ctx)).await?
        };

        if child_state.status == GraphStatus::Failed {
            return Err(RuntimeError::SubgraphFailed(subgraph_id.0.clone()));
        }

        // Record the child run id so a later parent resume re-attaches to it.
        set_subgraph_run_id(&mut state.channels, &node_id, &child_run_id);

        // ADR 0044: the child shares this runtime, so it observed the SAME cancellation seam
        // and stopped at one of its own node boundaries. Propagate upward instead of treating
        // the child as completed — the parent must never advance past a subgraph node whose
        // child did not finish. Both checkpoints are durable, so parent and child each stay
        // resumable from exactly where they stopped.
        if child_state.status == GraphStatus::Cancelled {
            set_subgraph_state(&mut state.channels, &child_run_id, &child_state);
            if let Some(calls) = review_calls(&child_state.channels) {
                name_calls(&mut state.channels, calls, serde_json::Map::new());
            }
            state.status = GraphStatus::Cancelled;
            state.version += 1;
            state.updated_at = self.now_string();
            let state = self
                .persist_boundary(state, false, |state| {
                    Some(RunEvent::RunCancelled {
                        run_id: state.run_id.clone(),
                        node_id: node_id.clone(),
                        timestamp: self.now_string(),
                    })
                })
                .await?;
            return Ok(state);
        }

        if child_state.status == GraphStatus::Suspended {
            // Carry the child's suspended snapshot in the parent state so a resume on a
            // fresh runtime (napi) can re-seed and re-attach to it.
            set_subgraph_state(&mut state.channels, &child_run_id, &child_state);
            state.version += 1;
            state.updated_at = self.now_string();
            // ADR 0063: an uncertain call stops each parent for the same reason. Any other wait
            // of the child still reads "human-gate" here.
            if let Some(calls) = review_calls(&child_state.channels) {
                return self
                    .suspend_for_review(state, &node_id, calls, serde_json::Map::new())
                    .await;
            }
            return self.suspend(state, &node_id, "human-gate").await;
        }

        // Child completed: drop its round-trip snapshot, then map channels back out.
        clear_subgraph_state(&mut state.channels, &child_run_id);
        apply_output_mapping(
            &mut state.channels,
            &child_state.channels,
            node.output_mapping.as_ref(),
        );

        self.emit(RunEvent::NodeCompleted {
            run_id: state.run_id.clone(),
            node_id: node_id.clone(),
            output: mask_no_log(child_state.channels.clone(), &entry.graph.channels),
            timestamp: self.now_string(),
        });

        state.version += 1;
        state.updated_at = self.now_string();

        let next = match self.next_node(&node_id, &state, parent_ctx.graph) {
            Ok(next) => next,
            Err(error) => {
                state.current_node_id = node_id;
                return self.fail_run(state, error).await;
            }
        };
        match next {
            Some(target) => {
                state.current_node_id = target;
                state.status = GraphStatus::Running;
            }
            None => {
                state.current_node_id = node_id;
                state.status = GraphStatus::Completed;
            }
        }
        self.persist_checkpoint(state).await
    }

    /// Run a `map_subgraph`-bearing node: fan out N children of the SAME registered subgraph, one
    /// per item in `map_spec.over_channel`'s array, CONCURRENTLY (ADR 0042 D2/D3, product ADR
    /// 0068). Deterministic per-item child ids (`<parentRunId>:<nodeId>:<index>`) — no
    /// `__subgraphRuns` bookkeeping needed (unlike the single-child `execute_subgraph`): the ids
    /// are fully re-derivable from `over_channel`'s length on a later resume, so nothing extra is
    /// persisted to find them again. `__subgraphStates` (already map-keyed) carries every
    /// STILL-SUSPENDED child's snapshot, exactly as the single-child path already does per key —
    /// no schema change, just potentially more than one entry.
    ///
    /// An item that finishes while a sibling still waits keeps its join element in
    /// `__mapResults`, bound to the item's hash (ADR 0045 rev. 1 R4): the entry that resumes the
    /// node reuses it and runs only the items still outstanding.
    ///
    /// A per-item child FAILURE (or a runtime error resuming/starting it) is captured as
    /// `{ "error": ... }` at that array index — it does NOT fail the whole node (deliberate
    /// deviation from `execute_subgraph`'s single-child behavior, matching `map_node_handler`'s
    /// existing per-spawn convention: one bad item shouldn't sink the rest).
    async fn execute_map_subgraph(
        &self,
        node: &NodeDefinition,
        node_id: NodeId,
        mut state: GraphState,
        parent_ctx: GraphCtx<'_>,
        map_spec: &MapSubgraph,
    ) -> Result<GraphState, RuntimeError> {
        if ENGINE_OWNED_CHANNELS.contains(&map_spec.join_at.as_str()) {
            let error = if map_spec.join_at == APPROVAL_IDS_CHANNEL {
                "mapSubgraph cannot write approval request IDs".to_owned()
            } else {
                format!(
                    "mapSubgraph cannot write engine-owned channel '{}'",
                    map_spec.join_at
                )
            };
            return self.fail_run(state, error).await;
        }
        let subgraph_id = node
            .subgraph_id
            .as_ref()
            .ok_or_else(|| RuntimeError::SubgraphNotResolvable(node_id.0.clone()))?;
        let entry = self
            .subgraphs
            .get(subgraph_id.0.as_str())
            .ok_or_else(|| RuntimeError::SubgraphNotFound(subgraph_id.0.clone()))?;
        let child_ctx = GraphCtx {
            graph: &entry.graph,
            node_by_id: &entry.node_by_id,
        };

        // Absent / null / empty → no children, an empty join. Present but not an array → the
        // node fails, as `map_node_handler` does (ADR 0050).
        let items = match fan_out_items(
            "mapSubgraph",
            node_id.as_str(),
            &state.channels,
            &map_spec.over_channel,
        ) {
            Ok(items) => items,
            Err(error) => {
                self.emit(RunEvent::NodeFailed {
                    run_id: state.run_id.clone(),
                    node_id: node_id.clone(),
                    error: error.clone(),
                    attempt: 1,
                    category: FailureCategory::Permanent,
                    timestamp: self.now_string(),
                });
                return self.fail_run(state, error).await;
            }
        };
        let base_initial =
            apply_input_mapping(&handler_view(&state).channels, node.input_mapping.as_ref());
        let child_run_ids: Vec<RunId> = (0..items.len())
            .map(|index| RunId(format!("{}:{}:{}", state.run_id.0, node_id.0, index)))
            .collect();
        // PR 1b: a forked state records its items under the original's ids — adopt them first.
        adopt_recorded_items(&mut state.channels, &state.run_id, &node_id, &child_run_ids);

        // ADR 0045 rev. 1 R4: the items that finished on an earlier entry while a sibling waited
        // keep their join element — reused, never run again. A kept result is bound to its item's
        // hash; a list changed while the node waited (an `update_state`) fails the node rather
        // than pair a result with another item.
        let kept = match kept_map_results(&state, &node_id, &items) {
            Ok(kept) => kept,
            Err(error) => {
                self.emit(RunEvent::NodeFailed {
                    run_id: state.run_id.clone(),
                    node_id: node_id.clone(),
                    error: error.clone(),
                    attempt: 1,
                    category: FailureCategory::Permanent,
                    timestamp: self.now_string(),
                });
                return self.fail_run(state, error).await;
            }
        };
        let to_run: Vec<usize> = (0..items.len())
            .filter(|index| !kept.contains_key(index))
            .collect();

        // Each admitted child's future uses the SAME snapshot (map-reduce, not a chain):
        // no child observes another's write mid-flight. Admission bounds this allocation;
        // bounded scheduling limits polling. The item's own fields (if it's a JSON object)
        // overlay the input-mapped shared context, item wins on collision — a non-object item
        // has nothing to overlay, so the child runs on shared context alone.
        let child_budgets = FanOutBatch::new(to_run.len(), true);
        let futures: Vec<_> = to_run
            .iter()
            .enumerate()
            .map(|(pending_index, &index)| {
                let child_run_id = &child_run_ids[index];
                let mut child_initial = base_initial.clone();
                if let Value::Object(fields) = &items[index] {
                    for (key, value) in fields {
                        child_initial.insert(key.clone(), value.clone());
                    }
                }
                let already_checkpointed =
                    self.restore_child(&state, child_run_id, child_ctx.graph);
                child_budgets.run(pending_index, async move {
                    let result = match already_checkpointed {
                        Ok(true) => {
                            Box::pin(self.resume_with_ctx(child_run_id, child_ctx, None)).await
                        }
                        Ok(false) => {
                            Box::pin(self.start_with_ctx(
                                child_run_id.clone(),
                                child_initial,
                                child_ctx,
                            ))
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    (index, result)
                })
            })
            .collect();
        let children = futures_util::stream::iter(futures);
        let results = if self.transitions.is_some() {
            // A rejected boundary must escape even when a lower-index sibling is still waiting.
            let mut children = children.buffer_unordered(fan_out_concurrency());
            let mut results = Vec::with_capacity(to_run.len());
            while let Some((index, result)) = children.next().await {
                match result {
                    Err(RuntimeError::Transition(error)) => return Err(error.into()),
                    _ => results.push((index, result)),
                }
            }
            results.sort_by_key(|(index, _)| *index);
            results
        } else {
            children.buffered(fan_out_concurrency()).collect().await
        };

        // One slot per item, in index order: the kept elements, then what this entry produced.
        let mut join_slots: Vec<Option<Value>> = (0..items.len())
            .map(|index| kept.get(&index).cloned())
            .collect();
        // The items that finished on THIS entry: kept if the node does not complete now.
        let mut finished: Vec<usize> = Vec::new();
        let mut any_suspended = false;
        // ADR 0063 — the calls to settle, over every item that still names one.
        let mut to_review: Option<Vec<Value>> = None;
        // ADR 0044 — at least one fanned-out child stopped at a node boundary.
        let mut any_cancelled = false;
        for (index, result) in results {
            let child_run_id = &child_run_ids[index];
            if let Some(calls) = result.as_ref().ok().and_then(|s| review_calls(&s.channels)) {
                to_review.get_or_insert_default().extend(calls);
            }
            let element = match result {
                Ok(child_state) if child_state.status == GraphStatus::Suspended => {
                    any_suspended = true;
                    set_subgraph_state(&mut state.channels, child_run_id, &child_state);
                    // No element while its child is still outstanding — the node itself
                    // suspends below, so the join is never returned to the graph in this state.
                    continue;
                }
                // ADR 0044: a cancelled child keeps its snapshot (like a suspended one) so the
                // parent's own cancellation below is re-entrant — nothing is discarded.
                Ok(child_state) if child_state.status == GraphStatus::Cancelled => {
                    any_cancelled = true;
                    set_subgraph_state(&mut state.channels, child_run_id, &child_state);
                    continue;
                }
                Ok(child_state) if child_state.status == GraphStatus::Failed => {
                    serde_json::json!({ "error": format!("subgraph '{}' failed", subgraph_id.0) })
                }
                Ok(child_state) => {
                    project_output(&child_state.channels, node.output_mapping.as_ref())
                }
                Err(error) => serde_json::json!({ "error": error.to_string() }),
            };
            clear_subgraph_state(&mut state.channels, child_run_id);
            join_slots[index] = Some(element);
            finished.push(index);
        }

        if any_suspended || any_cancelled {
            // N2: kept in the SAME mutation as the node's suspension (or cancellation) — the
            // checkpoint written below holds both, never one without the other.
            for &index in &finished {
                if let Some(element) = &join_slots[index] {
                    keep_map_result(
                        &mut state.channels,
                        &child_run_ids[index],
                        &items[index],
                        element.clone(),
                    );
                }
            }
        } else {
            drop_map_results(&mut state.channels, &child_run_ids);
        }
        let join_values: Vec<Value> = join_slots
            .into_iter()
            .map(|slot| slot.unwrap_or(Value::Null))
            .collect();

        state.version += 1;
        state.updated_at = self.now_string();

        // ADR 0044: cancellation wins over suspension — a cancelled fan-out must not park the
        // parent on a gate that no longer has any reason to be decided.
        if any_cancelled {
            if let Some(calls) = to_review {
                name_calls(&mut state.channels, calls, serde_json::Map::new());
            }
            state.status = GraphStatus::Cancelled;
            let state = self
                .persist_boundary(state, false, |state| {
                    Some(RunEvent::RunCancelled {
                        run_id: state.run_id.clone(),
                        node_id: node_id.clone(),
                        timestamp: self.now_string(),
                    })
                })
                .await?;
            return Ok(state);
        }

        if any_suspended {
            // At least one child is still outstanding — the parent suspends "during" this node,
            // exactly like the single-child case. A later resume re-enters this node, re-derives
            // the same child_run_ids from over_channel, re-attaches to whichever are still
            // suspended, and reuses the elements kept above for the ones that finished (ADR 0045
            // rev. 1 R4) — a finished item is never run again.
            // ADR 0063: one uncertain item is enough to name the reason, whatever its siblings
            // wait on.
            if let Some(calls) = to_review {
                return self
                    .suspend_for_review(state, &node_id, calls, serde_json::Map::new())
                    .await;
            }
            return self.suspend(state, &node_id, "human-gate").await;
        }

        state
            .channels
            .insert(map_spec.join_at.clone(), Value::Array(join_values.clone()));
        self.emit(RunEvent::NodeCompleted {
            run_id: state.run_id.clone(),
            node_id: node_id.clone(),
            output: mask_no_log(
                BTreeMap::from([(map_spec.join_at.clone(), Value::Array(join_values))]),
                &entry.graph.channels,
            ),
            timestamp: self.now_string(),
        });

        let next = match self.next_node(&node_id, &state, parent_ctx.graph) {
            Ok(next) => next,
            Err(error) => {
                state.current_node_id = node_id;
                return self.fail_run(state, error).await;
            }
        };
        match next {
            Some(target) => {
                state.current_node_id = target;
                state.status = GraphStatus::Running;
            }
            None => {
                state.current_node_id = node_id;
                state.status = GraphStatus::Completed;
            }
        }
        self.persist_checkpoint(state).await
    }

    fn restore_child(
        &self,
        parent: &GraphState,
        child: &RunId,
        graph: &GraphDefinition,
    ) -> Result<bool, RuntimeError> {
        if self.transitions.is_none() && self.checkpointer.load(child).is_some() {
            return Ok(true);
        }
        let snapshot = get_subgraph_state(parent, child);
        if let Some(transitions) = &self.transitions {
            let has_snapshot = parent
                .channels
                .get(SUBGRAPH_STATES_KEY)
                .and_then(|states| states.get(child.as_str()))
                .is_some();
            if child.0.is_empty()
                || child == &transitions.root
                || child == &parent.run_id
                || (has_snapshot
                    && snapshot.as_ref().is_none_or(|snapshot| {
                        &snapshot.run_id != child || snapshot.graph_id != graph.id
                    }))
            {
                return Err(TransitionError::Protocol(
                    "child checkpoint does not match its protected target".to_owned(),
                )
                .into());
            }
        }
        if let Some(snapshot) = snapshot {
            self.seed_subgraph_checkpoint(child, snapshot);
            return Ok(true);
        }
        Ok(false)
    }

    /// Seed a child run's suspended snapshot into this runtime's checkpointer (used when
    /// resuming a subgraph across a fresh runtime — the parent state carried the child
    /// snapshot in `__subgraphStates`).
    fn seed_subgraph_checkpoint(&self, run_id: &RunId, graph_state: GraphState) {
        let id = CheckpointId(
            graph_state
                .checkpoint_id
                .clone()
                .unwrap_or_else(|| format!("{}:sub-seed", run_id.0)),
        );
        self.checkpointer.save(Checkpoint {
            id,
            run_id: run_id.clone(),
            graph_state,
            created_at: self.now_string(),
        });
    }

    fn next_node(
        &self,
        from: &NodeId,
        state: &GraphState,
        graph: &GraphDefinition,
    ) -> Result<Option<NodeId>, String> {
        // A named condition sees what a handler sees (N3): its host callback may serialize the
        // state. Copied only when there is something to hide, so the usual edge costs nothing.
        let view;
        let state = if holds_hidden(&state.channels) {
            view = handler_view(state);
            &view
        } else {
            state
        };
        for edge in &graph.edges {
            if edge.from != *from {
                continue;
            }
            match edge.edge_type {
                EdgeType::Default => return Ok(Some(edge.to.clone())),
                EdgeType::Conditional => {
                    if let Some(name) = &edge.condition {
                        // A predicate that fails to evaluate fails the run: reading it as `false`
                        // would silently take another branch (e.g. the one skipping a review).
                        match self.conditions.evaluate(name, state) {
                            Some(Ok(true)) => return Ok(Some(edge.to.clone())),
                            Some(Err(error)) => {
                                return Err(format!("condition '{name}' failed: {error}"))
                            }
                            Some(Ok(false)) | None => {}
                        }
                    }
                }
                // ADR 0076 — an "error" edge is NEVER taken on the success path; it is only
                // followed by `execute_node`'s own retry-exhausted branch (`find_error_edge`).
                EdgeType::Error => {}
            }
        }
        Ok(None)
    }

    /// Terminate the run as `Failed`: persisted, with one `RunFailed` event — the same terminal
    /// shape as a node whose retries are exhausted.
    async fn fail_run(
        &self,
        mut state: GraphState,
        error: String,
    ) -> Result<GraphState, RuntimeError> {
        state.status = GraphStatus::Failed;
        state.version += 1;
        state.updated_at = self.now_string();
        let persisted = self
            .persist_boundary(state, false, |persisted| {
                Some(RunEvent::RunFailed {
                    run_id: persisted.run_id.clone(),
                    error,
                    timestamp: self.now_string(),
                })
            })
            .await?;
        Ok(persisted)
    }

    fn check_transition_root(&self, run_id: &RunId) -> Result<(), RuntimeError> {
        if self
            .transitions
            .as_ref()
            .is_some_and(|transitions| &transitions.root != run_id)
        {
            return Err(TransitionError::Protocol(
                "run ID does not match the protected root".to_owned(),
            )
            .into());
        }
        Ok(())
    }

    fn emit(&self, event: RunEvent) {
        if let Some(transitions) = &self.transitions {
            transitions.events.push(event, EventDelivery::Durable);
        } else {
            self.events.emit(event);
        }
    }

    async fn persist_checkpoint(&self, state: GraphState) -> Result<GraphState, RuntimeError> {
        self.persist_boundary(state, false, |_| None).await
    }

    async fn persist_boundary(
        &self,
        state: GraphState,
        entry: bool,
        after_checkpoint: impl FnOnce(&GraphState) -> Option<RunEvent> + Send,
    ) -> Result<GraphState, RuntimeError> {
        let checkpoint = self.stamp_checkpoint(state);
        let id = checkpoint.id.0.clone();
        let Some(transitions) = &self.transitions else {
            let state = checkpoint.graph_state.clone();
            self.checkpointer.save(checkpoint.clone());
            if let Some(sink) = &self.checkpoint_sink {
                sink.keep(checkpoint)
                    .await
                    .map_err(|reason| RuntimeError::CheckpointSaveFailed(id, reason))?;
            }
            if let Some(event) = after_checkpoint(&state) {
                self.events.emit(event);
            }
            return Ok(state);
        };

        let state = &checkpoint.graph_state;
        let root = state.run_id == transitions.root;
        let per_node = transitions.mode == TransitionMode::PerNode;
        let status = state.status;
        let closing = after_checkpoint(state).or_else(|| {
            (status == GraphStatus::Completed).then(|| RunEvent::RunCompleted {
                run_id: state.run_id.clone(),
                timestamp: self.now_string(),
            })
        });
        let (events, observations) = {
            let mut pending = transitions
                .events
                .pending
                .lock()
                .expect("pending events mutex poisoned");
            if let Some(event) = closing {
                let delivery =
                    if per_node && !root && matches!(event, RunEvent::RunSuspended { .. }) {
                        EventDelivery::Deferred
                    } else {
                        EventDelivery::Durable
                    };
                pending.push(PendingEvent { event, delivery });
            }
            if !per_node && !(root && (entry || status != GraphStatus::Running)) {
                let state = checkpoint.graph_state.clone();
                self.checkpointer.save(checkpoint);
                return Ok(state);
            }
            let include_deferred =
                root && matches!(status, GraphStatus::Suspended | GraphStatus::Cancelled);
            let mut events = Vec::new();
            let mut observations = Vec::new();
            for item in pending.extract_if(.., |item| {
                !per_node
                    || (item.event.run_id() == &state.run_id
                        && item.delivery != EventDelivery::Deferred)
                    || (include_deferred && item.delivery == EventDelivery::Deferred)
            }) {
                if item.delivery == EventDelivery::ObserverOnly {
                    observations.push((events.len(), item.event));
                } else {
                    events.push(item.event);
                }
            }
            (events, observations)
        };
        let target = state.run_id.clone();
        let committed = transitions
            .sink
            .commit(TransitionBoundary { checkpoint, events })
            .await?;
        let state = committed.checkpoint.graph_state.clone();
        if !root && status == GraphStatus::Suspended && state.status == GraphStatus::Cancelled {
            transitions
                .events
                .pending
                .lock()
                .expect("pending events mutex poisoned")
                .retain(|item| {
                    !(item.delivery == EventDelivery::Deferred && item.event.run_id() == &target)
                });
        }
        self.checkpointer.save(committed.checkpoint);
        // A receipt can replace the closing event. Deliver the acknowledged lifecycle
        // events in their original positions around the observer-only events.
        let mut durable = committed.events.into_iter();
        let mut position = 0;
        for (next_position, observation) in observations {
            for event in durable.by_ref().take(next_position - position) {
                self.events.emit(event);
            }
            position = next_position;
            (transitions.events.observer)(&observation);
        }
        for event in durable {
            self.events.emit(event);
        }
        Ok(state)
    }

    fn write_checkpoint(&self, state: GraphState) -> (GraphState, Checkpoint) {
        let checkpoint = self.stamp_checkpoint(state);
        self.checkpointer.save(checkpoint.clone());
        (checkpoint.graph_state.clone(), checkpoint)
    }

    /// Stamp each boundary before building any event that historically followed the checkpoint.
    fn stamp_checkpoint(&self, mut state: GraphState) -> Checkpoint {
        // Only a run that can still be resumed needs the kept map results (ADR 0045 rev. 1 R4).
        if matches!(state.status, GraphStatus::Completed | GraphStatus::Failed) {
            state.channels.remove(MAP_RESULTS_KEY);
        }
        // A completed run needs no continuation (ADR 0053 D1). A child state it still holds is that
        // of an item its list no longer has.
        if matches!(
            state.status,
            GraphStatus::Completed | GraphStatus::Failed | GraphStatus::Cancelled
        ) {
            state.channels.remove(AGENT_RESUME_KEY);
            each_child(state.channels.get_mut(SUBGRAPH_STATES_KEY), &|child| {
                child.remove(AGENT_RESUME_KEY);
            });
        }
        let id = self.next_checkpoint_id(&state.run_id);
        state.checkpoint_id = Some(id.0.clone());
        Checkpoint {
            id,
            run_id: state.run_id.clone(),
            graph_state: state,
            created_at: self.now_string(),
        }
    }

    fn next_checkpoint_id(&self, run_id: &RunId) -> CheckpointId {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        CheckpointId(format!("{}:{}", run_id.0, n))
    }

    fn build_initial_channels(
        &self,
        initial: BTreeMap<String, Value>,
        graph: &GraphDefinition,
    ) -> BTreeMap<String, Value> {
        let mut channels: BTreeMap<String, Value> = BTreeMap::new();
        for (name, def) in &graph.channels {
            // Declarations initialize empty, but graph defaults and mapped
            // child input cannot establish approvals or engine bookkeeping. This is
            // shared by entry_state, top-level starts and every fresh child start.
            if ENGINE_OWNED_CHANNELS.contains(&name.as_str()) {
                let empty = if name == APPROVAL_IDS_CHANNEL {
                    serde_json::json!([])
                } else {
                    Value::Null
                };
                channels.insert(name.clone(), empty);
                continue;
            }
            let value = initial
                .get(name)
                .cloned()
                .or_else(|| def.default.clone())
                .unwrap_or(Value::Null);
            channels.insert(name.clone(), value);
        }
        for (name, value) in initial {
            if ENGINE_OWNED_CHANNELS.contains(&name.as_str()) {
                continue;
            }
            channels.entry(name).or_insert(value);
        }
        channels
    }

    fn apply_update(
        &self,
        channels: &mut BTreeMap<String, Value>,
        update: BTreeMap<String, Value>,
        graph: &GraphDefinition,
    ) {
        for (key, value) in update {
            let reducer = graph
                .channels
                .get(&key)
                .map(|def| def.reducer)
                .unwrap_or(ChannelReducer::Replace);
            match reducer {
                ChannelReducer::Replace => {
                    channels.insert(key, value);
                }
                ChannelReducer::Append => {
                    let mut items = match channels.remove(&key) {
                        Some(Value::Array(existing)) => existing,
                        // An uninitialised channel (Null / absent) starts empty.
                        Some(Value::Null) | None => Vec::new(),
                        Some(other) => vec![other],
                    };
                    match value {
                        Value::Array(incoming) => items.extend(incoming),
                        other => items.push(other),
                    }
                    channels.insert(key, Value::Array(items));
                }
                ChannelReducer::Merge => match value {
                    Value::Object(incoming) => {
                        let mut target = match channels.remove(&key) {
                            Some(Value::Object(existing)) => existing,
                            _ => serde_json::Map::new(),
                        };
                        for (field, field_value) in incoming {
                            target.insert(field, field_value);
                        }
                        channels.insert(key, Value::Object(target));
                    }
                    other => {
                        channels.insert(key, other);
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::interfaces::ConditionRegistry;

    use ailu_graph_core::{
        ChannelDefinition, ChannelReducer, EdgeDefinition, EdgeId, EdgeType, FanOut,
        GraphDefinition, GraphId, GraphStatus, NodeDefinition, NodeId, NodeType, RetryPolicy,
        RunId,
    };
    use serde_json::{json, Value};

    use super::*;
    use crate::interfaces::{
        sync_handler, InMemoryConditionRegistry, InMemoryNodeRegistry, NodeOutput,
    };

    fn node(id: &str, node_type: NodeType) -> NodeDefinition {
        NodeDefinition {
            id: NodeId::from(id),
            node_type,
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
            condition: condition.map(|c| c.to_owned()),
        }
    }

    fn channel(name: &str, reducer: ChannelReducer) -> (String, ChannelDefinition) {
        (
            name.to_owned(),
            ChannelDefinition {
                channel_type: "json".to_owned(),
                reducer,
                default: None,
                no_log: false,
            },
        )
    }

    fn upd(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    fn graph(
        nodes: Vec<NodeDefinition>,
        edges: Vec<EdgeDefinition>,
        entry: &str,
        channels: Vec<(String, ChannelDefinition)>,
    ) -> GraphDefinition {
        GraphDefinition {
            id: GraphId::from("g"),
            version: "0.0.0".to_owned(),
            name: "g".to_owned(),
            recursion_limit: None,
            channels: channels.into_iter().collect(),
            nodes,
            edges,
            entry_node_id: NodeId::from(entry),
            metadata: None,
        }
    }

    fn no_log_channel(name: &str) -> (String, ChannelDefinition) {
        (
            name.to_owned(),
            ChannelDefinition {
                channel_type: "json".to_owned(),
                reducer: ChannelReducer::Replace,
                default: None,
                no_log: true,
            },
        )
    }

    #[tokio::test]
    async fn no_log_channel_is_masked_in_events_but_checkpointed_in_full() {
        // ADR 0032: a no_log channel's value is masked in the emitted event but stored in full
        // in the run state (checkpointed) — durability ≠ observability.
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("emit"),
            sync_handler(|_s| {
                NodeOutput::update(upd(&[
                    ("secret", json!("hunter2")),
                    ("public", json!("ok")),
                ]))
            }),
        );
        let def = graph(
            vec![node("emit", NodeType::Action)],
            vec![],
            "emit",
            vec![
                no_log_channel("secret"),
                channel("public", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());
        let final_state = runtime
            .start(RunId::from("run-nolog"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(final_state.status, GraphStatus::Completed);
        // State (checkpointed) keeps the REAL value.
        assert_eq!(final_state.channels.get("secret"), Some(&json!("hunter2")));
        assert_eq!(final_state.channels.get("public"), Some(&json!("ok")));
        // The emitted NodeCompleted event MASKS the no-log channel, not the public one.
        let events = runtime.events().events();
        let output = events
            .iter()
            .find_map(|e| match e {
                RunEvent::NodeCompleted {
                    output, node_id, ..
                } if node_id.as_str() == "emit" => Some(output.clone()),
                _ => None,
            })
            .expect("a NodeCompleted event for emit");
        assert_eq!(output.get("secret"), Some(&json!("[REDACTED_NO_LOG]")));
        assert_eq!(output.get("public"), Some(&json!("ok")));
    }

    /// A two-node chain `a -> b` whose `a` handler flips `cancel` while it is running, so the
    /// kill switch is thrown DURING a node — the realistic case.
    fn cancellable_chain(
        cancel: &Arc<AtomicBool>,
        ran_b: &Arc<AtomicUsize>,
    ) -> (GraphDefinition, InMemoryNodeRegistry) {
        let mut nodes = InMemoryNodeRegistry::new();
        let flag = Arc::clone(cancel);
        nodes.register(
            NodeId::from("a"),
            sync_handler(move |_s| {
                flag.store(true, Ordering::SeqCst);
                NodeOutput::update(upd(&[("v", json!("a-done"))]))
            }),
        );
        let seen = Arc::clone(ran_b);
        nodes.register(
            NodeId::from("b"),
            sync_handler(move |_s| {
                seen.fetch_add(1, Ordering::SeqCst);
                NodeOutput::update(upd(&[("v", json!("b-done"))]))
            }),
        );
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("a->b", "a", "b", EdgeType::Default, None)],
            "a",
            vec![channel("v", ChannelReducer::Replace)],
        );
        (def, nodes)
    }

    #[tokio::test]
    async fn cancel_check_stops_the_run_at_the_next_node_boundary() {
        // ADR 0044: the seam is polled BETWEEN nodes. `a` runs to completion and checkpoints;
        // the loop then observes the cancellation before scheduling `b`, so `b` NEVER executes
        // and the run goes terminal as Cancelled.
        let cancel = Arc::new(AtomicBool::new(false));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (def, nodes) = cancellable_chain(&cancel, &ran_b);
        let observed = Arc::clone(&cancel);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_cancel_check(Arc::new(move || observed.load(Ordering::SeqCst)));

        let final_state = runtime
            .start(RunId::from("run-cancel"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(final_state.status, GraphStatus::Cancelled);
        assert_eq!(
            ran_b.load(Ordering::SeqCst),
            0,
            "the node after the boundary must never execute"
        );
        // `current_node_id` names the node that did NOT run — so a resume picks up exactly there.
        assert_eq!(final_state.current_node_id.as_str(), "b");
        // Cooperative, not pre-emptive: the node that WAS running finished and its update stuck.
        assert_eq!(final_state.channels.get("v"), Some(&json!("a-done")));
        // Terminal state is checkpointed BEFORE the event, so the run stays resumable/replayable.
        assert!(final_state.checkpoint_id.is_some());
        assert!(runtime
            .checkpointer()
            .load(&RunId::from("run-cancel"))
            .is_some());

        let events = runtime.events().events();
        let cancelled_at = events
            .iter()
            .find_map(|e| match e {
                RunEvent::RunCancelled { node_id, .. } => Some(node_id.clone()),
                _ => None,
            })
            .expect("a RunCancelled event is emitted for the lifecycle transition");
        assert_eq!(cancelled_at.as_str(), "b");
        // A cancelled run never also claims to have completed.
        assert!(!events
            .iter()
            .any(|e| matches!(e, RunEvent::RunCompleted { .. })));
    }

    #[tokio::test]
    async fn an_already_cancelled_check_stops_before_the_first_node() {
        // The seam is polled at the TOP of the loop, so a run cancelled before it starts does no
        // work at all — the kill switch is not a no-op just because nothing has run yet.
        let cancel = Arc::new(AtomicBool::new(true));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (def, nodes) = cancellable_chain(&cancel, &ran_b);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_cancel_check(Arc::new(move || true));

        let final_state = runtime
            .start(RunId::from("run-precancelled"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(final_state.status, GraphStatus::Cancelled);
        assert_eq!(final_state.current_node_id.as_str(), "a");
        assert_eq!(ran_b.load(Ordering::SeqCst), 0);
        // `a` never ran either, so the channel keeps its (absent) initial value.
        assert_eq!(final_state.channels.get("v"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn a_run_without_a_cancel_check_is_completely_unaffected() {
        // Regression guard for the backward-compatibility claim: no seam installed means the loop
        // behaves exactly as it did before ADR 0044.
        let cancel = Arc::new(AtomicBool::new(false));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (def, nodes) = cancellable_chain(&cancel, &ran_b);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let final_state = runtime
            .start(RunId::from("run-uncancelled"), BTreeMap::new())
            .await
            .unwrap();

        // `a` set the flag, but with no seam installed nobody is listening.
        assert!(cancel.load(Ordering::SeqCst));
        assert_eq!(final_state.status, GraphStatus::Completed);
        assert_eq!(ran_b.load(Ordering::SeqCst), 1);
        assert_eq!(final_state.channels.get("v"), Some(&json!("b-done")));
    }

    #[test]
    fn recorded_clock_replays_in_order_then_clamps() {
        // ADR 0038: a RecordedClock returns the recorded timestamps in call order, then
        // clamps to the last value when exhausted (drift-tolerant, never panics).
        let clock = crate::interfaces::RecordedClock::new(vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(clock.now_string(), "a");
        assert_eq!(clock.now_string(), "b");
        assert_eq!(clock.now_string(), "b"); // exhausted -> clamps to the last value
        assert_eq!(clock.now_string(), "b");
    }

    #[test]
    fn recording_clock_captures_exactly_the_sequence_it_returns() {
        // ADR 0038 layer 2b: a record-mode run wraps the real clock in a RecordingClock that
        // captures every now_string() it returns, in order — the sequence a RecordedClock replays.
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let clock = crate::interfaces::RecordingClock::new(
            Arc::new(crate::interfaces::SystemClock),
            Arc::clone(&recorded),
        );
        let a = clock.now_string();
        let b = clock.now_string();
        assert_eq!(recorded.lock().unwrap().clone(), vec![a, b]);
    }

    #[tokio::test]
    async fn injected_clock_drives_run_timestamps_not_the_wall_clock() {
        // ADR 0038 (replay-as-evidence): with a RecordedClock injected, the run's durable
        // timestamps come from the recorded sequence — never the wall clock. Sentinel values
        // ("100".."102") no real clock would ever produce prove the seam fully drives time.
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("emit"),
            sync_handler(|_s| NodeOutput::update(upd(&[("v", json!(1))]))),
        );
        let def = graph(
            vec![node("emit", NodeType::Action)],
            vec![],
            "emit",
            vec![channel("v", ChannelReducer::Replace)],
        );
        let recorded = vec!["100".to_owned(), "101".to_owned(), "102".to_owned()];
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_clock(Arc::new(crate::interfaces::RecordedClock::new(recorded)));
        let final_state = runtime
            .start(RunId::from("run-clock"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(final_state.status, GraphStatus::Completed);
        // created_at is the FIRST now_string() call -> the first recorded value.
        assert_eq!(final_state.created_at, "100");
        // every durable timestamp is a recorded/clamped value, never a 13-digit wall-clock millis.
        let allowed = ["100", "101", "102"];
        assert!(
            allowed.contains(&final_state.updated_at.as_str()),
            "updated_at {} should come from the recorded clock",
            final_state.updated_at
        );
    }

    #[tokio::test]
    async fn entry_state_is_a_replayable_seed_for_the_whole_run() {
        // ADR 0040: the surfaced entry state, seeded as a checkpoint, re-derives the WHOLE run via
        // replay_from — reaching the SAME final channels a fresh start reaches. This is the seam
        // verify-replay relies on (no invariant change: just a clock-free initial-state builder).
        let build = || {
            let mut nodes = InMemoryNodeRegistry::new();
            nodes.register(
                NodeId::from("first"),
                sync_handler(|_s| NodeOutput::update(upd(&[("count", json!(1))]))),
            );
            nodes.register(
                NodeId::from("second"),
                sync_handler(|s| {
                    let c = s
                        .channels
                        .get("count")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    NodeOutput::update(upd(&[("count", json!(c + 10))]))
                }),
            );
            let def = graph(
                vec![
                    node("first", NodeType::Action),
                    node("second", NodeType::Action),
                ],
                vec![edge("e1", "first", "second", EdgeType::Default, None)],
                "first",
                vec![channel("count", ChannelReducer::Replace)],
            );
            GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
        };

        // (1) shape: entry state is the un-run initial state — Running, at the entry node, version 0,
        // channels seeded, clock-free timestamps (so a record-mode run consumes no extra tick).
        let entry = build().entry_state(RunId::from("r-entry"), BTreeMap::new());
        assert_eq!(entry.status, GraphStatus::Running);
        assert_eq!(entry.current_node_id, NodeId::from("first"));
        assert_eq!(entry.version, 0);
        assert_eq!(entry.created_at, "0");
        assert_eq!(entry.updated_at, "0");
        assert!(entry.channels.contains_key("count"));

        // (2) baseline: a fresh start reaches count = 11 (1 then +10).
        let baseline = build()
            .start(RunId::from("r-base"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            baseline.channels.get("count").and_then(|v| v.as_i64()),
            Some(11)
        );

        // (3) seeding the entry state as a checkpoint + replay_from re-derives the SAME result.
        let rt = build();
        let seed = rt.entry_state(RunId::from("r-entry"), BTreeMap::new());
        rt.checkpointer().save(Checkpoint {
            id: CheckpointId("seed".to_owned()),
            run_id: RunId::from("r-entry"),
            graph_state: seed,
            created_at: "0".to_owned(),
        });
        let replayed = rt
            .replay_from(&RunId::from("r-entry"), &CheckpointId("seed".to_owned()))
            .await
            .unwrap();
        assert_eq!(replayed.status, GraphStatus::Completed);
        assert_eq!(
            replayed.channels.get("count").and_then(|v| v.as_i64()),
            Some(11)
        );
    }

    #[tokio::test]
    async fn runs_a_linear_two_node_graph_to_completion() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("first"),
            sync_handler(|_s| NodeOutput::update(upd(&[("count", json!(1))]))),
        );
        nodes.register(
            NodeId::from("second"),
            sync_handler(|s| {
                let current = s
                    .channels
                    .get("count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                NodeOutput::update(upd(&[("count", json!(current + 10))]))
            }),
        );

        let def = graph(
            vec![
                node("first", NodeType::Action),
                node("second", NodeType::Action),
            ],
            vec![edge("e1", "first", "second", EdgeType::Default, None)],
            "first",
            vec![channel("count", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-1"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("count"), Some(&json!(11)));
        assert!(state.checkpoint_id.is_some());
    }

    #[tokio::test]
    async fn suspends_at_a_human_gate_and_resumes_to_completion() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("draft"),
            sync_handler(|_s| NodeOutput::update(upd(&[("approved", json!(false))]))),
        );
        nodes.register(
            NodeId::from("publish"),
            sync_handler(|_s| NodeOutput::update(upd(&[("approved", json!(true))]))),
        );

        let def = graph(
            vec![
                node("draft", NodeType::Action),
                node("review", NodeType::HumanGate),
                node("publish", NodeType::Action),
            ],
            vec![
                edge("e1", "draft", "review", EdgeType::Default, None),
                edge("e2", "review", "publish", EdgeType::Default, None),
            ],
            "draft",
            vec![channel("approved", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let suspended = runtime
            .start(RunId::from("run-2"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(suspended.current_node_id, NodeId::from("review"));

        let resumed = runtime.resume(&RunId::from("run-2")).await.unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(resumed.channels.get("approved"), Some(&json!(true)));

        let events = runtime.events().events();
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::RunSuspended { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::RunResumed { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::RunCompleted { .. })));
    }

    #[tokio::test]
    async fn routes_through_a_named_conditional_edge() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("start"),
            sync_handler(|_s| NodeOutput::update(upd(&[("score", json!(5))]))),
        );
        nodes.register(
            NodeId::from("high"),
            sync_handler(|_s| NodeOutput::update(upd(&[("path", json!("high"))]))),
        );
        nodes.register(
            NodeId::from("low"),
            sync_handler(|_s| NodeOutput::update(upd(&[("path", json!("low"))]))),
        );

        let mut conditions = InMemoryConditionRegistry::new();
        conditions.register(
            "isHigh".to_owned(),
            Box::new(|s| {
                s.channels
                    .get("score")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    >= 3
            }),
        );
        conditions.register(
            "isLow".to_owned(),
            Box::new(|s| {
                s.channels
                    .get("score")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    < 3
            }),
        );

        let def = graph(
            vec![
                node("start", NodeType::Action),
                node("high", NodeType::Action),
                node("low", NodeType::Action),
            ],
            vec![
                edge("e1", "start", "high", EdgeType::Conditional, Some("isHigh")),
                edge("e2", "start", "low", EdgeType::Conditional, Some("isLow")),
            ],
            "start",
            vec![
                channel("score", ChannelReducer::Replace),
                channel("path", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, conditions);

        let state = runtime
            .start(RunId::from("run-3"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.channels.get("path"), Some(&json!("high")));
    }

    #[tokio::test]
    async fn append_reducer_accumulates_into_an_array() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("a"),
            sync_handler(|_s| NodeOutput::update(upd(&[("log", json!("x"))]))),
        );

        let def = graph(
            vec![node("a", NodeType::Action)],
            vec![],
            "a",
            vec![channel("log", ChannelReducer::Append)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-4"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.channels.get("log"), Some(&json!(["x"])));
    }

    #[tokio::test]
    async fn interrupts_then_resumes_after_a_state_update() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("act"),
            sync_handler(|s| {
                let approved = s
                    .channels
                    .get("approved")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if approved {
                    NodeOutput::update(upd(&[("done", json!(true))]))
                } else {
                    NodeOutput::interrupt("approval-required", upd(&[("pending", json!(true))]))
                }
            }),
        );
        let def = graph(
            vec![node("act", NodeType::Action)],
            vec![],
            "act",
            vec![
                channel("approved", ChannelReducer::Replace),
                channel("done", ChannelReducer::Replace),
                channel("pending", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let suspended = runtime
            .start(RunId::from("run-i"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(suspended.channels.get("pending"), Some(&json!(true)));

        runtime
            .update_state(&RunId::from("run-i"), upd(&[("approved", json!(true))]))
            .unwrap();
        let done = runtime.resume(&RunId::from("run-i")).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(done.channels.get("done"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn fans_out_to_parallel_branches_then_joins() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("split"),
            sync_handler(|_s| NodeOutput::update(upd(&[("a", json!(1))]))),
        );
        nodes.register(
            NodeId::from("b1"),
            sync_handler(|_s| NodeOutput::update(upd(&[("b", json!(2))]))),
        );
        nodes.register(
            NodeId::from("b2"),
            sync_handler(|_s| NodeOutput::update(upd(&[("c", json!(3))]))),
        );
        nodes.register(
            NodeId::from("join"),
            sync_handler(|_s| NodeOutput::update(upd(&[("joined", json!(true))]))),
        );

        let split = NodeDefinition {
            fan_out: Some(FanOut {
                parallel_to: vec![NodeId::from("b1"), NodeId::from("b2")],
                join_at: NodeId::from("join"),
            }),
            ..node("split", NodeType::Action)
        };
        let def = graph(
            vec![
                split,
                node("b1", NodeType::Action),
                node("b2", NodeType::Action),
                node("join", NodeType::Action),
            ],
            vec![],
            "split",
            vec![
                channel("a", ChannelReducer::Replace),
                channel("b", ChannelReducer::Replace),
                channel("c", ChannelReducer::Replace),
                channel("joined", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-f"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("b"), Some(&json!(2)));
        assert_eq!(state.channels.get("c"), Some(&json!(3)));
        assert_eq!(state.channels.get("joined"), Some(&json!(true)));
    }

    fn fan_out_graph(branch_retry: Option<u32>) -> GraphDefinition {
        let split = NodeDefinition {
            fan_out: Some(FanOut {
                parallel_to: vec![NodeId::from("ok"), NodeId::from("flaky")],
                join_at: NodeId::from("join"),
            }),
            ..node("split", NodeType::Action)
        };
        let flaky = NodeDefinition {
            retry_policy: branch_retry.map(|max_attempts| RetryPolicy {
                max_attempts,
                backoff_ms: 0,
            }),
            ..node("flaky", NodeType::Action)
        };
        graph(
            vec![
                split,
                node("ok", NodeType::Action),
                flaky,
                node("join", NodeType::Action),
            ],
            vec![],
            "split",
            vec![
                channel("ok", ChannelReducer::Replace),
                channel("flaky", ChannelReducer::Replace),
                channel("joined", ChannelReducer::Replace),
            ],
        )
    }

    fn fan_out_nodes(flaky: Option<crate::interfaces::NodeHandler>) -> InMemoryNodeRegistry {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("split"),
            sync_handler(|_s| NodeOutput::update(BTreeMap::new())),
        );
        nodes.register(
            NodeId::from("ok"),
            sync_handler(|_s| NodeOutput::update(upd(&[("ok", json!(true))]))),
        );
        if let Some(flaky) = flaky {
            nodes.register(NodeId::from("flaky"), flaky);
        }
        nodes.register(
            NodeId::from("join"),
            sync_handler(|_s| NodeOutput::update(upd(&[("joined", json!(true))]))),
        );
        nodes
    }

    #[tokio::test]
    async fn a_failing_fan_out_branch_fails_the_run() {
        let nodes = fan_out_nodes(Some(sync_handler(|_s| NodeOutput::failure("upstream 500"))));
        let runtime =
            GraphRuntime::new(fan_out_graph(None), nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-fan-fail"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Failed);
        assert_ne!(
            state.channels.get("joined"),
            Some(&json!(true)),
            "the join must not run"
        );
        let events = runtime.events().events();
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::NodeFailed { node_id, .. } if node_id.as_str() == "flaky"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::RunFailed { error, .. } if error.contains("flaky")
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            RunEvent::NodeCompleted { node_id, .. } if node_id.as_str() == "flaky"
        )));
    }

    #[tokio::test]
    async fn a_fan_out_branch_is_retried_per_its_retry_policy() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let nodes = fan_out_nodes(Some(sync_handler(move |_s| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                NodeOutput::failure("transient")
            } else {
                NodeOutput::update(upd(&[("flaky", json!("recovered"))]))
            }
        })));
        let runtime = GraphRuntime::new(
            fan_out_graph(Some(2)),
            nodes,
            InMemoryConditionRegistry::new(),
        );

        let state = runtime
            .start(RunId::from("run-fan-retry"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.channels.get("flaky"), Some(&json!("recovered")));
        assert_eq!(state.channels.get("joined"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn a_failing_fan_out_branch_is_attempted_exactly_max_attempts_times() {
        // No policy means one attempt; a policy of 3 means three. Each failure is
        // reported once, numbered from 1, with the default `Unknown` category.
        for (policy, expected) in [(None, vec![1]), (Some(3), vec![1, 2, 3])] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let nodes = fan_out_nodes(Some(sync_handler(move |_s| {
                counter.fetch_add(1, Ordering::SeqCst);
                NodeOutput::failure("upstream 500")
            })));
            let runtime = GraphRuntime::new(
                fan_out_graph(policy),
                nodes,
                InMemoryConditionRegistry::new(),
            );

            let state = runtime
                .start(RunId::from("run-fan-exhausted"), BTreeMap::new())
                .await
                .unwrap();

            assert_eq!(state.status, GraphStatus::Failed);
            assert_eq!(calls.load(Ordering::SeqCst), expected.len(), "{policy:?}");
            let failures: Vec<(u32, FailureCategory)> = runtime
                .events()
                .events()
                .iter()
                .filter_map(|event| match event {
                    RunEvent::NodeFailed {
                        node_id,
                        attempt,
                        category,
                        ..
                    } if node_id.as_str() == "flaky" => Some((*attempt, *category)),
                    _ => None,
                })
                .collect();
            let unknown: Vec<(u32, FailureCategory)> = expected
                .iter()
                .map(|attempt| (*attempt, FailureCategory::Unknown))
                .collect();
            assert_eq!(failures, unknown, "{policy:?}");
        }
    }

    #[tokio::test]
    async fn a_fan_out_branch_cannot_suspend_or_be_missing() {
        let nodes = fan_out_nodes(Some(sync_handler(|_s| {
            NodeOutput::wait_for_signal("approval")
        })));
        let runtime =
            GraphRuntime::new(fan_out_graph(None), nodes, InMemoryConditionRegistry::new());
        let state = runtime
            .start(RunId::from("run-fan-suspend"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Failed);

        let runtime = GraphRuntime::new(
            fan_out_graph(None),
            fan_out_nodes(None),
            InMemoryConditionRegistry::new(),
        );
        assert_eq!(
            runtime
                .start(RunId::from("run-fan-missing"), BTreeMap::new())
                .await,
            Err(RuntimeError::NoHandler("flaky".to_owned()))
        );
    }

    #[tokio::test]
    async fn fan_out_merges_branch_updates_in_declared_order() {
        // Two branches append to the same channel. The deterministic-merge invariant
        // (ADR 0015) requires the result to fold in `parallel_to` order — b1 then b2 —
        // no matter which branch future settles first.
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("split"),
            sync_handler(|_s| NodeOutput::update(upd(&[("seed", json!(true))]))),
        );
        nodes.register(
            NodeId::from("b1"),
            sync_handler(|_s| NodeOutput::update(upd(&[("log", json!("first"))]))),
        );
        nodes.register(
            NodeId::from("b2"),
            sync_handler(|_s| NodeOutput::update(upd(&[("log", json!("second"))]))),
        );
        nodes.register(
            NodeId::from("join"),
            sync_handler(|_s| NodeOutput::update(upd(&[("joined", json!(true))]))),
        );

        let split = NodeDefinition {
            fan_out: Some(FanOut {
                parallel_to: vec![NodeId::from("b1"), NodeId::from("b2")],
                join_at: NodeId::from("join"),
            }),
            ..node("split", NodeType::Action)
        };
        let def = graph(
            vec![
                split,
                node("b1", NodeType::Action),
                node("b2", NodeType::Action),
                node("join", NodeType::Action),
            ],
            vec![],
            "split",
            vec![
                channel("seed", ChannelReducer::Replace),
                channel("log", ChannelReducer::Append),
                channel("joined", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-fan-order"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("log"), Some(&json!(["first", "second"])));
        assert_eq!(state.channels.get("joined"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn fan_out_branches_run_concurrently() {
        // Proof of real concurrency: both branches rendezvous on a 2-party barrier.
        // If the runtime executed branches sequentially, the first `wait()` would
        // block forever (the second party never arrives) and the run would deadlock.
        // It completes only because both branch futures are in flight at once.
        use std::sync::Arc;
        use std::time::Duration;

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let b1_barrier = Arc::clone(&barrier);
        let b2_barrier = Arc::clone(&barrier);

        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("split"),
            sync_handler(|_s| NodeOutput::update(upd(&[("seed", json!(true))]))),
        );
        nodes.register(
            NodeId::from("b1"),
            Box::new(move |_s| {
                let barrier = Arc::clone(&b1_barrier);
                Box::pin(async move {
                    barrier.wait().await;
                    NodeOutput::update(upd(&[("b", json!(1))]))
                })
            }),
        );
        nodes.register(
            NodeId::from("b2"),
            Box::new(move |_s| {
                let barrier = Arc::clone(&b2_barrier);
                Box::pin(async move {
                    barrier.wait().await;
                    NodeOutput::update(upd(&[("c", json!(2))]))
                })
            }),
        );
        nodes.register(
            NodeId::from("join"),
            sync_handler(|_s| NodeOutput::update(upd(&[("joined", json!(true))]))),
        );

        let split = NodeDefinition {
            fan_out: Some(FanOut {
                parallel_to: vec![NodeId::from("b1"), NodeId::from("b2")],
                join_at: NodeId::from("join"),
            }),
            ..node("split", NodeType::Action)
        };
        let def = graph(
            vec![
                split,
                node("b1", NodeType::Action),
                node("b2", NodeType::Action),
                node("join", NodeType::Action),
            ],
            vec![],
            "split",
            vec![
                channel("seed", ChannelReducer::Replace),
                channel("b", ChannelReducer::Replace),
                channel("c", ChannelReducer::Replace),
                channel("joined", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.start(RunId::from("run-fan-conc"), BTreeMap::new()),
        )
        .await
        .expect("fan-out branches did not deadlock (ran concurrently)")
        .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("b"), Some(&json!(1)));
        assert_eq!(state.channels.get("c"), Some(&json!(2)));
        assert_eq!(state.channels.get("joined"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn fan_out_branches_see_the_same_pre_fan_out_snapshot() {
        // Map-reduce semantics: each branch observes the channels as they were BEFORE
        // the fan-out, never a sibling's write. b1 writes `shared`; b2 reads it and
        // must NOT see b1's value (it sees the pre-fan-out absence).
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("split"),
            sync_handler(|_s| NodeOutput::update(upd(&[("seed", json!(true))]))),
        );
        nodes.register(
            NodeId::from("b1"),
            sync_handler(|_s| NodeOutput::update(upd(&[("shared", json!("from-b1"))]))),
        );
        nodes.register(
            NodeId::from("b2"),
            sync_handler(|s| {
                // Whatever b1 wrote must be invisible here.
                let saw = s.channels.get("shared").cloned().unwrap_or(Value::Null);
                NodeOutput::update(upd(&[("b2_saw", saw)]))
            }),
        );
        nodes.register(
            NodeId::from("join"),
            sync_handler(|_s| NodeOutput::update(upd(&[("joined", json!(true))]))),
        );

        let split = NodeDefinition {
            fan_out: Some(FanOut {
                parallel_to: vec![NodeId::from("b1"), NodeId::from("b2")],
                join_at: NodeId::from("join"),
            }),
            ..node("split", NodeType::Action)
        };
        let def = graph(
            vec![
                split,
                node("b1", NodeType::Action),
                node("b2", NodeType::Action),
                node("join", NodeType::Action),
            ],
            vec![],
            "split",
            vec![
                channel("seed", ChannelReducer::Replace),
                channel("shared", ChannelReducer::Replace),
                channel("b2_saw", ChannelReducer::Replace),
                channel("joined", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-fan-snap"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.channels.get("b2_saw"), Some(&Value::Null));
        assert_eq!(state.channels.get("shared"), Some(&json!("from-b1")));
    }

    #[tokio::test]
    async fn enforces_the_recursion_limit_on_a_cycle() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("a"),
            sync_handler(|_s| NodeOutput::update(upd(&[("n", json!(1))]))),
        );
        nodes.register(
            NodeId::from("b"),
            sync_handler(|_s| NodeOutput::update(upd(&[("n", json!(2))]))),
        );

        let mut def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![
                edge("e1", "a", "b", EdgeType::Default, None),
                edge("e2", "b", "a", EdgeType::Default, None),
            ],
            "a",
            vec![channel("n", ChannelReducer::Replace)],
        );
        def.recursion_limit = Some(5);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let result = runtime.start(RunId::from("run-r"), BTreeMap::new()).await;
        assert!(matches!(result, Err(RuntimeError::RecursionLimit(_))));
    }

    fn failed_attempts(runtime: &GraphRuntime) -> Vec<u32> {
        runtime
            .events()
            .events()
            .iter()
            .filter_map(|event| match event {
                RunEvent::NodeFailed { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn retries_a_failing_node_and_succeeds_on_the_second_attempt() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_handler = Arc::clone(&calls);
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("flaky"),
            sync_handler(move |_s| {
                if calls_in_handler.fetch_add(1, Ordering::SeqCst) == 0 {
                    NodeOutput::failure("transient boom")
                } else {
                    NodeOutput::update(upd(&[("done", json!(true))]))
                }
            }),
        );

        let flaky = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 2,
                backoff_ms: 10,
            }),
            ..node("flaky", NodeType::Action)
        };
        let def = graph(
            vec![flaky],
            vec![],
            "flaky",
            vec![channel("done", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-retry"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("done"), Some(&json!(true)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(failed_attempts(&runtime), vec![1]);
        assert!(runtime
            .events()
            .events()
            .iter()
            .any(|e| matches!(e, RunEvent::RunCompleted { .. })));
    }

    #[tokio::test]
    async fn fails_the_run_after_retries_are_exhausted() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("doomed"),
            sync_handler(|_s| NodeOutput::failure("boom")),
        );
        let doomed = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 2,
                backoff_ms: 0,
            }),
            ..node("doomed", NodeType::Action)
        };
        let def = graph(vec![doomed], vec![], "doomed", vec![]);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-exhausted"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Failed);
        assert_eq!(failed_attempts(&runtime), vec![1, 2]);
        let events = runtime.events().events();
        assert!(!events
            .iter()
            .any(|e| matches!(e, RunEvent::RunCompleted { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::RunFailed { .. })));
        // The terminal Failed state is checkpointed.
        let latest = runtime
            .checkpointer()
            .load(&RunId::from("run-exhausted"))
            .unwrap();
        assert_eq!(latest.graph_state.status, GraphStatus::Failed);
    }

    #[tokio::test]
    async fn routes_to_an_error_edge_once_retries_are_exhausted_instead_of_failing_the_run() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("doomed"),
            sync_handler(|_s| {
                NodeOutput::failure_with_category("boom", FailureCategory::Permanent)
            }),
        );
        nodes.register(
            NodeId::from("handler"),
            sync_handler(|_s| NodeOutput::update(upd(&[("handled", json!(true))]))),
        );
        let doomed = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 2,
                backoff_ms: 0,
            }),
            ..node("doomed", NodeType::Action)
        };
        let def = graph(
            vec![doomed, node("handler", NodeType::Action)],
            vec![edge("e-error", "doomed", "handler", EdgeType::Error, None)],
            "doomed",
            vec![channel("handled", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-error-edge"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("handled"), Some(&json!(true)));
        let last_error = state.channels.get("__lastError").expect("__lastError set");
        assert_eq!(last_error.get("category"), Some(&json!("permanent")));

        let events = runtime.events().events();
        assert!(!events
            .iter()
            .any(|e| matches!(e, RunEvent::RunFailed { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::NodeErrorRouted { .. })));
    }

    #[tokio::test]
    async fn fails_immediately_when_the_node_has_no_retry_policy() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_handler = Arc::clone(&calls);
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("solo"),
            sync_handler(move |_s| {
                calls_in_handler.fetch_add(1, Ordering::SeqCst);
                NodeOutput::failure("no second chance")
            }),
        );
        let def = graph(vec![node("solo", NodeType::Action)], vec![], "solo", vec![]);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-noretry"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Failed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_attempts(&runtime), vec![1]);
    }

    #[tokio::test]
    async fn a_retry_policy_of_one_attempt_runs_the_node_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_handler = Arc::clone(&calls);
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("once"),
            sync_handler(move |_s| {
                calls_in_handler.fetch_add(1, Ordering::SeqCst);
                NodeOutput::failure("boom")
            }),
        );
        let once = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 1,
                backoff_ms: 0,
            }),
            ..node("once", NodeType::Action)
        };
        let def = graph(vec![once], vec![], "once", vec![]);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let state = runtime
            .start(RunId::from("run-once"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Failed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_attempts(&runtime), vec![1]);
    }

    /// Each event as `type` or `type:nodeId`, in emission order.
    fn event_trace(runtime: &GraphRuntime) -> Vec<String> {
        runtime
            .events()
            .events()
            .iter()
            .map(|event| {
                let value = serde_json::to_value(event).expect("event serializes");
                let kind = value["type"].as_str().expect("event type").to_owned();
                match value.get("nodeId").and_then(Value::as_str) {
                    Some(node_id) => format!("{kind}:{node_id}"),
                    None => kind,
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn failed_attempts_write_no_checkpoint_and_the_failure_writes_one() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("doomed"),
            sync_handler(|_s| NodeOutput::failure("boom")),
        );
        let doomed = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 3,
                backoff_ms: 0,
            }),
            ..node("doomed", NodeType::Action)
        };
        let def = graph(vec![doomed], vec![], "doomed", vec![]);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());
        let run_id = RunId::from("run-exhausted-trace");

        runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(
            event_trace(&runtime),
            vec![
                "node_started:doomed",
                "node_failed:doomed",
                "node_failed:doomed",
                "node_failed:doomed",
                "run_failed",
            ]
        );
        assert_eq!(failed_attempts(&runtime), vec![1, 2, 3]);
        // The entry checkpoint, then one for the terminal failure under a new version.
        let checkpoints: Vec<(u64, GraphStatus)> = runtime
            .checkpoints(&run_id)
            .iter()
            .map(|cp| (cp.graph_state.version, cp.graph_state.status))
            .collect();
        assert_eq!(
            checkpoints,
            vec![(0, GraphStatus::Running), (1, GraphStatus::Failed)]
        );
    }

    #[tokio::test]
    async fn an_error_edge_reroute_records_the_final_failure_and_is_checkpointed() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("doomed"),
            sync_handler(|_s| NodeOutput::failure("boom")),
        );
        nodes.register(
            NodeId::from("handler"),
            sync_handler(|_s| NodeOutput::update(upd(&[("handled", json!(true))]))),
        );
        let doomed = NodeDefinition {
            retry_policy: Some(RetryPolicy {
                max_attempts: 2,
                backoff_ms: 0,
            }),
            ..node("doomed", NodeType::Action)
        };
        let def = graph(
            vec![doomed, node("handler", NodeType::Action)],
            vec![edge("e-error", "doomed", "handler", EdgeType::Error, None)],
            "doomed",
            vec![channel("handled", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());
        let run_id = RunId::from("run-error-edge-trace");

        let state = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();

        let expected_error = json!({
            "nodeId": "doomed",
            "message": "boom",
            "category": "unknown",
            "attempt": 2
        });
        assert_eq!(state.channels.get("__lastError"), Some(&expected_error));
        assert_eq!(
            event_trace(&runtime),
            vec![
                "node_started:doomed",
                "node_failed:doomed",
                "node_failed:doomed",
                "node_error_routed:doomed",
                "node_started:handler",
                "node_completed:handler",
                "run_completed",
            ]
        );
        // The reroute is checkpointed under a new version before the error handler runs.
        let checkpoints = runtime.checkpoints(&run_id);
        let rerouted = &checkpoints[1].graph_state;
        assert_eq!(rerouted.current_node_id, NodeId::from("handler"));
        assert_eq!(rerouted.status, GraphStatus::Running);
        assert_eq!(rerouted.channels.get("__lastError"), Some(&expected_error));
        assert_eq!(rerouted.channels.get("handled"), Some(&Value::Null));
        assert!(rerouted.version > checkpoints[0].graph_state.version);
    }

    fn counter_graph_runtime() -> GraphRuntime {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("first"),
            sync_handler(|_s| NodeOutput::update(upd(&[("count", json!(1))]))),
        );
        nodes.register(
            NodeId::from("second"),
            sync_handler(|s| {
                let current = s
                    .channels
                    .get("count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                NodeOutput::update(upd(&[("count", json!(current + 10))]))
            }),
        );
        let def = graph(
            vec![
                node("first", NodeType::Action),
                node("second", NodeType::Action),
            ],
            vec![edge("e1", "first", "second", EdgeType::Default, None)],
            "first",
            vec![channel("count", ChannelReducer::Replace)],
        );
        GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
    }

    #[tokio::test]
    async fn replay_from_forks_a_new_run_from_an_early_checkpoint() {
        let runtime = counter_graph_runtime();
        let run_id = RunId::from("run-tt");
        let original = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(original.status, GraphStatus::Completed);

        let checkpoints = runtime.checkpoints(&run_id);
        // The checkpoint persisted after node 1: node 2 is next, run still running.
        let after_first = checkpoints
            .iter()
            .find(|cp| {
                cp.graph_state.current_node_id == NodeId::from("second")
                    && cp.graph_state.status == GraphStatus::Running
                    && cp.graph_state.channels.get("count") == Some(&json!(1))
            })
            .cloned()
            .expect("checkpoint after node 1");
        let original_checkpoint_count = checkpoints.len();

        let fork = runtime.replay_from(&run_id, &after_first.id).await.unwrap();

        assert_eq!(fork.status, GraphStatus::Completed);
        assert_ne!(fork.run_id, run_id);
        assert!(fork.run_id.0.starts_with("run-tt:fork:"));
        assert_eq!(fork.channels.get("count"), Some(&json!(11)));

        // Original run untouched: its checkpoint history did not grow.
        assert_eq!(
            runtime.checkpoints(&run_id).len(),
            original_checkpoint_count
        );
        // The fork has its own checkpoints, all under the fork run id.
        let fork_checkpoints = runtime.checkpoints(&fork.run_id);
        assert!(!fork_checkpoints.is_empty());
        assert!(fork_checkpoints.iter().all(|cp| cp.run_id == fork.run_id));
    }

    #[tokio::test]
    async fn replay_from_rejects_a_checkpoint_belonging_to_another_run() {
        let runtime = counter_graph_runtime();
        let run_a = RunId::from("run-a");
        let run_b = RunId::from("run-b");
        runtime.start(run_a.clone(), BTreeMap::new()).await.unwrap();
        runtime.start(run_b.clone(), BTreeMap::new()).await.unwrap();

        let checkpoint_of_a = runtime
            .checkpoints(&run_a)
            .first()
            .cloned()
            .expect("run-a checkpoint");

        let err = runtime
            .replay_from(&run_b, &checkpoint_of_a.id)
            .await
            .unwrap_err();
        assert!(matches!(err, RuntimeError::CheckpointNotFound(_, _)));
    }

    #[tokio::test]
    async fn observers_registered_before_start_see_ordered_lifecycle_events() {
        let runtime = counter_graph_runtime();
        let seen: Arc<Mutex<Vec<RunEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        runtime.on_event(Box::new(move |event| {
            sink.lock().unwrap().push(event.clone())
        }));

        runtime
            .start(RunId::from("run-obs"), BTreeMap::new())
            .await
            .unwrap();

        let events = seen.lock().unwrap();
        for node_name in ["first", "second"] {
            let started = events
                .iter()
                .position(|e| {
                    matches!(e, RunEvent::NodeStarted { node_id, .. } if node_id.as_str() == node_name)
                })
                .expect("node_started observed");
            let completed = events
                .iter()
                .position(|e| {
                    matches!(e, RunEvent::NodeCompleted { node_id, .. } if node_id.as_str() == node_name)
                })
                .expect("node_completed observed");
            assert!(started < completed);
        }
        assert!(matches!(events.last(), Some(RunEvent::RunCompleted { .. })));
        // The observer saw exactly what the bus recorded, in the same order.
        assert_eq!(*events, runtime.events().events());
    }

    #[tokio::test]
    async fn runs_a_subgraph_node_mapping_channels_in_and_out() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("pre"),
            sync_handler(|_s| NodeOutput::update(upd(&[("x", json!(21))]))),
        );
        // Child node: doubles the mapped-in value.
        nodes.register(
            NodeId::from("c1"),
            sync_handler(|s| {
                let v = s
                    .channels
                    .get("child_in")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                NodeOutput::update(upd(&[("child_out", json!(v * 2))]))
            }),
        );

        let child = GraphDefinition {
            id: GraphId::from("child"),
            ..graph(
                vec![node("c1", NodeType::Action)],
                vec![],
                "c1",
                vec![
                    channel("child_in", ChannelReducer::Replace),
                    channel("child_out", ChannelReducer::Replace),
                ],
            )
        };

        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("child")),
            input_mapping: Some(
                [("child_in".to_owned(), "x".to_owned())]
                    .into_iter()
                    .collect(),
            ),
            output_mapping: Some(
                [("y".to_owned(), "child_out".to_owned())]
                    .into_iter()
                    .collect(),
            ),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![node("pre", NodeType::Action), sub_node],
            vec![edge("e1", "pre", "sub", EdgeType::Default, None)],
            "pre",
            vec![
                channel("x", ChannelReducer::Replace),
                channel("y", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        let state = runtime
            .start(RunId::from("run-sub"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        // 21 mapped in → doubled to 42 → mapped back out to `y`.
        assert_eq!(state.channels.get("y"), Some(&json!(42)));
    }

    #[tokio::test]
    async fn suspends_when_a_subgraph_hits_an_internal_gate_then_resumes() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("c_draft"),
            sync_handler(|_s| NodeOutput::update(upd(&[("drafted", json!(true))]))),
        );
        nodes.register(
            NodeId::from("c_publish"),
            sync_handler(|_s| NodeOutput::update(upd(&[("child_out", json!("published"))]))),
        );
        nodes.register(
            NodeId::from("after"),
            sync_handler(|_s| NodeOutput::update(upd(&[("done", json!(true))]))),
        );

        let child = GraphDefinition {
            id: GraphId::from("child"),
            ..graph(
                vec![
                    node("c_draft", NodeType::Action),
                    node("c_gate", NodeType::HumanGate),
                    node("c_publish", NodeType::Action),
                ],
                vec![
                    edge("ce1", "c_draft", "c_gate", EdgeType::Default, None),
                    edge("ce2", "c_gate", "c_publish", EdgeType::Default, None),
                ],
                "c_draft",
                vec![
                    channel("drafted", ChannelReducer::Replace),
                    channel("child_out", ChannelReducer::Replace),
                ],
            )
        };

        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("child")),
            output_mapping: Some(
                [("result".to_owned(), "child_out".to_owned())]
                    .into_iter()
                    .collect(),
            ),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node, node("after", NodeType::Action)],
            vec![edge("e1", "sub", "after", EdgeType::Default, None)],
            "sub",
            vec![
                channel("result", ChannelReducer::Replace),
                channel("done", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        // The internal gate suspends the parent AT the subgraph node.
        let suspended = runtime
            .start(RunId::from("run-subgate"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(suspended.current_node_id, NodeId::from("sub"));

        // Parent resume re-attaches to the child, advances past its gate, completes,
        // maps the child output out, and routes on to `after`.
        let resumed = runtime.resume(&RunId::from("run-subgate")).await.unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(resumed.channels.get("result"), Some(&json!("published")));
        assert_eq!(resumed.channels.get("done"), Some(&json!(true)));
    }

    /// A minimal one-node child used by the `map_subgraph` tests below: doubles `in` into `out`.
    fn doubler_child() -> (InMemoryNodeRegistry, GraphDefinition) {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("calc"),
            sync_handler(|s| {
                let v = s.channels.get("in").and_then(|v| v.as_i64()).unwrap_or(0);
                NodeOutput::update(upd(&[("out", json!(v * 2))]))
            }),
        );
        let child = GraphDefinition {
            id: GraphId::from("doubler"),
            ..graph(
                vec![node("calc", NodeType::Action)],
                vec![],
                "calc",
                vec![
                    channel("in", ChannelReducer::Replace),
                    channel("out", ChannelReducer::Replace),
                ],
            )
        };
        (nodes, child)
    }

    #[tokio::test]
    async fn map_subgraph_fans_out_over_an_array_channel_concurrently_preserving_input_order() {
        let (nodes, child) = doubler_child();
        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("doubler")),
            // Empty input_mapping (not None): no shared parent context — only the item's own
            // fields seed the child, avoiding a leaked copy of the PARENT's own `items`/`results`
            // channels (matches `apply_input_mapping`'s existing single-child semantics: None
            // copies everything, an explicit — even empty — map copies exactly what's named).
            input_mapping: Some(BTreeMap::new()),
            output_mapping: Some(
                [
                    ("in".to_owned(), "in".to_owned()),
                    ("out".to_owned(), "out".to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node],
            vec![],
            "sub",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        let initial = upd(&[("items", json!([{"in": 1}, {"in": 2}, {"in": 3}]))]);
        let state = runtime
            .start(RunId::from("run-map-sub"), initial)
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(
            state.channels.get("results"),
            Some(&json!([{"in": 1, "out": 2}, {"in": 2, "out": 4}, {"in": 3, "out": 6}]))
        );
    }

    #[tokio::test]
    async fn map_subgraph_with_no_items_writes_an_empty_join_deterministically() {
        let (nodes, child) = doubler_child();
        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("doubler")),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node],
            vec![],
            "sub",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        // No `items` channel seeded at all — matches map_node_handler's identical fallback.
        let state = runtime
            .start(RunId::from("run-map-sub-empty"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("results"), Some(&json!([])));
    }

    /// ADR 0050: a present `over_channel` that is not an array fails the node, with a message
    /// naming the node, the channel and the type got; a `null` one stays a no-op.
    #[tokio::test]
    async fn map_subgraph_over_a_non_array_fails_the_node_clearly() {
        let build = || {
            let (nodes, child) = doubler_child();
            let sub_node = NodeDefinition {
                subgraph_id: Some(GraphId::from("doubler")),
                map_subgraph: Some(MapSubgraph {
                    over_channel: "items".to_owned(),
                    join_at: "results".to_owned(),
                }),
                ..node("sub", NodeType::Subgraph)
            };
            let def = graph(
                vec![sub_node],
                vec![],
                "sub",
                vec![
                    channel("items", ChannelReducer::Replace),
                    channel("results", ChannelReducer::Replace),
                ],
            );
            GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
                .with_subgraphs(vec![child])
        };

        let runtime = build();
        let state = runtime
            .start(
                RunId::from("run-map-str"),
                upd(&[("items", json!("[1,2]"))]),
            )
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Failed);
        let expected =
            "mapSubgraph node 'sub': overChannel 'items' must be a JSON array, got string";
        let events = runtime.events().events();
        assert!(events.iter().any(|e| matches!(
            e,
            RunEvent::NodeFailed { error, category: FailureCategory::Permanent, .. } if error == expected
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunEvent::RunFailed { error, .. } if error == expected)));

        let runtime = build();
        let state = runtime
            .start(RunId::from("run-map-null"), upd(&[("items", Value::Null)]))
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("results"), Some(&json!([])));
    }

    #[test]
    fn fan_out_items_names_the_type_it_got() {
        let channels = |v: Value| -> BTreeMap<String, Value> { upd(&[("c", v)]) };
        assert_eq!(
            fan_out_items("mapAgents", "n", &BTreeMap::new(), "c"),
            Ok(vec![])
        );
        assert_eq!(
            fan_out_items("mapAgents", "n", &channels(json!([1])), "c"),
            Ok(vec![json!(1)])
        );
        for (value, got) in [
            (json!({}), "object"),
            (json!(3), "number"),
            (json!(true), "boolean"),
        ] {
            assert_eq!(
                fan_out_items("mapAgents", "n", &channels(value), "c"),
                Err(format!(
                    "mapAgents node 'n': overChannel 'c' must be a JSON array, got {got}"
                ))
            );
        }
    }

    #[tokio::test]
    async fn map_subgraph_rejects_oversized_input_before_starting_children() {
        let (nodes, child) = doubler_child();
        let sub = NodeDefinition {
            subgraph_id: Some(GraphId::from("doubler")),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let runtime = GraphRuntime::new(
            graph(vec![sub], vec![], "sub", vec![]),
            nodes,
            InMemoryConditionRegistry::new(),
        )
        .with_subgraphs(vec![child]);
        let state = runtime
            .start(
                RunId::from("oversized"),
                upd(&[("items", json!(vec![json!({"in": 1}); 129]))]),
            )
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Failed);
        let events = runtime.events().events();
        assert!(!events.iter().any(|event| matches!(event,
            RunEvent::NodeStarted { node_id, .. } if node_id.as_str() == "calc"
        )));
        assert!(events.iter().any(|event| matches!(event,
            RunEvent::NodeFailed { category: FailureCategory::Permanent, error, .. }
                if error.contains("limit is 128")
        )));
    }

    #[tokio::test]
    async fn map_subgraph_bounds_concurrency_and_keeps_input_order() {
        use std::sync::atomic::AtomicUsize;
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (mut nodes, child) = doubler_child();
        let (a, p) = (active.clone(), peak.clone());
        nodes.register(
            NodeId::from("calc"),
            Box::new(move |s| {
                let (a, p) = (a.clone(), p.clone());
                Box::pin(async move {
                    let count = a.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(count, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    a.fetch_sub(1, Ordering::SeqCst);
                    NodeOutput::update(upd(&[("out", s.channels["in"].clone())]))
                })
            }),
        );
        let sub = NodeDefinition {
            subgraph_id: Some(child.id.clone()),
            input_mapping: Some(BTreeMap::new()),
            output_mapping: Some([("out".to_owned(), "out".to_owned())].into()),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let runtime = GraphRuntime::new(
            graph(vec![sub], vec![], "sub", vec![]),
            nodes,
            InMemoryConditionRegistry::new(),
        )
        .with_subgraphs(vec![child]);
        let state = runtime
            .start(
                RunId::from("bounded"),
                upd(&[(
                    "items",
                    Value::Array((0..128).map(|n| json!({"in": n})).collect()),
                )]),
            )
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(
            peak.load(Ordering::SeqCst),
            crate::fan_out::DEFAULT_FAN_OUT_CONCURRENCY
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(
            state.channels["results"],
            Value::Array((0..128).map(|n| json!({"out": n})).collect())
        );
    }

    #[tokio::test]
    async fn recursive_map_subgraphs_cannot_reset_the_shared_budget() {
        for (width, expected) in [(128, "traversal item budget"), (1, "fan-out nesting limit")] {
            let sub = NodeDefinition {
                subgraph_id: Some(GraphId::from("recursive")),
                map_subgraph: Some(MapSubgraph {
                    over_channel: "items".to_owned(),
                    join_at: "results".to_owned(),
                }),
                ..node("sub", NodeType::Subgraph)
            };
            let mut def = graph(vec![sub], vec![], "sub", vec![]);
            def.id = GraphId::from("recursive");
            let runtime = GraphRuntime::new(
                def.clone(),
                InMemoryNodeRegistry::new(),
                InMemoryConditionRegistry::new(),
            )
            .with_subgraphs(vec![def]);
            runtime
                .start(
                    RunId::from("nested"),
                    upd(&[("items", json!(vec![Value::Null; width]))]),
                )
                .await
                .unwrap();
            let events = runtime.events().events();
            assert!(events.iter().any(|event| matches!(event,
                RunEvent::NodeFailed { error, .. } if error.contains(expected)
            )));
            let started = events
                .iter()
                .filter(|event| matches!(event, RunEvent::NodeStarted { .. }))
                .count();
            assert!(started <= crate::fan_out::DEFAULT_FAN_OUT_TOTAL + 1);
        }
    }

    #[tokio::test]
    async fn map_subgraph_captures_a_failed_child_per_index_without_failing_the_whole_node() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("calc"),
            sync_handler(|s| {
                let v = s.channels.get("in").and_then(|v| v.as_i64()).unwrap_or(0);
                if v == 2 {
                    NodeOutput::failure("boom")
                } else {
                    NodeOutput::update(upd(&[("out", json!(v * 2))]))
                }
            }),
        );
        let child = GraphDefinition {
            id: GraphId::from("doubler"),
            ..graph(
                vec![node("calc", NodeType::Action)],
                vec![],
                "calc",
                vec![
                    channel("in", ChannelReducer::Replace),
                    channel("out", ChannelReducer::Replace),
                ],
            )
        };
        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("doubler")),
            input_mapping: Some(BTreeMap::new()),
            output_mapping: Some(
                [
                    ("in".to_owned(), "in".to_owned()),
                    ("out".to_owned(), "out".to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node],
            vec![],
            "sub",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        let initial = upd(&[("items", json!([{"in": 1}, {"in": 2}, {"in": 3}]))]);
        let state = runtime
            .start(RunId::from("run-map-sub-partial-fail"), initial)
            .await
            .unwrap();

        // The whole node still completes — one bad item doesn't sink the other two.
        assert_eq!(state.status, GraphStatus::Completed);
        let results = state.channels.get("results").unwrap().as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], json!({"in": 1, "out": 2}));
        assert!(results[1].get("error").is_some());
        assert_eq!(results[2], json!({"in": 3, "out": 6}));
    }

    #[tokio::test]
    async fn map_subgraph_suspends_when_children_hit_an_internal_gate_then_resumes_all() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("c_draft"),
            sync_handler(|s| {
                let v = s.channels.get("in").and_then(|v| v.as_i64()).unwrap_or(0);
                NodeOutput::update(upd(&[("carried", json!(v))]))
            }),
        );
        nodes.register(
            NodeId::from("c_publish"),
            sync_handler(|s| {
                let v = s
                    .channels
                    .get("carried")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                NodeOutput::update(upd(&[("out", json!(v * 10))]))
            }),
        );
        let child = GraphDefinition {
            id: GraphId::from("gated"),
            ..graph(
                vec![
                    node("c_draft", NodeType::Action),
                    node("c_gate", NodeType::HumanGate),
                    node("c_publish", NodeType::Action),
                ],
                vec![
                    edge("ce1", "c_draft", "c_gate", EdgeType::Default, None),
                    edge("ce2", "c_gate", "c_publish", EdgeType::Default, None),
                ],
                "c_draft",
                vec![
                    channel("in", ChannelReducer::Replace),
                    channel("carried", ChannelReducer::Replace),
                    channel("out", ChannelReducer::Replace),
                ],
            )
        };
        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("gated")),
            input_mapping: Some(BTreeMap::new()),
            output_mapping: Some(
                [
                    ("in".to_owned(), "in".to_owned()),
                    ("carried".to_owned(), "carried".to_owned()),
                    ("out".to_owned(), "out".to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node],
            vec![],
            "sub",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);

        let initial = upd(&[("items", json!([{"in": 1}, {"in": 2}]))]);
        let suspended = runtime
            .start(RunId::from("run-map-sub-gate"), initial)
            .await
            .unwrap();

        // Every child hits the SAME internal gate — the parent suspends at the map_subgraph node.
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(suspended.current_node_id, NodeId::from("sub"));

        let resumed = runtime
            .resume(&RunId::from("run-map-sub-gate"))
            .await
            .unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(
            resumed.channels.get("results"),
            Some(&json!([{"in": 1, "carried": 1, "out": 10}, {"in": 2, "carried": 2, "out": 20}]))
        );
    }

    #[tokio::test]
    async fn durable_timer_suspends_then_advances_on_resume() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("wait"),
            sync_handler(|_s| NodeOutput::sleep("2026-01-01T00:00:00Z")),
        );
        nodes.register(
            NodeId::from("after"),
            sync_handler(|_s| NodeOutput::update(upd(&[("done", json!(true))]))),
        );
        let def = graph(
            vec![
                node("wait", NodeType::Action),
                node("after", NodeType::Action),
            ],
            vec![edge("e1", "wait", "after", EdgeType::Default, None)],
            "wait",
            vec![channel("done", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let suspended = runtime
            .start(RunId::from("run-timer"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(suspended.current_node_id, NodeId::from("wait"));
        // The scheduler reads reason + wakeAt off the suspended run.
        let meta = suspended.channels.get("__suspend").expect("suspend meta");
        assert_eq!(meta.get("reason"), Some(&json!("timer")));
        assert_eq!(meta.get("wakeAt"), Some(&json!("2026-01-01T00:00:00Z")));

        // Resuming at wakeAt advances PAST the timer node (one-shot).
        let resumed = runtime.resume(&RunId::from("run-timer")).await.unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(resumed.channels.get("done"), Some(&json!(true)));
        assert!(!resumed.channels.contains_key("__suspend"));
    }

    #[tokio::test]
    async fn external_signal_suspends_then_advances_with_payload() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("wait"),
            sync_handler(|_s| NodeOutput::wait_for_signal("approval")),
        );
        nodes.register(
            NodeId::from("after"),
            sync_handler(|s| {
                let payload = s
                    .channels
                    .get("__signals")
                    .and_then(|signals| signals.get("approval"))
                    .cloned()
                    .unwrap_or(Value::Null);
                NodeOutput::update(upd(&[("received", payload)]))
            }),
        );
        let def = graph(
            vec![
                node("wait", NodeType::Action),
                node("after", NodeType::Action),
            ],
            vec![edge("e1", "wait", "after", EdgeType::Default, None)],
            "wait",
            vec![channel("received", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let suspended = runtime
            .start(RunId::from("run-sig"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        let meta = suspended.channels.get("__suspend").expect("suspend meta");
        assert_eq!(meta.get("reason"), Some(&json!("signal")));
        assert_eq!(meta.get("awaitingSignal"), Some(&json!("approval")));

        // Delivering the signal injects its payload and advances past the wait node.
        let resumed = runtime
            .resume_with_signal(&RunId::from("run-sig"), "approval", json!({ "ok": true }))
            .await
            .unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(
            resumed.channels.get("received"),
            Some(&json!({ "ok": true }))
        );
    }

    #[tokio::test]
    async fn signal_or_timeout_can_be_woken_by_the_timer() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("wait"),
            sync_handler(|_s| {
                NodeOutput::wait_for_signal_or_timeout("approval", "2026-01-01T00:00:00Z")
            }),
        );
        nodes.register(
            NodeId::from("after"),
            sync_handler(|s| {
                let via_signal = s
                    .channels
                    .get("__signals")
                    .and_then(|signals| signals.get("approval"))
                    .is_some();
                NodeOutput::update(upd(&[("viaSignal", json!(via_signal))]))
            }),
        );
        let def = graph(
            vec![
                node("wait", NodeType::Action),
                node("after", NodeType::Action),
            ],
            vec![edge("e1", "wait", "after", EdgeType::Default, None)],
            "wait",
            vec![channel("viaSignal", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let suspended = runtime
            .start(RunId::from("run-sot"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        let meta = suspended.channels.get("__suspend").expect("suspend meta");
        // A signal-or-timeout suspends as a signal wait that ALSO carries a wakeAt.
        assert_eq!(meta.get("reason"), Some(&json!("signal")));
        assert_eq!(meta.get("awaitingSignal"), Some(&json!("approval")));
        assert_eq!(meta.get("wakeAt"), Some(&json!("2026-01-01T00:00:00Z")));

        // Timeout path: a plain resume (no signal delivered) still advances; downstream
        // sees that no signal arrived.
        let resumed = runtime.resume(&RunId::from("run-sot")).await.unwrap();
        assert_eq!(resumed.status, GraphStatus::Completed);
        assert_eq!(resumed.channels.get("viaSignal"), Some(&json!(false)));
    }

    #[tokio::test]
    async fn run_input_and_node_updates_cannot_write_engine_owned_channels() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("relay"),
            sync_handler(|_s| {
                NodeOutput::update(upd(&[
                    ("answer", json!(42)),
                    (APPROVED_TOOLS_CHANNEL, json!(["refund"])),
                    (APPROVAL_IDS_CHANNEL, json!(["old-approved"])),
                    ("__signals", json!({ "approval": { "ok": true } })),
                ]))
            }),
        );
        let def = graph(
            vec![node("relay", NodeType::Action)],
            vec![],
            "relay",
            vec![channel("answer", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        let input = BTreeMap::from([
            ("question".to_owned(), json!("hi")),
            (APPROVED_TOOLS_CHANNEL.to_owned(), json!(["refund"])),
            (APPROVAL_IDS_CHANNEL.to_owned(), json!(["old-approved"])),
            ("__suspend".to_owned(), json!({ "reason": "timer" })),
        ]);
        let entry = runtime.entry_state(RunId::from("run-owned"), input.clone());
        assert!(!entry.channels.contains_key(APPROVED_TOOLS_CHANNEL));
        assert!(!entry.channels.contains_key(APPROVAL_IDS_CHANNEL));
        assert_eq!(entry.channels.get("question"), Some(&json!("hi")));

        let done = runtime
            .start(RunId::from("run-owned"), input)
            .await
            .unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(done.channels.get("answer"), Some(&json!(42)));
        for key in [
            APPROVED_TOOLS_CHANNEL,
            APPROVAL_IDS_CHANNEL,
            "__signals",
            "__suspend",
        ] {
            assert!(
                !done.channels.contains_key(key),
                "{key} must not be writable"
            );
        }

        // The control-plane seam still can: `update_state` is how a validated grant lands.
        let patched = runtime
            .update_state(
                &RunId::from("run-owned"),
                BTreeMap::from([
                    (APPROVED_TOOLS_CHANNEL.to_owned(), json!(["refund"])),
                    (APPROVAL_IDS_CHANNEL.to_owned(), json!(["filed-by-host"])),
                ]),
            )
            .unwrap();
        assert_eq!(
            patched.channels.get(APPROVED_TOOLS_CHANNEL),
            Some(&json!(["refund"]))
        );
        assert_eq!(
            patched.channels.get(APPROVAL_IDS_CHANNEL),
            Some(&json!(["filed-by-host"]))
        );
    }

    #[tokio::test]
    async fn graph_defaults_and_input_cannot_seed_engine_owned_channels() {
        // All reserved state uses the same boundary, including bookkeeping that could
        // otherwise inject an already-approved child snapshot into a fresh run.
        for declared in [false, true] {
            let mut channels = vec![channel("ordinary", ChannelReducer::Replace)];
            channels[0].1.default = Some(json!(42));
            if declared {
                for key in ENGINE_OWNED_CHANNELS {
                    let mut def = channel(key, ChannelReducer::Replace);
                    def.1.default = Some(json!(["forged-default"]));
                    channels.push(def);
                }
            }
            let runtime = GraphRuntime::new(
                graph(
                    vec![node("gate", NodeType::HumanGate)],
                    vec![],
                    "gate",
                    channels,
                ),
                InMemoryNodeRegistry::new(),
                InMemoryConditionRegistry::new(),
            );
            let initial: BTreeMap<_, _> = ENGINE_OWNED_CHANNELS
                .iter()
                .map(|key| ((*key).to_owned(), json!({"forged": true})))
                .collect();
            let entry = runtime.entry_state(RunId::from("entry"), initial.clone());
            let waiting = runtime
                .start(RunId::from("waiting"), initial)
                .await
                .unwrap();
            assert_eq!(waiting.status, GraphStatus::Suspended);
            for state in [&entry, &waiting] {
                assert_eq!(state.channels.get("ordinary"), Some(&json!(42)));
                for key in ENGINE_OWNED_CHANNELS {
                    // The runtime writes its own suspension metadata after entry.
                    if *key == SUSPEND_META_KEY && state.status == GraphStatus::Suspended {
                        continue;
                    }
                    let expected = if !declared {
                        None
                    } else if *key == APPROVAL_IDS_CHANNEL {
                        Some(json!([]))
                    } else {
                        Some(Value::Null)
                    };
                    assert_eq!(state.channels.get(*key), expected.as_ref(), "{key}");
                }
            }
        }
    }

    #[tokio::test]
    async fn fresh_children_cannot_inherit_or_map_engine_owned_state() {
        for declared in [false, true] {
            for mapped in [false, true] {
                for fan_out in [false, true] {
                    let mut child_channels = vec![channel("ordinary", ChannelReducer::Replace)];
                    if declared {
                        for key in ENGINE_OWNED_CHANNELS {
                            let mut def = channel(key, ChannelReducer::Replace);
                            def.1.default = Some(json!(["forged-default"]));
                            child_channels.push(def);
                        }
                    }
                    let child = GraphDefinition {
                        id: GraphId::from("child"),
                        ..graph(
                            vec![node("gate", NodeType::HumanGate)],
                            vec![],
                            "gate",
                            child_channels,
                        )
                    };
                    let mut input_mapping =
                        BTreeMap::from([("ordinary".to_owned(), "ordinary".to_owned())]);
                    let mut item = serde_json::Map::new();
                    item.insert("ordinary".to_owned(), json!(42));
                    for key in ENGINE_OWNED_CHANNELS {
                        input_mapping.insert((*key).to_owned(), "alias".to_owned());
                        item.insert((*key).to_owned(), json!(["forged-item"]));
                    }
                    let sub = NodeDefinition {
                        subgraph_id: Some(GraphId::from("child")),
                        input_mapping: mapped.then_some(input_mapping),
                        map_subgraph: fan_out.then_some(MapSubgraph {
                            over_channel: "items".to_owned(),
                            join_at: "results".to_owned(),
                        }),
                        ..node("sub", NodeType::Subgraph)
                    };
                    // A host grant in the parent must not grant capabilities to a new child.
                    let mut nodes = InMemoryNodeRegistry::new();
                    nodes.register(
                        NodeId::from("before"),
                        sync_handler(|state| {
                            if state.channels.contains_key(APPROVED_TOOLS_CHANNEL) {
                                NodeOutput::update(BTreeMap::new())
                            } else {
                                NodeOutput::interrupt("review", BTreeMap::new())
                            }
                        }),
                    );
                    let runtime = GraphRuntime::new(
                        graph(
                            vec![node("before", NodeType::Action), sub],
                            vec![edge("next", "before", "sub", EdgeType::Default, None)],
                            "before",
                            vec![],
                        ),
                        nodes,
                        InMemoryConditionRegistry::new(),
                    )
                    .with_subgraphs(vec![child]);
                    let run_id = RunId::from("parent");
                    runtime
                        .start(
                            run_id.clone(),
                            upd(&[
                                ("ordinary", json!(42)),
                                ("alias", json!(["forged-alias"])),
                                ("items", Value::Array(vec![Value::Object(item)])),
                            ]),
                        )
                        .await
                        .unwrap();
                    runtime
                        .update_state(
                            &run_id,
                            upd(&[
                                (APPROVED_TOOLS_CHANNEL, json!(["parent-grant"])),
                                (APPROVAL_IDS_CHANNEL, json!(["parent-request"])),
                            ]),
                        )
                        .unwrap();
                    let waiting = runtime.resume(&run_id).await.unwrap();
                    assert_eq!(waiting.status, GraphStatus::Suspended);
                    let child_id = RunId::from(if fan_out {
                        "parent:sub:0"
                    } else {
                        "parent:sub"
                    });
                    let child = get_subgraph_state(&waiting, &child_id).unwrap();
                    assert_eq!(child.channels.get("ordinary"), Some(&json!(42)));
                    for key in ENGINE_OWNED_CHANNELS {
                        if *key == SUSPEND_META_KEY {
                            continue;
                        }
                        let expected = if !declared {
                            None
                        } else if *key == APPROVAL_IDS_CHANNEL {
                            Some(json!([]))
                        } else {
                            Some(Value::Null)
                        };
                        assert_eq!(child.channels.get(*key), expected.as_ref(), "{key}");
                    }
                    let done = runtime.resume(&run_id).await.unwrap();
                    assert_eq!(done.status, GraphStatus::Completed);
                    assert_eq!(
                        done.channels.get(APPROVED_TOOLS_CHANNEL),
                        Some(&json!(["parent-grant"]))
                    );
                    assert_eq!(
                        done.channels.get(APPROVAL_IDS_CHANNEL),
                        Some(&json!(["parent-request"]))
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn map_subgraph_cannot_join_into_engine_owned_channels() {
        for key in ENGINE_OWNED_CHANNELS {
            let (nodes, child) = doubler_child();
            let sub = NodeDefinition {
                subgraph_id: Some(GraphId::from("doubler")),
                map_subgraph: Some(MapSubgraph {
                    over_channel: "items".to_owned(),
                    join_at: (*key).to_owned(),
                }),
                ..node("sub", NodeType::Subgraph)
            };
            let runtime = GraphRuntime::new(
                graph(vec![sub], vec![], "sub", vec![]),
                nodes,
                InMemoryConditionRegistry::new(),
            )
            .with_subgraphs(vec![child]);
            let state = runtime
                .start(RunId::from("join"), upd(&[("items", json!([{"in": 21}]))]))
                .await
                .unwrap();
            assert_eq!(state.status, GraphStatus::Failed, "{key}");
            assert!(runtime
                .checkpointer()
                .load(&RunId::from("join:sub:0"))
                .is_none());
            assert!(!state.channels.contains_key(*key));
        }
    }

    #[tokio::test]
    async fn approval_ids_cannot_be_seeded_by_defaults_or_interrupt_patches() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("relay"),
            sync_handler(|_| {
                NodeOutput::interrupt(
                    "review",
                    upd(&[
                        (APPROVAL_IDS_CHANNEL, json!(["old-approved"])),
                        ("ordinary", json!(42)),
                    ]),
                )
            }),
        );
        let mut ids = channel(APPROVAL_IDS_CHANNEL, ChannelReducer::Replace);
        ids.1.default = Some(json!(["old-approved"]));
        let runtime = GraphRuntime::new(
            graph(
                vec![node("relay", NodeType::Action)],
                vec![],
                "relay",
                vec![ids],
            ),
            nodes,
            InMemoryConditionRegistry::new(),
        );
        let initial = upd(&[(APPROVAL_IDS_CHANNEL, json!(["old-approved"]))]);
        assert_eq!(
            runtime
                .entry_state(RunId::from("entry"), initial.clone())
                .channels
                .get(APPROVAL_IDS_CHANNEL),
            Some(&json!([]))
        );
        let waiting = runtime
            .start(RunId::from("interrupt"), initial)
            .await
            .unwrap();
        assert_eq!(waiting.status, GraphStatus::Suspended);
        assert_eq!(waiting.channels.get(APPROVAL_IDS_CHANNEL), Some(&json!([])));
        assert_eq!(waiting.channels.get("ordinary"), Some(&json!(42)));
    }

    #[test]
    fn child_output_mapping_cannot_replace_parent_engine_owned_channels() {
        for key in ENGINE_OWNED_CHANNELS {
            for mapping in [
                None,
                Some(BTreeMap::from([
                    ((*key).to_owned(), "ordinary".to_owned()),
                    ("copied".to_owned(), "ordinary".to_owned()),
                ])),
            ] {
                let mut parent = upd(&[(key, json!(["filed-by-host"]))]);
                let child = upd(&[(key, json!(["old-approved"])), ("ordinary", json!(42))]);
                apply_output_mapping(&mut parent, &child, mapping.as_ref());
                assert_eq!(parent.get(*key), Some(&json!(["filed-by-host"])));
                assert!(parent.values().any(|v| v == &json!(42)));
            }
        }
    }

    #[tokio::test]
    async fn a_condition_that_fails_to_evaluate_fails_the_run() {
        let mut nodes = InMemoryNodeRegistry::new();
        let reached = Arc::new(AtomicBool::new(false));
        nodes.register(
            NodeId::from("start"),
            sync_handler(|_s| NodeOutput::update(BTreeMap::new())),
        );
        let reached_skip = reached.clone();
        nodes.register(
            NodeId::from("skip-review"),
            sync_handler(move |_s| {
                reached_skip.store(true, Ordering::SeqCst);
                NodeOutput::update(BTreeMap::new())
            }),
        );
        let mut conditions = InMemoryConditionRegistry::new();
        conditions.register_fallible(
            "needsReview".to_owned(),
            Box::new(|_s| Err("predicate threw".to_owned())),
        );
        let def = graph(
            vec![
                node("start", NodeType::Action),
                node("review", NodeType::HumanGate),
                node("skip-review", NodeType::Action),
            ],
            vec![
                edge(
                    "e1",
                    "start",
                    "review",
                    EdgeType::Conditional,
                    Some("needsReview"),
                ),
                edge("e2", "start", "skip-review", EdgeType::Default, None),
            ],
            "start",
            vec![],
        );
        let runtime = GraphRuntime::new(def, nodes, conditions);

        let state = runtime
            .start(RunId::from("run-cond-err"), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(state.status, GraphStatus::Failed);
        assert!(
            !reached.load(Ordering::SeqCst),
            "the fallback branch must not run"
        );
        assert!(runtime.events().events().iter().any(|event| matches!(
            event,
            RunEvent::RunFailed { error, .. } if error.contains("needsReview")
        )));
    }

    #[tokio::test]
    async fn a_signal_cannot_wake_a_run_that_is_not_waiting_for_it() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("wait"),
            sync_handler(|_s| NodeOutput::wait_for_signal("approval")),
        );
        nodes.register(
            NodeId::from("after"),
            sync_handler(|_s| NodeOutput::update(upd(&[("done", json!(true))]))),
        );
        let def = graph(
            vec![
                node("gate", NodeType::HumanGate),
                node("wait", NodeType::Action),
                node("after", NodeType::Action),
            ],
            vec![
                edge("e1", "gate", "wait", EdgeType::Default, None),
                edge("e2", "wait", "after", EdgeType::Default, None),
            ],
            "gate",
            vec![channel("done", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        // Parked on the human gate: no signal may step over it.
        let at_gate = runtime
            .start(RunId::from("run-gate"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(at_gate.status, GraphStatus::Suspended);
        assert_eq!(at_gate.current_node_id, NodeId::from("gate"));
        assert_eq!(
            runtime
                .resume_with_signal(&RunId::from("run-gate"), "approval", json!(true))
                .await,
            Err(RuntimeError::SignalNotAwaited(
                "run-gate".to_owned(),
                "approval".to_owned()
            ))
        );
        let still = runtime
            .checkpoints(&RunId::from("run-gate"))
            .pop()
            .expect("checkpoint")
            .graph_state;
        assert_eq!(still.current_node_id, NodeId::from("gate"));
        assert_eq!(still.status, GraphStatus::Suspended);

        // Past the gate and waiting for `approval`: a different signal name is refused too.
        let waiting = runtime.resume(&RunId::from("run-gate")).await.unwrap();
        assert_eq!(waiting.current_node_id, NodeId::from("wait"));
        assert!(runtime
            .resume_with_signal(&RunId::from("run-gate"), "other", json!(true))
            .await
            .is_err());
        let done = runtime
            .resume_with_signal(&RunId::from("run-gate"), "approval", json!(true))
            .await
            .unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
    }

    #[tokio::test]
    async fn send_injects_a_queued_input_into_the_target_node() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("worker"),
            sync_handler(|s| {
                let injected = s.channels.get("__injected").cloned().unwrap_or(Value::Null);
                NodeOutput::update(upd(&[("processed", injected)]))
            }),
        );
        let def = graph(
            vec![node("worker", NodeType::Action)],
            vec![],
            "worker",
            vec![channel("processed", ChannelReducer::Replace)],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new());

        // Pre-queue an input for the worker, then run.
        runtime.send(
            &RunId::from("run-send"),
            &NodeId::from("worker"),
            json!({ "task": 1 }),
        );
        let state = runtime
            .start(RunId::from("run-send"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.channels.get("processed"), Some(&json!({ "task": 1 })));
        // The injected value is exposed to the handler only — never persisted.
        assert!(!state.channels.contains_key("__injected"));
    }

    #[tokio::test]
    async fn send_drains_the_inbox_fifo_across_a_cycle() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("worker"),
            sync_handler(|s| {
                let injected = s.channels.get("__injected").cloned().unwrap_or(Value::Null);
                let n = s.channels.get("n").and_then(|v| v.as_i64()).unwrap_or(0);
                NodeOutput::update(upd(&[("log", injected), ("n", json!(n + 1))]))
            }),
        );
        let mut conditions = InMemoryConditionRegistry::new();
        conditions.register(
            "more".to_owned(),
            Box::new(|s| s.channels.get("n").and_then(|v| v.as_i64()).unwrap_or(0) < 2),
        );
        let mut def = graph(
            vec![node("worker", NodeType::Action)],
            vec![edge(
                "e1",
                "worker",
                "worker",
                EdgeType::Conditional,
                Some("more"),
            )],
            "worker",
            vec![
                channel("log", ChannelReducer::Append),
                channel("n", ChannelReducer::Replace),
            ],
        );
        def.recursion_limit = Some(3);
        let runtime = GraphRuntime::new(def, nodes, conditions);

        // Two queued inputs, consumed FIFO across the self-loop.
        runtime.send(
            &RunId::from("run-fifo"),
            &NodeId::from("worker"),
            json!("first"),
        );
        runtime.send(
            &RunId::from("run-fifo"),
            &NodeId::from("worker"),
            json!("second"),
        );
        let state = runtime
            .start(RunId::from("run-fifo"), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(state.status, GraphStatus::Completed);
        assert_eq!(state.channels.get("log"), Some(&json!(["first", "second"])));
    }

    /// Compile-time proof that the runtime and its run futures are `Send + Sync`.
    /// This is what lets `GraphRuntime` be driven from a napi async fn (whose
    /// future must be `Send`). A regression that reintroduces non-`Send` interior
    /// mutability (`Rc` / `RefCell` / `Cell`) across the seams fails to compile
    /// here rather than at the napi boundary.
    #[test]
    fn runtime_and_run_futures_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>(_value: &T) {}

        assert_send_sync::<GraphRuntime>();
        // The boxed seam types stored on the runtime must also be thread-safe.
        assert_send_sync::<crate::interfaces::NodeHandler>();
        assert_send_sync::<crate::interfaces::ConditionFn>();
        assert_send_sync::<crate::interfaces::EventObserver>();
        // Handler futures only need to be `Send` (they are awaited on one thread
        // at a time, never shared), which is what keeps the run future `Send`.
        fn assert_box_future_is_send<T: Send>() {}
        assert_box_future_is_send::<crate::interfaces::BoxFuture>();

        // The future returned by `start()` (and the other drive methods) must be
        // `Send` so it can cross thread boundaries inside an async runtime.
        let runtime = counter_graph_runtime();
        let start_future = runtime.start(RunId::from("send-proof"), BTreeMap::new());
        assert_send(&start_future);
        // Don't actually drive it — the type-level check above is the assertion.
        drop(start_future);
    }

    /// ADR 0049 D1: a host sink that records every checkpoint it is handed — and, when asked,
    /// refuses the `fail_at`-th one, as a store that went away would. Each `keep` also writes
    /// into a shared log, so a test can check what the host held before an event went out.
    /// What a [`RecordingSink`] kept: checkpoint id, current node, status — in order.
    type Kept = Arc<Mutex<Vec<(String, String, GraphStatus)>>>;
    /// The shared order of what the host kept and what was announced.
    type OrderLog = Arc<Mutex<Vec<String>>>;

    struct RecordingSink {
        kept: Kept,
        log: OrderLog,
        fail_at: Option<usize>,
    }

    impl CheckpointSink for RecordingSink {
        fn keep(
            &self,
            checkpoint: Checkpoint,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        {
            let mut kept = self.kept.lock().unwrap();
            if self.fail_at == Some(kept.len() + 1) {
                return Box::pin(std::future::ready(Err("store unavailable".to_owned())));
            }
            let status = checkpoint.graph_state.status;
            self.log.lock().unwrap().push(format!("kept:{status:?}"));
            kept.push((
                checkpoint.id.0,
                checkpoint.graph_state.current_node_id.0,
                status,
            ));
            Box::pin(std::future::ready(Ok(())))
        }
    }

    fn recording_sink(fail_at: Option<usize>) -> (Arc<RecordingSink>, Kept, OrderLog) {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new(RecordingSink {
            kept: Arc::clone(&kept),
            log: Arc::clone(&log),
            fail_at,
        });
        (sink, kept, log)
    }

    #[tokio::test]
    async fn hands_every_checkpoint_to_the_host_sink_in_order() {
        // `a -> b`: the entry state, the state after `a`, the completed state after `b` — the
        // same three checkpoints the in-memory store holds, in the same order.
        let cancel = Arc::new(AtomicBool::new(false));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (def, nodes) = cancellable_chain(&cancel, &ran_b);
        let (sink, kept, _log) = recording_sink(None);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_checkpoint_sink(sink);

        let run_id = RunId::from("run-sink");
        let final_state = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(final_state.status, GraphStatus::Completed);
        let kept = kept.lock().unwrap().clone();
        let nodes_and_status: Vec<(&str, GraphStatus)> = kept
            .iter()
            .map(|(_, node, status)| (node.as_str(), *status))
            .collect();
        assert_eq!(
            nodes_and_status,
            vec![
                ("a", GraphStatus::Running),
                ("b", GraphStatus::Running),
                ("b", GraphStatus::Completed),
            ]
        );
        let in_memory: Vec<String> = runtime
            .checkpoints(&run_id)
            .into_iter()
            .map(|checkpoint| checkpoint.id.0)
            .collect();
        let handed: Vec<String> = kept.into_iter().map(|(id, _, _)| id).collect();
        assert_eq!(handed, in_memory);
    }

    #[tokio::test]
    async fn a_checkpoint_the_host_cannot_keep_stops_the_run_before_the_next_node() {
        // The host refuses the 2nd checkpoint — the one written after `a`. The run must not go
        // on to `b` past a state the host does not hold.
        let cancel = Arc::new(AtomicBool::new(false));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (def, nodes) = cancellable_chain(&cancel, &ran_b);
        let (sink, kept, _log) = recording_sink(Some(2));
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_checkpoint_sink(sink);

        let error = runtime
            .start(RunId::from("run-sink-down"), BTreeMap::new())
            .await
            .unwrap_err();

        match error {
            RuntimeError::CheckpointSaveFailed(id, reason) => {
                assert!(id.starts_with("run-sink-down:"), "checkpoint id {id}");
                assert_eq!(reason, "store unavailable");
            }
            other => panic!("expected CheckpointSaveFailed, got {other:?}"),
        }
        assert_eq!(ran_b.load(Ordering::SeqCst), 0, "b must not run");
        assert_eq!(
            kept.lock().unwrap().len(),
            1,
            "only the entry checkpoint was kept"
        );
    }

    #[tokio::test]
    async fn a_suspension_is_announced_only_once_the_host_holds_it_and_a_resume_hands_over_too() {
        let mut nodes = InMemoryNodeRegistry::new();
        nodes.register(
            NodeId::from("draft"),
            sync_handler(|_s| NodeOutput::update(upd(&[("approved", json!(false))]))),
        );
        nodes.register(
            NodeId::from("publish"),
            sync_handler(|_s| NodeOutput::update(upd(&[("approved", json!(true))]))),
        );
        let def = graph(
            vec![
                node("draft", NodeType::Action),
                node("review", NodeType::HumanGate),
                node("publish", NodeType::Action),
            ],
            vec![
                edge("e1", "draft", "review", EdgeType::Default, None),
                edge("e2", "review", "publish", EdgeType::Default, None),
            ],
            "draft",
            vec![channel("approved", ChannelReducer::Replace)],
        );
        let (sink, kept, log) = recording_sink(None);
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_checkpoint_sink(sink);
        let events_log = Arc::clone(&log);
        runtime.on_event(Box::new(move |event| {
            if let RunEvent::RunSuspended { .. } = event {
                events_log
                    .lock()
                    .unwrap()
                    .push("event:RunSuspended".to_owned());
            }
        }));

        let run_id = RunId::from("run-sink-gate");
        let suspended = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        let order = log.lock().unwrap().clone();
        let kept_at = order
            .iter()
            .position(|line| line == "kept:Suspended")
            .expect("kept");
        let told_at = order
            .iter()
            .position(|line| line == "event:RunSuspended")
            .expect("event");
        assert!(
            kept_at < told_at,
            "the host holds the suspension before it is announced: {order:?}"
        );

        let before_resume = kept.lock().unwrap().len();
        let finished = runtime.resume(&run_id).await.unwrap();
        assert_eq!(finished.status, GraphStatus::Completed);
        let kept = kept.lock().unwrap();
        assert!(
            kept.len() > before_resume,
            "the resume handed its checkpoints over"
        );
        assert_eq!(
            kept.last().map(|(_, _, status)| *status),
            Some(GraphStatus::Completed)
        );
    }

    /// The `mapSubgraph` graph of the R4 tests (ADR 0045 rev. 1): `sub` runs `act_then_gate` once
    /// per item of `items`. Each item acts first (`c_act`, counted); then item B — B only — waits
    /// at `c_gate`. A start therefore finishes item A and suspends with item B waiting.
    fn act_then_gate_runtime(acted: &Arc<Mutex<Vec<String>>>) -> GraphRuntime {
        let mut nodes = InMemoryNodeRegistry::new();
        let log = Arc::clone(acted);
        nodes.register(
            NodeId::from("c_act"),
            sync_handler(move |s| {
                let name = s.channels.get("name").and_then(Value::as_str);
                log.lock()
                    .unwrap()
                    .push(name.unwrap_or_default().to_owned());
                NodeOutput::update(upd(&[("acted", json!(true))]))
            }),
        );
        let mut conditions = InMemoryConditionRegistry::new();
        conditions.register(
            "isB".to_owned(),
            Box::new(|s| s.channels.get("name") == Some(&json!("B"))),
        );
        let child = GraphDefinition {
            id: GraphId::from("act_then_gate"),
            ..graph(
                vec![
                    node("c_act", NodeType::Action),
                    node("c_gate", NodeType::HumanGate),
                ],
                vec![edge(
                    "ce1",
                    "c_act",
                    "c_gate",
                    EdgeType::Conditional,
                    Some("isB"),
                )],
                "c_act",
                vec![
                    channel("name", ChannelReducer::Replace),
                    channel("acted", ChannelReducer::Replace),
                ],
            )
        };
        let sub_node = NodeDefinition {
            subgraph_id: Some(GraphId::from("act_then_gate")),
            input_mapping: Some(BTreeMap::new()),
            output_mapping: Some(
                [("name", "name"), ("acted", "acted")]
                    .into_iter()
                    .map(|(to, from)| (to.to_owned(), from.to_owned()))
                    .collect(),
            ),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("sub", NodeType::Subgraph)
        };
        let def = graph(
            vec![sub_node],
            vec![],
            "sub",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        GraphRuntime::new(def, nodes, conditions).with_subgraphs(vec![child])
    }

    fn two_items() -> BTreeMap<String, Value> {
        upd(&[("items", json!([{ "name": "A" }, { "name": "B" }]))])
    }

    /// Resume `state` on a FRESH runtime — as every napi / PyO3 / C-ABI call builds one — so only
    /// what the state carries survives the call.
    async fn resume_fresh(state: GraphState, acted: &Arc<Mutex<Vec<String>>>) -> GraphState {
        let runtime = act_then_gate_runtime(acted);
        let run_id = state.run_id.clone();
        runtime.checkpointer().save(Checkpoint {
            id: CheckpointId(format!("{}:seed", run_id.0)),
            run_id: run_id.clone(),
            graph_state: state,
            created_at: "0".to_owned(),
        });
        runtime.resume(&run_id).await.unwrap()
    }

    #[tokio::test]
    async fn a_finished_map_item_is_kept_with_the_suspension_and_not_run_again() {
        let acted = Arc::new(Mutex::new(Vec::new()));
        let runtime = act_then_gate_runtime(&acted);
        let suspended = runtime
            .start(RunId::from("run-keep"), two_items())
            .await
            .unwrap();
        assert_eq!(suspended.status, GraphStatus::Suspended);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);

        // N2: item A's element is kept in the very state the suspension checkpointed.
        let kept = json!({ "run-keep:sub:0": {
            "itemHash": item_hash(&json!({ "name": "A" })),
            "result": { "name": "A", "acted": true }
        } });
        assert_eq!(suspended.channels.get(MAP_RESULTS_KEY), Some(&kept));
        let checkpointed = runtime
            .checkpointer()
            .load(&RunId::from("run-keep"))
            .expect("the suspension is checkpointed");
        assert_eq!(checkpointed.graph_state, suspended);
        // Never in an event.
        let events = serde_json::to_string(&runtime.events().events()).unwrap();
        assert!(!events.contains(MAP_RESULTS_KEY), "{events}");

        // The resume deciding B does not run A again; the join is in index order.
        let done = resume_fresh(suspended, &acted).await;
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);
        assert_eq!(
            done.channels.get("results"),
            Some(&json!([{ "name": "A", "acted": true }, { "name": "B", "acted": true }]))
        );
        // A completed node keeps no item results.
        assert_eq!(done.channels.get(MAP_RESULTS_KEY), None);
    }

    #[tokio::test]
    async fn a_kept_result_whose_item_changed_while_the_node_waited_fails_the_node() {
        let acted = Arc::new(Mutex::new(Vec::new()));
        let runtime = act_then_gate_runtime(&acted);
        let suspended = runtime
            .start(RunId::from("run-changed"), two_items())
            .await
            .unwrap();

        // N4: item 0 is no longer A — A's kept result must not be reused for it.
        let mut changed = suspended.clone();
        changed.channels.insert(
            "items".to_owned(),
            json!([{ "name": "C" }, { "name": "B" }]),
        );
        let failed = resume_fresh(changed, &acted).await;
        assert_eq!(failed.status, GraphStatus::Failed);
        assert_eq!(
            failed.channels.get(MAP_RESULTS_KEY),
            None,
            "a failed run keeps none"
        );
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"], "nothing ran for C");

        // A kept result for an index the list no longer has: refused too.
        let mut shorter = suspended;
        shorter
            .channels
            .insert("items".to_owned(), json!([{ "name": "B" }]));
        let runtime = act_then_gate_runtime(&acted);
        runtime.checkpointer().save(Checkpoint {
            id: CheckpointId("run-changed:seed-2".to_owned()),
            run_id: RunId::from("run-changed"),
            graph_state: shorter,
            created_at: "0".to_owned(),
        });
        let failed = runtime.resume(&RunId::from("run-changed")).await.unwrap();
        assert_eq!(failed.status, GraphStatus::Failed);
        let reasons: Vec<String> = runtime
            .events()
            .events()
            .into_iter()
            .filter_map(|event| match event {
                RunEvent::NodeFailed {
                    error,
                    category: FailureCategory::Permanent,
                    ..
                } => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            vec!["mapSubgraph node 'sub': item 0 changed while the node waited; its kept result does not match it".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_continuation_left_by_a_newer_engine_reaches_no_handler_condition_or_event() {
        // ADR 0053 « Rollback » (K6): a run checkpointed by another engine holds an agent's loop in
        // `__agentResume` (its transcript). No handler but that agent's (another agent's seed, a
        // host node), no named condition and no event may carry it — at the top level or in a
        // nested child state — and no node may write it.
        let transcript = "TRANSCRIPT-0053-the-customer-said-hello";
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let mut nodes = InMemoryNodeRegistry::new();
        let by_look = Arc::clone(&seen);
        nodes.register(
            NodeId::from("look"),
            sync_handler(move |s| {
                let holds = serde_json::to_string(&s).unwrap().contains(transcript);
                by_look.lock().unwrap().push(("look".to_owned(), holds));
                // A node relaying untrusted data cannot forge a continuation either.
                NodeOutput::update(upd(&[(AGENT_RESUME_KEY, json!({ "forged": true }))]))
            }),
        );
        let mut conditions = InMemoryConditionRegistry::new();
        let by_peek = Arc::clone(&seen);
        conditions.register(
            "peek".to_owned(),
            Box::new(move |s| {
                let holds = serde_json::to_string(&s).unwrap().contains(transcript);
                by_peek.lock().unwrap().push(("peek".to_owned(), holds));
                true
            }),
        );
        let def = graph(
            vec![
                node("gate", NodeType::HumanGate),
                node("look", NodeType::Action),
            ],
            vec![edge(
                "e1",
                "gate",
                "look",
                EdgeType::Conditional,
                Some("peek"),
            )],
            "gate",
            vec![],
        );
        let runtime = GraphRuntime::new(def, nodes, conditions);
        let run_id = RunId::from("run-k6");
        let mut planted = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(planted.status, GraphStatus::Suspended);
        let continuation = json!({ "assistant": { "v": 1, "body": transcript } });
        planted
            .channels
            .insert(AGENT_RESUME_KEY.to_owned(), continuation);
        planted.channels.insert(
            SUBGRAPH_STATES_KEY.to_owned(),
            json!({ "run-k6:sub": { "runId": "run-k6:sub", "channels": {
                SUBGRAPH_STATES_KEY: { "run-k6:sub:inner": { "channels": {
                    AGENT_RESUME_KEY: { "agent": { "body": transcript } } } } } } } }),
        );
        runtime.checkpointer().save(Checkpoint {
            id: CheckpointId("run-k6:planted".to_owned()),
            run_id: run_id.clone(),
            graph_state: planted,
            created_at: "0".to_owned(),
        });
        let done = runtime.resume(&run_id).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("peek".to_owned(), false), ("look".to_owned(), false)]
        );
        let events = serde_json::to_string(&runtime.events().events()).unwrap();
        assert!(!events.contains(transcript), "{events}");
        assert!(!events.contains("forged"), "{events}");
        // The run is over: its state keeps none, at any depth, and nothing a node wrote.
        let kept = serde_json::to_string(&done).unwrap();
        assert!(!kept.contains(AGENT_RESUME_KEY), "{kept}");
    }

    #[test]
    fn an_event_never_carries_a_continuation() {
        // ADR 0053 D1: no graph declares its channel, so the engine masks it, at any depth.
        let output = |held: Value| {
            let mut channels = json!({ "n": 1, AGENT_RESUME_KEY: held });
            for run in ["run:a:b", "run:a"] {
                channels = json!({ "n": 1, AGENT_RESUME_KEY: held,
                                   SUBGRAPH_STATES_KEY: { run: { "channels": channels } } });
            }
            serde_json::from_value::<BTreeMap<String, Value>>(channels).unwrap()
        };
        let masked = mask_no_log(output(json!({ "work": "kept" })), &BTreeMap::new());
        assert_eq!(masked, output(json!(NO_LOG_SENTINEL)));
    }

    #[tokio::test]
    async fn no_condition_and_no_handler_sees_kept_results_even_in_a_nested_child_state() {
        // N3, completed: a named condition is given the same view as a handler (its host callback
        // may serialize the state it is given), and the view also drops the channel from every
        // child state kept under `__subgraphStates`, at any depth (a nested map's results).
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let mut nodes = InMemoryNodeRegistry::new();
        let by_look = Arc::clone(&seen);
        nodes.register(
            NodeId::from("look"),
            sync_handler(move |s| {
                let holds = serde_json::to_string(&s).unwrap().contains(MAP_RESULTS_KEY);
                by_look.lock().unwrap().push(("look".to_owned(), holds));
                NodeOutput::update(BTreeMap::new())
            }),
        );
        let mut conditions = InMemoryConditionRegistry::new();
        let by_peek = Arc::clone(&seen);
        conditions.register(
            "peek".to_owned(),
            Box::new(move |s| {
                let holds = serde_json::to_string(&s).unwrap().contains(MAP_RESULTS_KEY);
                by_peek.lock().unwrap().push(("peek".to_owned(), holds));
                true
            }),
        );
        let def = graph(
            vec![
                node("gate", NodeType::HumanGate),
                node("look", NodeType::Action),
            ],
            vec![edge(
                "e1",
                "gate",
                "look",
                EdgeType::Conditional,
                Some("peek"),
            )],
            "gate",
            vec![],
        );
        let runtime = GraphRuntime::new(def, nodes, conditions);
        let run_id = RunId::from("run-views");
        let mut planted = runtime
            .start(run_id.clone(), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(planted.status, GraphStatus::Suspended);
        // A host-kept state may hold a stale entry, and a kept child state a nested one.
        planted.channels.insert(
            MAP_RESULTS_KEY.to_owned(),
            json!({ "elsewhere:0": { "itemHash": "0", "result": null } }),
        );
        planted.channels.insert(
            SUBGRAPH_STATES_KEY.to_owned(),
            json!({ "elsewhere:sub": { "runId": "elsewhere:sub", "channels": {
                SUBGRAPH_STATES_KEY: { "elsewhere:sub:inner": { "channels": {
                    MAP_RESULTS_KEY: { "elsewhere:sub:inner:each:0": {} } } } } } } }),
        );
        runtime.checkpointer().save(Checkpoint {
            id: CheckpointId("run-views:planted".to_owned()),
            run_id: run_id.clone(),
            graph_state: planted,
            created_at: "0".to_owned(),
        });
        let done = runtime.resume(&run_id).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("peek".to_owned(), false), ("look".to_owned(), false)]
        );
        // The view hides; the state keeps what it kept (only the run's end drops the top level).
        assert!(serde_json::to_string(&done.channels[SUBGRAPH_STATES_KEY])
            .unwrap()
            .contains(MAP_RESULTS_KEY));
    }

    #[tokio::test]
    async fn a_cancelled_fan_out_keeps_its_results_and_its_resume_does_not_run_them_again() {
        // ADR 0044: a cancelled run resumes from its last checkpoint like any other, so the
        // results kept with the cancellation (N2) stay: dropping them would run A again then.
        let acted = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&cancel);
        let flag = Arc::clone(&cancel);
        let log = Arc::clone(&acted);
        // Cancel once B has acted: A has finished, B stops at its next boundary.
        let runtime = act_then_gate_runtime(&acted).with_cancel_check(Arc::new(move || {
            if log.lock().unwrap().iter().any(|name| name == "B") {
                flag.store(true, Ordering::SeqCst);
            }
            observed.load(Ordering::SeqCst)
        }));
        let cancelled = runtime
            .start(RunId::from("run-cancelled-map"), two_items())
            .await
            .unwrap();
        assert_eq!(cancelled.status, GraphStatus::Cancelled);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);
        assert_eq!(
            cancelled.channels.get(MAP_RESULTS_KEY),
            Some(&json!({ "run-cancelled-map:sub:0": {
                "itemHash": item_hash(&json!({ "name": "A" })),
                "result": { "name": "A", "acted": true }
            } }))
        );

        // The resume of the cancelled run re-enters the node: A is not run again, B goes on to
        // its gate.
        let resumed = resume_fresh(cancelled, &acted).await;
        assert_eq!(resumed.status, GraphStatus::Suspended);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);
    }

    #[test]
    fn logical_run_id_strips_one_or_several_fork_suffixes() {
        assert_eq!(logical_run_id("run-1"), "run-1");
        assert_eq!(logical_run_id("run-1:fork:7"), "run-1");
        assert_eq!(logical_run_id("run-1:fork:7:fork:2"), "run-1");
        // The fork marker can fall in the MIDDLE of a subgraph child's id — subgraph_run_id
        // appends `:{node_id}` onto whatever run_id it's given, fork suffix or not.
        assert_eq!(logical_run_id("run-1:fork:7:sub"), "run-1:sub");
        assert_eq!(logical_run_id("run-1:fork:7:sub:0"), "run-1:sub:0");
        // A node id that happens to contain "fork" but not the exact ":fork:<digits>" shape
        // is left alone — this is a suffix strip, not a substring scrub.
        assert_eq!(logical_run_id("run-1:forklift"), "run-1:forklift");
        assert_eq!(logical_run_id("run-1:node-a"), "run-1:node-a");
    }

    #[test]
    fn a_fork_adopts_each_item_record_under_its_own_id_even_for_a_node_named_fork() {
        // The match is the item's exact `:<node>:<index>` suffix, then the logical run: a node
        // named `fork` cannot make `run:fork:0` and `run:fork:1` the same item.
        let mut channels = upd(&[
            (
                SUBGRAPH_STATES_KEY,
                json!({ "run:fork:1": { "runId": "run:fork:1", "status": "suspended" },
                        "other:fork:0": { "runId": "other:fork:0" } }),
            ),
            (
                MAP_RESULTS_KEY,
                json!({ "run:fork:0": { "itemHash": "h0" } }),
            ),
        ]);
        let fork = RunId::from("run:fork:3");
        let ids: Vec<RunId> = (0..2)
            .map(|index| RunId(format!("run:fork:3:fork:{index}")))
            .collect();
        adopt_recorded_items(&mut channels, &fork, &NodeId::from("fork"), &ids);
        assert_eq!(
            channels[SUBGRAPH_STATES_KEY],
            json!({ "run:fork:3:fork:1": { "runId": "run:fork:3:fork:1", "status": "suspended" },
                    "other:fork:0": { "runId": "other:fork:0" } })
        );
        assert_eq!(
            channels[MAP_RESULTS_KEY],
            json!({ "run:fork:3:fork:0": { "itemHash": "h0" } })
        );

        // A run that is not a fork records its items under their own ids: nothing moves.
        let mut own = upd(&[(
            MAP_RESULTS_KEY,
            json!({ "run:each:0": { "itemHash": "h0" } }),
        )]);
        let before = own.clone();
        adopt_recorded_items(
            &mut own,
            &RunId::from("run"),
            &NodeId::from("each"),
            &[RunId::from("run:each:0")],
        );
        assert_eq!(own, before);
    }

    #[tokio::test]
    async fn replaying_the_resume_of_a_map_node_reattaches_its_items_instead_of_rerunning_them() {
        // ADR 0045 rev. 1, PR 1b: `replay_from` forks a new run id (`<run>:fork:<n>`). The fork's
        // items used to look for their snapshot and kept result under `<run>:fork:<n>:sub:<i>`,
        // found nothing, and started again: A ran again, B asked its gate again — a divergence
        // verify would report on a run that did not diverge.
        let acted = Arc::new(Mutex::new(Vec::new()));
        let suspended = act_then_gate_runtime(&acted)
            .start(RunId::from("run-fork"), two_items())
            .await
            .unwrap();
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);

        // As the bridge replays a segment: a fresh runtime, seeded with the state it started from.
        let runtime = act_then_gate_runtime(&acted);
        let run_id = RunId::from("run-fork");
        let checkpoint_id = CheckpointId("run-fork:resume-entry".to_owned());
        runtime.checkpointer().save(Checkpoint {
            id: checkpoint_id.clone(),
            run_id: run_id.clone(),
            graph_state: suspended.clone(),
            created_at: "0".to_owned(),
        });
        let replayed = runtime.replay_from(&run_id, &checkpoint_id).await.unwrap();
        assert!(replayed.run_id.0.starts_with("run-fork:fork:"));
        assert_eq!(
            *acted.lock().unwrap(),
            vec!["A", "B"],
            "no item ran again in the replay"
        );
        // The same end as the resume it replays: B passed its gate, the join is in index order.
        let resumed = resume_fresh(suspended, &acted).await;
        assert_eq!(replayed.status, GraphStatus::Completed);
        assert_eq!(
            replayed.channels.get("results"),
            resumed.channels.get("results")
        );
        assert_eq!(replayed.channels.get(SUBGRAPH_STATES_KEY), Some(&json!({})));
        assert_eq!(replayed.channels.get(MAP_RESULTS_KEY), None);
    }

    #[tokio::test]
    async fn a_fork_from_before_the_map_node_runs_its_items_afresh_beside_the_original() {
        // A fork adopts only what its own state records: in the runtime that ran the original, a
        // fork from the entry checkpoint does not attach to the original's item runs.
        let acted = Arc::new(Mutex::new(Vec::new()));
        let runtime = act_then_gate_runtime(&acted);
        let run_id = RunId::from("run-early");
        runtime.start(run_id.clone(), two_items()).await.unwrap();
        let done = runtime.resume(&run_id).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);

        let entry = runtime.checkpoints(&run_id)[0].id.clone();
        let fork = runtime.replay_from(&run_id, &entry).await.unwrap();
        assert_eq!(fork.status, GraphStatus::Suspended);
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B", "A", "B"]);
        let fork_items: Vec<String> = fork.channels[MAP_RESULTS_KEY]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(fork_items, vec![format!("{}:sub:0", fork.run_id.0)]);
        // The original's item runs are untouched.
        assert_eq!(
            runtime
                .checkpointer()
                .load(&RunId::from("run-early:sub:1"))
                .unwrap()
                .graph_state
                .status,
            GraphStatus::Completed
        );
    }

    #[tokio::test]
    async fn kept_results_cannot_be_forged_and_no_handler_sees_them() {
        let acted = Arc::new(Mutex::new(Vec::new()));
        // A run's input naming A as finished is dropped: A still runs.
        let forged = json!({ "run-forged:sub:0": {
            "itemHash": item_hash(&json!({ "name": "A" })),
            "result": { "name": "A", "acted": "forged" }
        } });
        let mut input = two_items();
        input.insert(MAP_RESULTS_KEY.to_owned(), forged.clone());
        let suspended = act_then_gate_runtime(&acted)
            .start(RunId::from("run-forged"), input)
            .await
            .unwrap();
        assert_eq!(*acted.lock().unwrap(), vec!["A", "B"]);
        assert_ne!(suspended.channels.get(MAP_RESULTS_KEY), Some(&forged));

        // A node's update cannot write the channel either, and no handler — the parent's, or a
        // map child's started without an input mapping — is ever given it (N3).
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let mut nodes = InMemoryNodeRegistry::new();
        for id in ["forge", "look", "c_look"] {
            let seen = Arc::clone(&seen);
            nodes.register(
                NodeId::from(id),
                sync_handler(move |s| {
                    seen.lock()
                        .unwrap()
                        .push((id.to_owned(), s.channels.contains_key(MAP_RESULTS_KEY)));
                    NodeOutput::update(upd(&[(MAP_RESULTS_KEY, json!({ "x": 1 }))]))
                }),
            );
        }
        let child = GraphDefinition {
            id: GraphId::from("look_child"),
            ..graph(
                vec![node("c_look", NodeType::Action)],
                vec![],
                "c_look",
                vec![],
            )
        };
        let each = NodeDefinition {
            subgraph_id: Some(GraphId::from("look_child")),
            map_subgraph: Some(MapSubgraph {
                over_channel: "items".to_owned(),
                join_at: "results".to_owned(),
            }),
            ..node("each", NodeType::Subgraph)
        };
        let def = graph(
            vec![
                node("forge", NodeType::Action),
                node("gate", NodeType::HumanGate),
                each,
                node("look", NodeType::Action),
            ],
            vec![
                edge("e1", "forge", "gate", EdgeType::Default, None),
                edge("e2", "gate", "each", EdgeType::Default, None),
                edge("e3", "each", "look", EdgeType::Default, None),
            ],
            "forge",
            vec![
                channel("items", ChannelReducer::Replace),
                channel("results", ChannelReducer::Replace),
            ],
        );
        let runtime = GraphRuntime::new(def, nodes, InMemoryConditionRegistry::new())
            .with_subgraphs(vec![child]);
        let run_id = RunId::from("run-hidden");
        let at_gate = runtime
            .start(run_id.clone(), upd(&[("items", json!([{ "name": "A" }]))]))
            .await
            .unwrap();
        assert_eq!(
            at_gate.channels.get(MAP_RESULTS_KEY),
            None,
            "a node cannot write it"
        );
        // A host-kept state may hold one (here, a stale entry of another node): plant it in the
        // suspended checkpoint the resume starts from.
        let mut planted = at_gate;
        planted.channels.insert(
            MAP_RESULTS_KEY.to_owned(),
            json!({ "elsewhere:0": { "itemHash": "0", "result": null } }),
        );
        runtime.checkpointer().save(Checkpoint {
            id: CheckpointId("run-hidden:planted".to_owned()),
            run_id: run_id.clone(),
            graph_state: planted,
            created_at: "0".to_owned(),
        });
        let done = runtime.resume(&run_id).await.unwrap();
        assert_eq!(done.status, GraphStatus::Completed);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("forge".to_owned(), false),
                ("c_look".to_owned(), false),
                ("look".to_owned(), false)
            ]
        );
        // A run that ends keeps no item results.
        assert_eq!(done.channels.get(MAP_RESULTS_KEY), None);
    }
}
