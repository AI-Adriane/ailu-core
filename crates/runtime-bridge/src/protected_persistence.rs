//! ADR 0061 host protocol for catalog checkpoint boundaries.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use ailu_graph_core::{GraphState, GraphStatus, RunId};
use ailu_graph_runtime::{
    AuthorityLossReason, Checkpoint, RunEvent, TransitionBoundary, TransitionCursor,
    TransitionError, TransitionFuture, TransitionMode, TransitionReceipt, TransitionSink,
    APPROVAL_IDS_CHANNEL, SUBGRAPH_STATES_KEY,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};

use crate::{
    catalog_approvals::{
        filing_plan, resume_problems, ApprovalToFile, FilingInput, ResumeCheckInput,
    },
    spec::EngineSpec,
    Entry, SharedCallbacks,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunFence {
    root_run_id: RunId,
    epoch: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PersistenceSpec {
    fence: RunFence,
    root_cursor: TransitionCursor,
    child_cursors: BTreeMap<String, TransitionCursor>,
    pub(crate) checkpoints: TransitionMode,
    #[serde(default)]
    approval_records: Option<Map<String, Value>>,
}

#[derive(Default)]
struct Target {
    revision: Option<String>,
    seen: HashSet<String>,
}

impl Target {
    fn new(revision: Option<String>) -> Self {
        Self {
            seen: revision.iter().cloned().collect(),
            revision,
        }
    }
}

struct Revisions {
    root_control: String,
    targets: HashMap<String, Target>,
}

struct Invocation {
    callbacks: SharedCallbacks,
    fence: RunFence,
    revisions: Mutex<Revisions>,
    nonce: String,
    sequence: AtomicU64,
    graph: Value,
    subgraphs: Option<Vec<Value>>,
    previous_state: Option<Value>,
    refusal: Mutex<Option<String>>,
}

pub(crate) struct ProtectedSink(Arc<Invocation>);

impl ProtectedSink {
    pub(crate) fn new(
        spec: &mut EngineSpec,
        entry: &Entry,
        persistence: PersistenceSpec,
        callbacks: SharedCallbacks,
    ) -> Result<Self, TransitionError> {
        let PersistenceSpec {
            fence,
            root_cursor,
            child_cursors,
            approval_records,
            ..
        } = persistence;
        if spec.host_checkpointer {
            return Err(protocol(
                "persistence and hostCheckpointer are mutually exclusive",
            ));
        }
        let root = fence.root_run_id.as_str();
        let actual_run_id = match entry {
            Entry::Start => spec.run_id.as_deref().unwrap_or(root),
            Entry::Resume => spec
                .state
                .as_ref()
                .map(|state| state.run_id.as_str())
                .ok_or_else(|| protocol("protected resume requires state"))?,
            _ => return Err(protocol("protected persistence supports start and resume")),
        };
        if root.is_empty() || root != actual_run_id || fence.epoch > (1_u64 << 53) - 1 {
            return Err(protocol("invalid fence or root run ID"));
        }
        if child_cursors.iter().any(|(id, cursor)| {
            id.is_empty()
                || id == root
                || cursor.root_control_revision != root_cursor.root_control_revision
        }) {
            return Err(protocol("invalid child cursor"));
        }

        let graph = json!(spec.graph);
        let subgraphs = Some(spec.subgraphs.iter().map(|graph| json!(graph)).collect());
        let previous_state = if matches!(entry, Entry::Resume) {
            let state = spec.state.as_ref().expect("resume state was validated");
            if state.graph_id != spec.graph.id {
                return Err(protocol("resume checkpoint does not match the graph ID"));
            }
            Some(json!(state))
        } else {
            None
        };
        if let Some(state) = &previous_state {
            let approvals = approval_records
                .ok_or_else(|| protocol("protected resume requires approval records"))?;
            let problems = resume_problems(&ResumeCheckInput {
                graph: graph.clone(),
                subgraphs: subgraphs.clone(),
                state: state.clone(),
                approved_tools: spec.approved_tools.clone(),
                approvals,
            });
            if !problems.is_empty() {
                return Err(protocol(problems.join("; ")));
            }
        }

        // Proposal identities are unique across invocations, including after process loss.
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| {
            protocol(format!("could not generate an invocation nonce: {error}"))
        })?;
        let nonce = format!("{:032x}", u128::from_be_bytes(nonce));
        let targets = child_cursors
            .into_iter()
            .map(|(id, cursor)| (id, Target::new(cursor.target_revision)))
            .chain(std::iter::once((
                root.to_owned(),
                Target::new(root_cursor.target_revision),
            )))
            .collect();
        spec.run_id = Some(root.to_owned());
        Ok(Self(Arc::new(Invocation {
            callbacks,
            fence,
            revisions: Mutex::new(Revisions {
                root_control: root_cursor.root_control_revision,
                targets,
            }),
            nonce,
            sequence: AtomicU64::default(),
            graph,
            subgraphs,
            previous_state,
            refusal: Mutex::default(),
        })))
    }

    pub(crate) fn root(&self) -> RunId {
        self.0.fence.root_run_id.clone()
    }

    pub(crate) fn approval_refusal(&self) -> Option<String> {
        self.0
            .refusal
            .lock()
            .expect("approval refusal mutex poisoned")
            .take()
    }
}

#[derive(Serialize)]
struct Gate {
    id: String,
    request: ApprovalToFile,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Proposal<'a> {
    fence: &'a RunFence,
    target_run_id: &'a RunId,
    expected_revision: &'a TransitionCursor,
    transition_id: &'a str,
    checkpoint: &'a Checkpoint,
    events: &'a [RunEvent],
    gates: &'a [Gate],
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum HostDecision {
    Committed {
        cursor: TransitionCursor,
        checkpoint: Value,
    },
    AlreadyCommitted {
        cursor: TransitionCursor,
        checkpoint: Value,
    },
    Superseded {
        reason: AuthorityLossReason,
    },
    ProtocolError {
        message: String,
    },
}

impl TransitionSink for ProtectedSink {
    fn commit(&self, boundary: TransitionBoundary) -> TransitionFuture {
        let invocation = Arc::clone(&self.0);
        Box::pin(async move { invocation.commit(boundary).await })
    }
}

impl Invocation {
    async fn commit(
        &self,
        mut boundary: TransitionBoundary,
    ) -> Result<TransitionBoundary, TransitionError> {
        let target = boundary.checkpoint.run_id.clone();
        let is_root = target == self.fence.root_run_id;
        let expected = {
            let revisions = self.revisions.lock().expect("revision mutex poisoned");
            TransitionCursor {
                root_control_revision: revisions.root_control.clone(),
                target_revision: revisions
                    .targets
                    .get(target.as_str())
                    .and_then(|target| target.revision.clone()),
            }
        };
        let ordinal = self.sequence.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}:{ordinal}", self.nonce);
        let descendant_parked = boundary.events.iter().any(
            |event| matches!(event, RunEvent::RunSuspended { run_id, .. } if run_id != &target),
        );
        let (gates, refusal) = if is_root
            && (boundary.checkpoint.graph_state.status != GraphStatus::Cancelled
                || descendant_parked)
        {
            self.plan_approvals(&mut boundary.checkpoint.graph_state, &id)
        } else {
            (Vec::new(), None)
        };
        let proposal = Proposal {
            fence: &self.fence,
            target_run_id: &target,
            expected_revision: &expected,
            transition_id: &id,
            checkpoint: &boundary.checkpoint,
            events: &boundary.events,
            gates: &gates,
        };
        let payload =
            serde_json::to_string(&proposal).map_err(|error| protocol(error.to_string()))?;
        let decision = self
            .callbacks
            .on_transition(payload)
            .await
            .map_err(TransitionError::Storage)?;
        let decision =
            serde_json::from_str(&decision).map_err(|error| protocol(error.to_string()))?;
        let (cursor, checkpoint, duplicate) = match decision {
            HostDecision::Committed { cursor, checkpoint } => (cursor, checkpoint, false),
            HostDecision::AlreadyCommitted { cursor, checkpoint } => (cursor, checkpoint, true),
            HostDecision::Superseded { reason } => {
                return Err(TransitionError::AuthorityLost(reason))
            }
            HostDecision::ProtocolError { message } => return Err(protocol(message)),
        };
        let revision = cursor
            .target_revision
            .as_ref()
            .ok_or_else(|| protocol("receipt has an invalid cursor"))?;
        if expected.target_revision.as_ref() == Some(revision)
            || (!is_root && cursor.root_control_revision != expected.root_control_revision)
        {
            return Err(protocol("receipt must advance the scoped target revision"));
        }
        if !same_json(&checkpoint, &json!(boundary.checkpoint)) {
            let Some(replacement) = cancelled_boundary(&boundary, !gates.is_empty()) else {
                return Err(protocol("receipt changed the checkpoint"));
            };
            if !same_json(&checkpoint, &json!(replacement.checkpoint)) {
                return Err(protocol("receipt changed the checkpoint"));
            }
            boundary = replacement;
        }
        let mut revisions = self.revisions.lock().expect("revision mutex poisoned");
        let target = revisions.targets.entry(target.0).or_default();
        if target.seen.contains(revision) {
            return Err(protocol("receipt reused a target revision"));
        }
        if duplicate {
            return Err(TransitionError::AlreadyCommitted(Box::new(
                TransitionReceipt { cursor, checkpoint },
            )));
        }

        boundary.checkpoint =
            serde_json::from_value(checkpoint).map_err(|error| protocol(error.to_string()))?;
        target.seen.insert(revision.clone());
        target.revision = Some(revision.clone());
        if is_root {
            revisions.root_control = cursor.root_control_revision;
            *self
                .refusal
                .lock()
                .expect("approval refusal mutex poisoned") = refusal;
        }
        Ok(boundary)
    }

    fn plan_approvals(
        &self,
        state: &mut GraphState,
        transition_id: &str,
    ) -> (Vec<Gate>, Option<String>) {
        if !matches!(
            state.status,
            GraphStatus::Suspended
                | GraphStatus::Completed
                | GraphStatus::Failed
                | GraphStatus::Cancelled
        ) {
            return (Vec::new(), None);
        }
        let plan = filing_plan(&FilingInput {
            graph: self.graph.clone(),
            subgraphs: self.subgraphs.clone(),
            state: json!(state),
            previous_state: self.previous_state.clone(),
        });
        if plan.clear_approval_ids {
            state
                .channels
                .insert(APPROVAL_IDS_CHANNEL.to_owned(), json!([]));
        }
        let gates: Vec<_> = plan
            .requests
            .into_iter()
            .enumerate()
            .map(|(index, request)| Gate {
                id: format!("{transition_id}:gate:{index}"),
                request,
            })
            .collect();
        if !gates.is_empty() {
            state.channels.insert(
                APPROVAL_IDS_CHANNEL.to_owned(),
                Value::Array(
                    gates
                        .iter()
                        .map(|gate| Value::String(gate.id.clone()))
                        .collect(),
                ),
            );
        }
        (gates, plan.refusal)
    }
}

// Host bindings can spell an integral JSON number as either 1 or 1.0.
fn same_json(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            actual.len() == expected.len()
                && actual.iter().all(|(key, value)| {
                    expected
                        .get(key)
                        .is_some_and(|expected| same_json(value, expected))
                })
        }
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| same_json(actual, expected))
        }
        (Value::Number(actual), Value::Number(expected)) => {
            actual == expected || same_integer(actual, expected) || same_integer(expected, actual)
        }
        _ => actual == expected,
    }
}

fn same_integer(integer: &Number, float: &Number) -> bool {
    let Some(integer) = integer
        .as_i64()
        .map(i128::from)
        .or_else(|| integer.as_u64().map(i128::from))
    else {
        return false;
    };
    float.is_f64()
        && float
            .as_f64()
            .is_some_and(|value| value.fract() == 0.0 && value as i128 == integer)
}

fn cancelled_boundary(
    boundary: &TransitionBoundary,
    has_new_gates: bool,
) -> Option<TransitionBoundary> {
    let mut checkpoint = boundary.checkpoint.clone();
    let state = &mut checkpoint.graph_state;
    match state.status {
        GraphStatus::Running => {}
        GraphStatus::Suspended
            if state
                .channels
                .get(SUBGRAPH_STATES_KEY)
                .is_none_or(|states| {
                    states.as_object().is_some_and(|states| states.is_empty())
                }) => {}
        _ => return None,
    }
    state.status = GraphStatus::Cancelled;
    if has_new_gates {
        state.channels.remove(APPROVAL_IDS_CHANNEL);
    }
    let mut events = boundary.events.clone();
    let timestamp = match events.last() {
        Some(RunEvent::RunSuspended {
            run_id, timestamp, ..
        }) if run_id == &state.run_id => {
            let timestamp = timestamp.clone();
            events.pop();
            timestamp
        }
        _ => checkpoint.created_at.clone(),
    };
    events.push(RunEvent::RunCancelled {
        run_id: state.run_id.clone(),
        node_id: state.current_node_id.clone(),
        timestamp,
    });
    Some(TransitionBoundary { checkpoint, events })
}

pub(crate) fn protocol(message: impl Into<String>) -> TransitionError {
    TransitionError::Protocol(message.into())
}
