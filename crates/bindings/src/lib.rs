//! Node bindings (napi-rs) over the Rust engine.
//!
//! Two layers:
//!
//! 1. **Sync JSON helpers** (`validate_graph_json`, `compile_graph_yaml_json`,
//!    `engine_version`) — JSON in / JSON out, no callbacks. The original surface,
//!    kept working.
//! 2. **The async run bridge** (`engine_run` / `engine_resume` /
//!    `engine_approve_and_resume`) — drives a Rust [`GraphRuntime`] from a JS caller
//!    while calling user-supplied JS closures back from Rust:
//!      * custom node handlers (`on_node` with `{ kind: "node", ... }`),
//!      * tool `execute` fns (`on_node` with `{ kind: "tool", ... }`),
//!      * named condition predicates (`on_condition`),
//!      * a fire-and-forget run-event sink (`on_event`).
//!
//!    These entry points are **async** napi fns: each returns a JS `Promise`, so the
//!    event loop stays free to service the [`ThreadsafeFunction`] callbacks while the
//!    Rust run future is parked on a oneshot. A synchronous fn would block the JS
//!    main thread and deadlock (the callbacks could never run). The run future is
//!    `Send` (see `graph-runtime`), which is what lets napi's tokio runtime drive it.
//!
//! The JS seam callbacks are **async**: `on_node` and `on_condition` return a
//! `Promise`, and Rust *awaits* it. `ThreadsafeFunction::call_async` (napi 3 takes the
//! `Return = Promise<_>` from the TSFN generics, not a turbofish) resolves the
//! synchronously-returned promise object, and a further `.await` drives that promise to
//! its JS-resolved value (napi's `Promise<T>` implements both `FromNapiValue` and
//! `Future`). So `on_node` resolves to a JSON string, or to a [`HostNodeInterrupt`] when a
//! host node stops the run, and `on_condition` to a boolean-ish JSON string, each *after*
//! any JS `await` inside the callback. `on_event` stays fire-and-forget (no return awaited).

#![deny(clippy::all)]

use std::sync::Arc;

use ailu_graph_ailu::compile_graph_yaml;
use ailu_graph_core::{validate_graph, GraphDefinition};
use ailu_runtime_bridge::{BridgeResult, Entry, HostCallbacks, HostNodeReply};
use async_trait::async_trait;
use napi::bindgen_prelude::{Either, Promise};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::Status;
use napi_derive::napi;
use serde_json::Value;

/// A JS callback taking one string argument. Declared as a napi `ThreadsafeFunction`
/// (which is `Send + Sync`) so the async run future can capture it across `.await`
/// points — a bare `JsFunction` is `!Send` and would make the future non-`Send`.
///
/// napi 3 removed `ErrorStrategy`; the napi-2 `Fatal` behavior is now the
/// `CalleeHandled = false` const-generic (the 5th type param): JS receives
/// `(payloadString)` with no leading error argument, `.call(...)` takes a bare
/// `String` (not a `Result`), and a JS throw surfaces as a fatal napi exception.
/// `Return = Promise<String>` is what the async seams that only answer text
/// (`on_condition`, the optional callbacks) await; `on_node` is a [`NodeCallback`].
/// `on_event` is fire-and-forget and never awaits it. `CallJsBackArgs`
/// stays the default `T` (`String`) so the napi-generated marshalling passes the
/// payload as a single JS string argument.
type StringCallback = ThreadsafeFunction<String, Promise<String>, String, Status, false>;

/// What `on_node` resolves to when a host node interrupts the run (ADR 0063): the interruption as
/// JSON text, which the bridge checks. An object, never text: no update can be read as one, and an
/// engine that does not know it fails the node instead of finishing it.
#[napi(object)]
pub struct HostNodeInterrupt {
    pub interrupt: String,
}

/// The `on_node` seam: a [`StringCallback`] that may also resolve to an interruption.
type NodeCallback =
    ThreadsafeFunction<String, Promise<Either<String, HostNodeInterrupt>>, String, Status, false>;

#[derive(Clone)]
struct NapiCallbacks {
    on_node: Arc<NodeCallback>,
    on_condition: Arc<StringCallback>,
    on_event: Arc<StringCallback>,
    /// Cooperative cancellation (ADR 0044). OPTIONAL: a JS caller built against the previous
    /// signature passes only three callbacks, and the run then behaves exactly as before
    /// (never cancelled). Reuses the awaited, value-returning shape of `on_condition` —
    /// `on_event` is fire-and-forget and structurally cannot answer a question.
    is_cancelled: Option<Arc<StringCallback>>,
    /// The host's checkpoint store (ADR 0049 D1). OPTIONAL like `is_cancelled`: a caller that
    /// keeps no checkpoints passes nothing, and the spec never asks for them.
    on_checkpoint: Option<Arc<StringCallback>>,
    on_transition: Option<Arc<StringCallback>>,
}

impl NapiCallbacks {
    fn new(
        on_node: NodeCallback,
        on_condition: StringCallback,
        on_event: StringCallback,
        is_cancelled: Option<StringCallback>,
        on_checkpoint: Option<StringCallback>,
    ) -> Self {
        Self {
            on_node: Arc::new(on_node),
            on_condition: Arc::new(on_condition),
            on_event: Arc::new(on_event),
            is_cancelled: is_cancelled.map(Arc::new),
            on_checkpoint: on_checkpoint.map(Arc::new),
            on_transition: None,
        }
    }
}

#[async_trait]
impl HostCallbacks for NapiCallbacks {
    async fn on_node(&self, payload: Value) -> BridgeResult<String> {
        match self.on_host_node(payload).await? {
            HostNodeReply::Update(text) => Ok(text),
            HostNodeReply::Interrupt(_) => Err("only a host node can interrupt the run".to_owned()),
        }
    }

    async fn on_host_node(&self, payload: Value) -> BridgeResult<HostNodeReply> {
        let promise = self
            .on_node
            .call_async(payload.to_string())
            .await
            .map_err(|error| error.to_string())?;
        match promise.await.map_err(|error| error.to_string())? {
            Either::A(update) => Ok(HostNodeReply::Update(update)),
            Either::B(reply) => Ok(HostNodeReply::Interrupt(reply.interrupt)),
        }
    }

    fn on_condition(&self, payload: Value) -> BridgeResult<bool> {
        call_js_bool_awaiting(&self.on_condition, payload)
    }

    fn on_event(&self, payload_json: String) {
        let _ = self
            .on_event
            .call(payload_json, ThreadsafeFunctionCallMode::NonBlocking);
    }

    /// Ask JS whether this run should stop. Absent callback (an older caller) or a failed
    /// call both read as "not cancelled": cancellation must never be INVENTED by a transport
    /// hiccup — the run continues and the embedder can ask again at the next boundary.
    fn is_cancelled(&self) -> bool {
        self.is_cancelled
            .as_ref()
            .is_some_and(|cb| call_js_bool_awaiting(cb, Value::Null).unwrap_or(false))
    }

    /// ADR 0049 D1: hand the checkpoint to JS and wait for its store to keep it. A rejected
    /// promise — the store could not keep it — stops the run.
    async fn on_checkpoint(&self, checkpoint_json: String) -> BridgeResult<()> {
        match &self.on_checkpoint {
            Some(tsfn) => call_js_text(tsfn, checkpoint_json).await.map(|_| ()),
            None => Ok(()),
        }
    }
    async fn on_transition(&self, proposal_json: String) -> BridgeResult<String> {
        let callback = self
            .on_transition
            .as_ref()
            .ok_or_else(|| "the host has no protected transition callback".to_owned())?;
        call_js_text(callback, proposal_json).await
    }
}

fn to_napi(error: String) -> napi::Error {
    napi::Error::from_reason(error)
}

async fn call_js_string(tsfn: &StringCallback, payload: Value) -> BridgeResult<String> {
    call_js_text(tsfn, payload.to_string()).await
}

/// Call a JS seam with a string as it is (a serialized checkpoint, not a JSON value to encode)
/// and await the promise it returns.
async fn call_js_text(tsfn: &StringCallback, text: String) -> BridgeResult<String> {
    let promise: Promise<String> = tsfn
        .call_async(text)
        .await
        .map_err(|error| error.to_string())?;
    promise.await.map_err(|error| error.to_string())
}

fn call_js_bool_awaiting(tsfn: &Arc<StringCallback>, payload: Value) -> BridgeResult<bool> {
    let tsfn = Arc::clone(tsfn);
    let (tx, rx) = std::sync::mpsc::sync_channel::<BridgeResult<String>>(1);
    tokio::task::block_in_place(move || {
        napi::bindgen_prelude::spawn(async move {
            let result = call_js_string(&tsfn, payload).await;
            let _ = tx.send(result);
        });
        rx.recv()
            .map_err(|_| "condition callback dropped without a value".to_owned())?
            .map(|text| ailu_runtime_bridge::parse_bool(&text))
    })
}

/// Version of the bound Rust engine.
#[napi]
pub fn engine_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Validate a graph definition (JSON). Returns a JSON array of validation errors —
/// empty when the graph is structurally sound. Errors on malformed JSON.
#[napi]
pub fn validate_graph_json(definition_json: String) -> napi::Result<String> {
    let definition: GraphDefinition = serde_json::from_str(&definition_json)
        .map_err(|error| napi::Error::from_reason(format!("invalid graph JSON: {error}")))?;
    let errors = validate_graph(&definition);
    serde_json::to_string(&errors).map_err(|error| napi::Error::from_reason(error.to_string()))
}

/// Compile graph DSL YAML into a validated `GraphDefinition` (JSON string).
/// Throws with a clear message on parse, DSL, or structural validation failure.
#[napi]
pub fn compile_graph_yaml_json(yaml: String) -> napi::Result<String> {
    let definition =
        compile_graph_yaml(&yaml).map_err(|error| napi::Error::from_reason(error.to_string()))?;
    serde_json::to_string(&definition).map_err(|error| napi::Error::from_reason(error.to_string()))
}

/// Build the `EngineSpec` of a catalog graph (ADR 0045 D3.2): the engine reads the
/// `component` / `agent` / `mapAgents` carriers of the graph's and its subgraphs' nodes.
/// `input_json` is `{ graph, subgraphs?, hostNodes?, hostTools?, providerKeys?, fsPolicy?,
/// skills? }`; the result is `{ spec, warnings }`, or `{ error: { kind, message, nodeId?,
/// reason? } }` when a binding or a carrier cannot be used. Throws only on malformed input JSON.
#[napi]
pub fn engine_spec_from_catalog(input_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::catalog::catalog_spec_json(&input_json).map_err(to_napi)
}

/// What a catalog run's host files in its approval store (ADR 0045 D3.1): `{ graph, subgraphs?,
/// state, previousState? }` in (`previousState` for a resume), `{ clearApprovalIds, requests:
/// [{ runId, nodeId, requestedBy, subject }] }` out. Throws on malformed input JSON.
#[napi]
pub fn engine_catalog_approval_plan(input_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::catalog_approvals::filing_plan_json(&input_json).map_err(to_napi)
}

/// The stashed approval ids a resume of a catalog run must read back from the store (ADR 0045
/// D3.1): a `GraphState` in, a JSON array of ids out (empty when the run is not suspended).
#[napi]
pub fn engine_catalog_approvals_to_check(state_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::catalog_approvals::approvals_to_check_json(&state_json).map_err(to_napi)
}

/// A call's identity (ADR 0051 D1): `"<name>#" + hex(sha256(callInputOf(inputJson)))`, from the
/// arguments' JSON text. Throws when `input_json` is not JSON.
#[napi]
pub fn call_key_of(name: String, input_json: String) -> napi::Result<String> {
    ailu_agents_core::call_key_of_json(&name, &input_json).map_err(to_napi)
}

/// The canonical text of a call's arguments, the exact bytes its call key hashes (ADR 0051 D1).
/// Throws when `input_json` is not JSON.
#[napi]
pub fn call_input_of(input_json: String) -> napi::Result<String> {
    ailu_agents_core::call_input_of_json(&input_json).map_err(to_napi)
}

/// Why a resume of a catalog run may not go on (ADR 0045 D3.1): `{ graph, subgraphs?, state,
/// approvedTools?, approvals: { <id>: record | null } }` in, a JSON array of problems out —
/// empty when the resume may go on. Throws on malformed input JSON.
#[napi]
pub fn engine_catalog_resume_problems(input_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::catalog_approvals::resume_problems_json(&input_json).map_err(to_napi)
}

/// Replay-as-evidence (ADR 0038), decided by the engine (ADR 0045 D3.4): compare the ordered
/// `{ status, subject }` decisions of an attested chain with a replay's. Returns `{ ok, attested,
/// replayed, mismatches: [{ index, attested?, replayed? }] }` as JSON.
#[napi]
pub fn engine_verify_replay_decisions(
    attested_json: String,
    replayed_json: String,
) -> napi::Result<String> {
    ailu_runtime_bridge::run_insight::verify_replay_decisions_json(&attested_json, &replayed_json)
        .map_err(to_napi)
}

/// Explain a run from its `GraphState` and, optionally, its run events (ADR 0045 D3.4): status,
/// suspension and what unblocks it, failure, channel names, recent events — as JSON.
#[napi]
pub fn engine_explain_run(state_json: String, events_json: Option<String>) -> napi::Result<String> {
    ailu_runtime_bridge::run_insight::explain_run_json(&state_json, events_json.as_deref())
        .map_err(to_napi)
}

/// One-shot LLM completion over the Rust gateway (ADR 0031 — backs the SDK `Model.invoke()`
/// overlay). `request_json` is a serialized `LlmRequest` (provider / model / messages / …), with
/// an optional `baseUrl` for a custom OpenAI-compatible endpoint; `provider_keys_json` is a
/// `{ "<provider>": "<key>" }` map (may be `"{}"` → env keys, else a deterministic mock).
/// Resolves to a serialized `LlmResponse`. The HTTP happens in Rust — no TS provider client, one
/// engine (`ailu_runtime_bridge::llm_complete_json`, shared with the Python SDK).
#[napi(ts_return_type = "Promise<string>")]
pub async fn llm_complete(
    request_json: String,
    provider_keys_json: String,
) -> napi::Result<String> {
    ailu_runtime_bridge::llm_complete_json(&request_json, &provider_keys_json)
        .await
        .map_err(to_napi)
}

/// Embed texts through the provider's API (ADR 0045 M4): `{ provider?, apiKey?, model?, baseUrl?,
/// dimensions? }` and a JSON array of texts in; resolves to the vectors as JSON.
#[napi(ts_return_type = "Promise<string>")]
pub async fn engine_embed(options_json: String, texts_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::vectors::embed_json(&options_json, &texts_json)
        .await
        .map_err(to_napi)
}

/// The request body (JSON) an embeddings call sends for the texts (ADR 0045 M4).
#[napi]
pub fn engine_embeddings_body(options_json: String, texts_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::vectors::embeddings_body_json(&options_json, &texts_json).map_err(to_napi)
}

/// Read an embeddings API response (JSON) into its vectors (JSON) (ADR 0045 M4).
#[napi]
pub fn engine_parse_embeddings_response(response_json: String) -> napi::Result<String> {
    ailu_runtime_bridge::vectors::parse_embeddings_response_json(&response_json).map_err(to_napi)
}

/// The `k` stored items most similar to the embedding, by cosine similarity (ADR 0045 M4).
#[napi]
pub fn engine_query_vectors(
    items_json: String,
    embedding_json: String,
    k: i64,
) -> napi::Result<String> {
    ailu_runtime_bridge::vectors::query_vectors_json(&items_json, &embedding_json, k)
        .map_err(to_napi)
}

/// Cosine similarity of two vectors (JSON arrays) (ADR 0045 M4).
#[napi]
pub fn engine_cosine_similarity(a_json: String, b_json: String) -> napi::Result<f64> {
    ailu_runtime_bridge::vectors::cosine_similarity_json(&a_json, &b_json).map_err(to_napi)
}

/// Start a fresh run of a graph on the Rust engine.
///
/// `spec_json` is an [`ailu_runtime_bridge::spec::EngineSpec`]: the graph, the run id, optional
/// initial channel data, the agent configs, and the ids/names whose handlers live
/// in JS. The three callbacks bridge back to JS:
/// - `on_node(payloadJson) -> Promise<updateJson>` for JS node handlers and JS tools; a node
///   handler may resolve to a [`HostNodeInterrupt`] instead (ADR 0063),
/// - `on_condition(payloadJson) -> Promise<"true"|"false">` for named conditions,
/// - `on_event(payloadJson)` (fire-and-forget) for run-lifecycle events,
/// - `is_cancelled()` (OPTIONAL, ADR 0044) polled at every node boundary — `"true"` stops the
///   run cleanly with status `cancelled` after its last checkpoint. Omit it for the previous
///   behaviour (a run that can only end by completing, suspending or failing).
/// - `on_checkpoint(checkpointJson)` (OPTIONAL, ADR 0049) awaited at every checkpoint when the
///   spec sets `hostCheckpointer` — the host keeps the checkpoint before the run goes on; a
///   rejected promise stops the run. Omit it to keep checkpoints in the engine's memory only.
///
/// Resolves to a JSON [`ailu_runtime_bridge::spec::RunOutcome`] (final state + any pending
/// approvals + the serialized state needed for `engine_approve_and_resume`).
#[napi(
    ts_args_type = "specJson: string, onNode: (payloadJson: string) => string | Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => boolean | string | Promise<boolean | string>, onEvent: (payloadJson: string) => void, isCancelled?: (payloadJson: string) => boolean | string | Promise<boolean | string>, onCheckpoint?: (checkpointJson: string) => string | Promise<string>",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_run(
    spec_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    is_cancelled: Option<StringCallback>,
    on_checkpoint: Option<StringCallback>,
) -> napi::Result<String> {
    let callbacks = Arc::new(NapiCallbacks::new(
        on_node,
        on_condition,
        on_event,
        is_cancelled,
        on_checkpoint,
    ));
    ailu_runtime_bridge::run(spec_json, callbacks, Entry::Start)
        .await
        .map_err(to_napi)
}

/// Resume a previously suspended run from its serialized state (carried in
/// `spec_json.state`). Same callbacks as [`engine_run`].
#[napi(
    ts_args_type = "specJson: string, onNode: (payloadJson: string) => string | Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => boolean | string | Promise<boolean | string>, onEvent: (payloadJson: string) => void, isCancelled?: (payloadJson: string) => boolean | string | Promise<boolean | string>, onCheckpoint?: (checkpointJson: string) => string | Promise<string>",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_resume(
    spec_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    is_cancelled: Option<StringCallback>,
    on_checkpoint: Option<StringCallback>,
) -> napi::Result<String> {
    let callbacks = Arc::new(NapiCallbacks::new(
        on_node,
        on_condition,
        on_event,
        is_cancelled,
        on_checkpoint,
    ));
    ailu_runtime_bridge::run(spec_json, callbacks, Entry::Resume)
        .await
        .map_err(to_napi)
}

/// Start a catalog run with the awaited protected transaction callback (ADR 0061).
#[napi(
    ts_args_type = "specJson: string, onNode: (payloadJson: string) => Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => Promise<string>, onEvent: (payloadJson: string) => void, onTransition: (proposalJson: string) => Promise<string>, isCancelled?: () => Promise<string>",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_run_protected(
    spec_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    on_transition: StringCallback,
    is_cancelled: Option<StringCallback>,
) -> String {
    let mut callbacks = NapiCallbacks::new(on_node, on_condition, on_event, is_cancelled, None);
    callbacks.on_transition = Some(Arc::new(on_transition));
    protected_outcome(spec_json, callbacks, Entry::Start).await
}

/// Resume a catalog run with the awaited protected transaction callback (ADR 0061).
#[napi(
    ts_args_type = "specJson: string, onNode: (payloadJson: string) => Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => Promise<string>, onEvent: (payloadJson: string) => void, onTransition: (proposalJson: string) => Promise<string>, isCancelled?: () => Promise<string>",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_resume_protected(
    spec_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    on_transition: StringCallback,
    is_cancelled: Option<StringCallback>,
) -> String {
    let mut callbacks = NapiCallbacks::new(on_node, on_condition, on_event, is_cancelled, None);
    callbacks.on_transition = Some(Arc::new(on_transition));
    protected_outcome(spec_json, callbacks, Entry::Resume).await
}

async fn protected_outcome(spec_json: String, callbacks: NapiCallbacks, entry: Entry) -> String {
    match ailu_runtime_bridge::run_protected(spec_json, Arc::new(callbacks), entry).await {
        Ok(outcome) => serde_json::json!({ "ok": true, "outcome": outcome }),
        Err(error) => serde_json::json!({ "ok": false, "error": error.to_wire() }),
    }
    .to_string()
}

/// Grant the approved tools carried in `spec_json.approvedTools`, write them into
/// the resumed state's `__approvedTools` channel, then resume. Same callbacks as
/// [`engine_run`].
#[napi(
    ts_args_type = "specJson: string, onNode: (payloadJson: string) => string | Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => boolean | string | Promise<boolean | string>, onEvent: (payloadJson: string) => void, isCancelled?: (payloadJson: string) => boolean | string | Promise<boolean | string>, onCheckpoint?: (checkpointJson: string) => string | Promise<string>",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_approve_and_resume(
    spec_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    is_cancelled: Option<StringCallback>,
    on_checkpoint: Option<StringCallback>,
) -> napi::Result<String> {
    let callbacks = Arc::new(NapiCallbacks::new(
        on_node,
        on_condition,
        on_event,
        is_cancelled,
        on_checkpoint,
    ));
    ailu_runtime_bridge::run(spec_json, callbacks, Entry::Approve)
        .await
        .map_err(to_napi)
}

/// Deliver an external signal to a suspended run, then resume it. `signalName` is the
/// signal a `waitForSignal` node is blocked on; `payloadJson` is its payload (injected
/// into the run's `__signals[signalName]` channel). The run advances PAST the waiting
/// node. `specJson.state` carries the serialized suspended `GraphState`; callbacks are
/// the same as [`engine_run`].
#[napi(
    ts_args_type = "specJson: string, signalName: string, payloadJson: string, onNode: (payloadJson: string) => string | Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => boolean | string | Promise<boolean | string>, onEvent: (payloadJson: string) => void, isCancelled?: (payloadJson: string) => boolean | string | Promise<boolean | string>, onCheckpoint?: (checkpointJson: string) => string | Promise<string>",
    ts_return_type = "Promise<string>"
)]
// The napi signature mirrors the JS call, positional: the signal, its payload, then the host's
// callbacks — eight with the checkpoint store (ADR 0049).
#[allow(clippy::too_many_arguments)]
pub async fn engine_signal(
    spec_json: String,
    signal_name: String,
    payload_json: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
    is_cancelled: Option<StringCallback>,
    on_checkpoint: Option<StringCallback>,
) -> napi::Result<String> {
    let payload: Value = serde_json::from_str(&payload_json).map_err(|error| {
        napi::Error::from_reason(format!("invalid signal payload JSON: {error}"))
    })?;
    let callbacks = Arc::new(NapiCallbacks::new(
        on_node,
        on_condition,
        on_event,
        is_cancelled,
        on_checkpoint,
    ));
    ailu_runtime_bridge::run(
        spec_json,
        callbacks,
        Entry::Signal {
            name: signal_name,
            payload,
        },
    )
    .await
    .map_err(to_napi)
}

/// Replay-as-evidence (ADR 0038): re-execute a run from `checkpointId`, re-feeding the
/// recorded LLM outputs + timestamps from `specJson.replayJournal` instead of re-sampling.
/// Returns the replayed run's `RunOutcome` JSON (a forked, read-only re-derivation). The
/// caller compares the replayed governance decisions to the attested chain (verify-replay).
#[napi(
    ts_args_type = "specJson: string, checkpointId: string, onNode: (payloadJson: string) => string | Promise<string | HostNodeInterrupt>, onCondition: (payloadJson: string) => boolean | string | Promise<boolean | string>, onEvent: (payloadJson: string) => void",
    ts_return_type = "Promise<string>"
)]
pub async fn engine_replay(
    spec_json: String,
    checkpoint_id: String,
    on_node: NodeCallback,
    on_condition: StringCallback,
    on_event: StringCallback,
) -> napi::Result<String> {
    // ADR 0044: a replay is a deterministic RE-DERIVATION of a run that already happened, so it
    // deliberately takes no cancellation seam — a live cancel flag must never change what a
    // replay reproduces, or verify-replay would stop being evidence.
    let callbacks = Arc::new(NapiCallbacks::new(
        on_node,
        on_condition,
        on_event,
        None,
        None,
    ));
    ailu_runtime_bridge::run(spec_json, callbacks, Entry::Replay { checkpoint_id })
        .await
        .map_err(to_napi)
}
