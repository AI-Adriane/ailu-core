import {
  validateFanOutLimits,
  InvalidFanOutLimitsError,
  type FanOutLimits
} from "./fan-out-limits.js";
import { createRequire } from "node:module";

import type { GraphDefinition, GraphState, NodeId, RunId } from "@ailu-ai/graph-core";
import type { Checkpoint, RunEvent } from "@ailu-ai/graph-runtime";

import type { ModelTier } from "@ailu-ai/llm-gateway";
import { ApiKeyEnvNotAllowedError } from "@ailu-ai/model-core";

import type {
  EfficiencyMiddlewareSpec,
  FsPolicyRule,
  MemoryConfig,
  RustAgentConfig,
  RustMapAgentConfig,
  SkillConfig,
  SkillRecord
} from "./agent-node.js";
import type { RustComponentConfig } from "./components.js";
import type { ChannelValues, TypedGraphState } from "./typed.js";

import {
  ProtectedPersistenceUnavailableError,
  RunAuthorityLostError,
  TransitionAlreadyCommittedError,
  TransitionProtocolError,
  TransitionStorageError,
  type AuthorityLossReason,
  type NativeTransition,
  type PersistenceBinding,
  type TransitionReceipt,
  type TransitionResult
} from "./native-persistence.js";

/**
 * Optional bridge to the Rust engine's async run/resume/approve entry points
 * (`@ailu-ai/napi`). Mirrors {@link import("./rust-validator.js").tryRustValidate}:
 * when the native addon is present, graph **execution** can run on the Rust engine
 * (via `engine_run`/`engine_resume`/`engine_approve_and_resume`), with the SDK's TS
 * condition predicates and node/tool seams called back from Rust over a
 * ThreadsafeFunction. The Rust engine is the required production runtime; when the
 * addon is absent (development, tests, or an uncovered platform) this loader returns
 * `null` and {@link import("./compiled-graph.js").CompiledGraph} uses the in-process
 * TypeScript runtime instead.
 *
 * Boundary contract (napi 2.16, Phase F): the Rust seam now **awaits** the JS
 * callback's returned `Promise` — `call_async::<Promise<T>>(..).await?.await?` drives
 * a returned thenable to its resolved value. So `on_node` returns a `Promise<string>`
 * (channel-update / tool-result JSON) and `on_condition` returns a `Promise<string>`
 * (a boolean-ish string the Rust side reads with `parse_bool`). This is what lets the
 * SDK's genuinely-async TS node handlers and tool `execute` fns round-trip through
 * Rust without aborting the process. `on_event` stays fire-and-forget.
 */
export type EngineNodeCallback = (payloadJson: string) => Promise<string>;
export type EngineConditionCallback = (payloadJson: string) => Promise<string>;
export type EngineEventCallback = (payloadJson: string) => void;
/**
 * Cooperative cancellation (ADR 0044). Polled by the Rust run loop at every node BOUNDARY;
 * resolve `"true"` to stop the run cleanly with status `cancelled` after its last checkpoint.
 * Deliberately shaped like `on_condition` (awaited, value-returning) rather than `on_event`
 * (fire-and-forget) — only a seam that can ANSWER can stop a run.
 */
export type EngineCancelCallback = () => Promise<string>;
/**
 * The host's checkpoint store (ADR 0049 D1). Awaited by the Rust run loop at every checkpoint when
 * the spec sets `hostCheckpointer`: resolve once the checkpoint is kept, reject to stop the run.
 */
export type EngineCheckpointCallback = (checkpointJson: string) => Promise<string>;

type ProtectedEngineEntry = (
  specJson: string,
  onNode: EngineNodeCallback,
  onCondition: EngineConditionCallback,
  onEvent: EngineEventCallback,
  onTransition: (proposalJson: string) => Promise<string>,
  isCancelled?: EngineCancelCallback
) => Promise<string>;

type NativeEngine = {
  engineRunProtected?: ProtectedEngineEntry;
  engineResumeProtected?: ProtectedEngineEntry;
  engineRun(
    specJson: string,
    onNode: EngineNodeCallback,
    onCondition: EngineConditionCallback,
    onEvent: EngineEventCallback,
    isCancelled?: EngineCancelCallback,
    onCheckpoint?: EngineCheckpointCallback
  ): Promise<string>;
  engineResume(
    specJson: string,
    onNode: EngineNodeCallback,
    onCondition: EngineConditionCallback,
    onEvent: EngineEventCallback,
    isCancelled?: EngineCancelCallback,
    onCheckpoint?: EngineCheckpointCallback
  ): Promise<string>;
  engineApproveAndResume(
    specJson: string,
    onNode: EngineNodeCallback,
    onCondition: EngineConditionCallback,
    onEvent: EngineEventCallback,
    isCancelled?: EngineCancelCallback,
    onCheckpoint?: EngineCheckpointCallback
  ): Promise<string>;
  engineSignal(
    specJson: string,
    signalName: string,
    payloadJson: string,
    onNode: EngineNodeCallback,
    onCondition: EngineConditionCallback,
    onEvent: EngineEventCallback,
    isCancelled?: EngineCancelCallback,
    onCheckpoint?: EngineCheckpointCallback
  ): Promise<string>;
  /**
   * Replay-as-evidence (ADR 0038). OPTIONAL + feature-detected: an older prebuilt addon may lack
   * it, so it is deliberately NOT part of the {@link hasEngineFns} hard guard — its absence must
   * never drop ALL Rust execution to the TS fallback (it only disables replay).
   */
  engineReplay?(
    specJson: string,
    checkpointId: string,
    onNode: EngineNodeCallback,
    onCondition: EngineConditionCallback,
    onEvent: EngineEventCallback
  ): Promise<string>;
  /**
   * The static spec of a catalog graph, built by the engine (ADR 0045 D3.2). Feature-detected like
   * {@link engineReplay}: an addon older than 2.3.0 lacks it, which only the catalog path needs.
   */
  engineSpecFromCatalog?(inputJson: string): string;
  /** The approval decisions of a catalog run (ADR 0045 D3.1), feature-detected like the above. */
  engineCatalogApprovalPlan?(inputJson: string): string;
  engineCatalogApprovalsToCheck?(stateJson: string): string;
  engineCatalogResumeProblems?(inputJson: string): string;
  /** Run explanation and replay verification (ADR 0045 D3.4), feature-detected like the above. */
  engineExplainRun?(stateJson: string, eventsJson?: string | null): string;
  engineVerifyReplayDecisions?(attestedJson: string, replayedJson: string): string;
  /** The canonical form of a call (ADR 0051 D1), feature-detected like the above. */
  callKeyOf?(name: string, inputJson: string): string;
  callInputOf?(inputJson: string): string;
};

let cachedNative: NativeEngine | null | undefined;

const hasEngineFns = (mod: unknown): mod is NativeEngine =>
  typeof mod === "object" &&
  mod !== null &&
  typeof (mod as NativeEngine).engineRun === "function" &&
  typeof (mod as NativeEngine).engineResume === "function" &&
  typeof (mod as NativeEngine).engineApproveAndResume === "function" &&
  typeof (mod as NativeEngine).engineSignal === "function";

const loadNativeEngine = (): NativeEngine | null => {
  if (cachedNative !== undefined) {
    return cachedNative;
  }
  try {
    const requireFn = createRequire(import.meta.url);
    const mod: unknown = requireFn("@ailu-ai/napi");
    cachedNative = hasEngineFns(mod) ? mod : null;
  } catch {
    cachedNative = null;
  }
  return cachedNative;
};

/**
 * The engine's refusal of an agent's `apiKeyEnv` under `AILU_API_KEY_ENV_ALLOWLIST`: the bridge
 * reports it as text led by its code (`agent node 'x': AILU_API_KEY_ENV_NOT_ALLOWED: … apiKeyEnv
 * '<var>' …`).
 */
const API_KEY_ENV_REFUSAL = /AILU_API_KEY_ENV_NOT_ALLOWED: .*?apiKeyEnv '([^']+)'/;

/**
 * Rethrow an error from a native run as the SDK's typed error when it has one: an `apiKeyEnv`
 * refusal becomes {@link ApiKeyEnvNotAllowedError} (the engine's message, the original as
 * `cause`). Any other error is rethrown unchanged.
 */
export const rethrowEngineError = (error: unknown): never => {
  if (error instanceof Error) {
    if (error.message.includes("AILU_INVALID_FAN_OUT_LIMITS")) {
      throw new InvalidFanOutLimitsError(error.message);
    }
    const envVar = API_KEY_ENV_REFUSAL.exec(error.message)?.[1];
    if (envVar !== undefined) {
      throw new ApiKeyEnvNotAllowedError(envVar, { message: error.message, cause: error });
    }
  }
  throw error;
};

export function requireProtectedPersistence(): void {
  const native = loadNativeEngine();
  if (
    typeof native?.engineRunProtected !== "function" ||
    typeof native.engineResumeProtected !== "function"
  ) {
    throw new ProtectedPersistenceUnavailableError();
  }
}

/** True when the native addon exposes the async run bridge (execution can use Rust). */
export const rustEngineAvailable = (): boolean => loadNativeEngine() !== null;

/** What a catalog graph's spec is built from: the definition and the names of the host's bindings. */
export type CatalogSpecInput = {
  graph: GraphDefinition;
  subgraphs?: GraphDefinition[];
  /** The node ids the host binds a step to. */
  hostNodes?: string[];
  /** The tool names the host backs. */
  hostTools?: string[];
  providerKeys?: Record<string, string>;
  fsPolicy?: FsPolicyRule[];
  skills?: SkillRecord[];
};

/**
 * What the engine answers: the static spec (`graph`, `subgraphs`, `agents`, `componentNodes`,
 * `mapAgents`, `hostNodeIds`, `jsToolNames`, `providerKeys`, `fsPolicy`, `skills`) and the
 * warnings to print, or why it has none.
 */
export type CatalogSpecOutcome =
  | { spec: Record<string, unknown>; warnings: string[] }
  | {
      error: {
        kind: "hostNodeBinding" | "invalidCarrier" | "invalidDefinition";
        message: string;
        nodeId?: string;
        reason?: string;
      };
    };

/**
 * Have the engine read a catalog graph's carriers and build its spec (`spec_from_catalog`, ADR
 * 0045 D3.2) — the same spec for every SDK. Requires the native addon: call it after
 * {@link rustEngineAvailable}. Throws when the addon is older than 2.3.0.
 */
export const engineCatalogSpec = (input: CatalogSpecInput): CatalogSpecOutcome => {
  const native = loadNativeEngine();
  if (native?.engineSpecFromCatalog === undefined) {
    throw new Error(
      "the installed @ailu-ai/napi addon cannot read catalog graphs (engineSpecFromCatalog) — install it at the graph-sdk's version"
    );
  }
  return JSON.parse(native.engineSpecFromCatalog(JSON.stringify(input))) as CatalogSpecOutcome;
};

/** A request a governed catalog run files with its approval engine (ADR 0045 D3.1). */
export type ApprovalToFile = {
  producer?: string;
  changeRound?: number;
  supersedesApprovalId?: string;
  runId: string;
  nodeId: string;
  requestedBy: string;
  /**
   * `tool:<name>` or `gate:<node id>`; a gated tool call also names its `callKey` (ADR 0051 D1),
   * computed by the engine from the call's input.
   */
  subject: { description: string; callKey?: string };
};

/** What the host does with a catalog run's state before keeping it (ADR 0045 D3.1). */
export type ApprovalFilingPlan = {
  /** Set `__approvalIds` to `[]` first: the resumed run waits on something else. */
  clearApprovalIds: boolean;
  /** The requests to file, in order; their ids then go to `__approvalIds`. */
  requests: ApprovalToFile[];
  /**
   * Why the run waits on something no person can decide (ADR 0045 rev. 1, R6): nothing is filed,
   * and the host fails the run with this reason. Absent otherwise.
   */
  refusal?: string;
};

/** The native addon with the approval decisions, or a clear error for an older one. */
const approvalDecisions = (): Required<
  Pick<
    NativeEngine,
    "engineCatalogApprovalPlan" | "engineCatalogApprovalsToCheck" | "engineCatalogResumeProblems"
  >
> => {
  const native = loadNativeEngine();
  if (
    native?.engineCatalogApprovalPlan === undefined ||
    native.engineCatalogApprovalsToCheck === undefined ||
    native.engineCatalogResumeProblems === undefined
  ) {
    throw new Error(
      "the installed @ailu-ai/napi addon cannot decide catalog approvals (engineCatalogApprovalPlan) — install it at the graph-sdk's version"
    );
  }
  return {
    engineCatalogApprovalPlan: native.engineCatalogApprovalPlan,
    engineCatalogApprovalsToCheck: native.engineCatalogApprovalsToCheck,
    engineCatalogResumeProblems: native.engineCatalogResumeProblems
  };
};

/**
 * What a catalog run files with its approval engine, decided by the engine (`filing_plan`, ADR
 * 0045 D3.1). `previousState` is the state a resume started from.
 */
export const engineApprovalPlan = (input: {
  graph: GraphDefinition;
  subgraphs: GraphDefinition[];
  state: GraphState;
  previousState?: GraphState;
}): ApprovalFilingPlan =>
  JSON.parse(
    approvalDecisions().engineCatalogApprovalPlan(JSON.stringify(input))
  ) as ApprovalFilingPlan;

/** The stashed request ids a resume must read back from the approval engine (ADR 0045 D3.1). */
export const engineApprovalsToCheck = (state: GraphState): string[] =>
  JSON.parse(approvalDecisions().engineCatalogApprovalsToCheck(JSON.stringify(state))) as string[];

/**
 * Why a resume of a catalog run may not go on, decided by the engine (`resume_problems`, ADR 0045
 * D3.1): empty when it may. `approvals` holds the engine's record for each id
 * {@link engineApprovalsToCheck} named, `null` when it has none. Records include `runId`,
 * `nodeId`, `requestedBy`, the full filed `subject`, `status`, and `resolvedBy` when approved;
 * every current request must match a record, and missing provenance fails closed.
 */
export const engineResumeProblems = (input: {
  graph: GraphDefinition;
  subgraphs: GraphDefinition[];
  state: GraphState;
  approvedTools: ApprovedToolWire[];
  changeRequests?: ChangeRequestWire[];
  approvals: Record<string, unknown>;
}): string[] =>
  JSON.parse(approvalDecisions().engineCatalogResumeProblems(JSON.stringify(input))) as string[];

/** The native addon with the run-insight functions (ADR 0045 D3.4), or a clear error for an older one. */
const runInsight = (): Required<
  Pick<NativeEngine, "engineExplainRun" | "engineVerifyReplayDecisions">
> => {
  const native = loadNativeEngine();
  if (native?.engineExplainRun === undefined || native.engineVerifyReplayDecisions === undefined) {
    throw new Error(
      "the installed @ailu-ai/napi addon cannot explain runs (engineExplainRun) — install it at the graph-sdk's version"
    );
  }
  return {
    engineExplainRun: native.engineExplainRun,
    engineVerifyReplayDecisions: native.engineVerifyReplayDecisions
  };
};

/** The engine's account of a run (`explain_run`, ADR 0045 D3.4), as JSON. */
export const engineExplainRun = (state: unknown, events?: readonly unknown[]): unknown =>
  JSON.parse(
    runInsight().engineExplainRun(
      JSON.stringify(state),
      events === undefined ? undefined : JSON.stringify(events)
    )
  );

/** The engine's replay faithfulness check (`verify_replay_decisions`, ADR 0045 D3.4), as JSON. */
/** The native addon with the canonical form of a call (ADR 0051 D1), or a clear error. */
const canonicalCall = (): Required<Pick<NativeEngine, "callKeyOf" | "callInputOf">> => {
  const native = loadNativeEngine();
  if (native?.callKeyOf === undefined || native.callInputOf === undefined) {
    throw new Error(
      "the installed @ailu-ai/napi addon cannot compute call keys (callKeyOf) — install it at the graph-sdk's version"
    );
  }
  return { callKeyOf: native.callKeyOf, callInputOf: native.callInputOf };
};

/**
 * A call's identity (ADR 0051 D1): `<name>#` + hex(sha256(`callInputOf(inputJson)`)) — what the
 * engine files as `callKey` for a gated call, signs, and compares on replay. It takes the
 * arguments' JSON **text**: a parsed JavaScript value has already lost what tells `40` from `40.0`
 * and rounds an integer above 2^53. Given a filed `callInput`, it returns the filed `callKey`.
 * Computed by the engine, so it needs `@ailu-ai/napi`; throws when `inputJson` is not JSON.
 */
export const callKeyOf = (name: string, inputJson: string): string =>
  canonicalCall().callKeyOf(name, inputJson);

/**
 * The canonical text of a call's arguments (ADR 0051 D1): the exact bytes a call key hashes, so
 * a host checks a filed call with `sha256(callInput)`. Keys sorted by their UTF-8 bytes at every
 * depth, compact, numbers as the engine parsed them (`40.0` stays `40.0`). Needs `@ailu-ai/napi`;
 * throws when `inputJson` is not JSON.
 */
export const callInputOf = (inputJson: string): string => canonicalCall().callInputOf(inputJson);

export const engineVerifyReplayDecisions = (attested: unknown, replayed: unknown): unknown =>
  JSON.parse(
    runInsight().engineVerifyReplayDecisions(JSON.stringify(attested), JSON.stringify(replayed))
  );

/**
 * An async node-update producer for the Rust seam: given the (channels-only) typed
 * state, resolve to the channel update. The SDK adapts its async `NodeHandler` into
 * this directly — the Rust seam awaits the returned promise (Phase F), so a handler
 * that does real async work (I/O, an LLM call) round-trips faithfully.
 */
export type AsyncNodeFn<TState extends ChannelValues> = (
  state: TypedGraphState<TState>,
  context: HostNodeContext
) => Promise<Record<string, unknown>>;

/**
 * What the engine says about one execution of a host node, besides its channels (ADR 0045 D1).
 * `effectKey` is sha256 of (run id, node id, state version at the node's entry): the same for a
 * retry from the same checkpoint, so a step that writes to the outside world can do it at most
 * once. Absent only from a native addon older than 2.2.0.
 */
export type HostNodeContext = { nodeId: string; effectKey?: string };

/** An async tool `execute` for the Rust seam: input in, tool-result value out. */
export type AsyncToolFn = (input: unknown) => Promise<unknown>;

/**
 * What the SDK passes to {@link RustGraphRunner}: the things the Rust engine cannot
 * reconstruct itself — async node-update producers (for JS node ids), async tool
 * executes (for JS tool names), and condition predicates — plus the serializable
 * agent configs and the set of JS node ids.
 */
export type RustRunnerParts<TState extends ChannelValues> = {
  definition: GraphDefinition;
  fanOutLimits?: FanOutLimits;
  /**
   * Child graphs for `subgraph`-type nodes (Rust `EngineSpec.subgraphs`). Their node
   * handlers / conditions are flattened into {@link RustRunnerParts.nodeFns} /
   * {@link RustRunnerParts.conditions} (by global node id); these definitions tell the
   * Rust engine how to traverse each child. Empty for graphs with no subgraphs.
   */
  subgraphs: GraphDefinition[];
  /** Async node-update producers, keyed by node id (Rust `on_node`, `kind:"node"`). */
  nodeFns: Map<string, AsyncNodeFn<TState>>;
  /** Async tool executes, keyed by tool name (Rust `on_node`, `kind:"tool"`). */
  toolFns: Map<string, AsyncToolFn>;
  /** Named condition predicates, keyed by condition name (Rust `on_condition`). */
  conditions: Map<string, (state: TypedGraphState<TState>) => boolean>;
  /** Per-agent-node serializable config. */
  agents: Map<string, RustAgentConfig>;
  /**
   * Per-component-node serializable config (Phase C `componentNodes` carrier), keyed
   * by node id. The node runs a native Rust component handler; its id may *also* be in
   * {@link jsNodeIds} (its TS fallback handler) — Rust takes the component path.
   */
  components: Map<string, RustComponentConfig>;
  /** Per `mapAgents`-node dynamic-fan-out config (ADR 0027 phase 4b), keyed by node id. */
  mapAgents: Map<string, RustMapAgentConfig>;
  /** Node ids whose handler is a JS closure (action / custom / tool nodes). */
  jsNodeIds: Set<string>;
  /** Tool names that are backed by a JS `execute` (in {@link toolFns}). */
  jsToolNames: Set<string>;
  /**
   * Per-provider API keys injected by the control plane (ADR 0010), keyed by provider
   * slug (`openai`, `anthropic`, `mistral`, …). The Rust gateway resolves each agent's
   * provider key tenant-key-first, then process env. Omitted for runs that rely purely
   * on the host env (e.g. local dev, tests).
   */
  providerKeys?: Record<string, string>;
  /**
   * Per-path filesystem permission rules (ADR 0024 phase 2b), compiled into the run's
   * StaticPathPolicy and applied to every fs-enabled agent. Empty/omitted = fail-closed
   * read-only everywhere.
   */
  fsPolicy?: FsPolicyRule[];
  /**
   * The tenant's governed skills for this run (ADR 0049 B-3) → Rust `EngineSpec.skills`. The engine
   * builds a run-scoped, tenant-isolated skill store from these; each agent's SkillMiddleware selects
   * from it. Omitted/empty → the OSS shared in-memory store (no skills).
   */
  skills?: SkillRecord[];
  /**
   * A catalog graph's static spec, built by the engine ({@link engineCatalogSpec}, ADR 0045 D3.2).
   * When set, the runner sends it as is, instead of a spec assembled from the maps above.
   */
  catalogSpec?: Record<string, unknown>;
};

/** The `agents` map serialized for the wire (matches Rust `AgentSpec`, camelCase). */
type AgentSpecWire = {
  provider: string;
  model?: string;
  /** Capability tier; the Rust bridge resolves it via `ModelPolicy` when no `model`. */
  tier?: ModelTier;
  /** Custom OpenAI-compatible endpoint (→ Rust `baseUrl`) and the env var naming its key. */
  baseUrl?: string;
  apiKeyEnv?: string;
  system?: string;
  toolNames: string[];
  /** Each tool's description + input JSON Schema, as the LLM sees them (→ Rust `toolSpecs`). */
  toolSpecs?: Array<{ name: string; description?: string; inputSchema?: Record<string, unknown> }>;
  maxIterations?: number;
  suspendForApproval: boolean;
  approvalToolNames: string[];
  /** ADR 0046, 0048 — per gated tool, the conditions on its arguments (→ Rust `approvalWhen`). */
  approvalWhen?: Record<
    string,
    Array<{ argument: string; above: number } | { argument: string; in: readonly string[] }>
  >;
  /** ADR 0051 D4 — what one approval unlocks: the tool (default) or one call (→ Rust `approvalScope`). */
  approvalScope?: "tool" | "call";
  outputChannel: string;
  /** ADR 0014 token-efficiency knobs (camelCase → Rust AgentSpec `outputStyle`/`contextBudget`). */
  outputStyle?: "terse";
  contextBudget?: number;
  /** ADR 0022/0023 — durable channel the `writeTodos` list is persisted into (→ Rust `todosChannel`). */
  todosChannel?: string;
  /** ADR 0030 phase 9e — channel carrying the run's multimodal input blocks (→ Rust `inputBlocksChannel`). */
  inputBlocksChannel?: string;
  /** The only channels the agent is shown in its seed state (→ Rust `visibleChannels`). */
  visibleChannels?: string[];
  /** ailu-core#284 — web search by the model provider (→ Rust `webSearch`). */
  webSearch?: { maxUses: number; allowedDomains?: string[]; blockedDomains?: string[] };
  /** ADR 0026 phase 11 — governed long-term memory overlay (→ Rust `memory`). */
  memory?: MemoryConfig;
  /** ADR 0035 phase 12 — governed skills (progressive disclosure) overlay (→ Rust `skills`). */
  skills?: SkillConfig;
  /** ADR 0024 phase 2b — opt this agent into the governed virtual filesystem tools. */
  enableFs?: boolean;
  /** ADR 0025 phase 3d — the SDK-resolved efficiency middleware list (→ Rust `resolvedMiddleware`). */
  resolvedMiddleware?: EfficiencyMiddlewareSpec[];
};

/**
 * One native component node serialized for the wire (matches Rust `ComponentNodeSpec`,
 * camelCase): a component `kind` plus its `params` object. Such a node runs the Rust
 * `ailu_components` handler natively instead of the JS seam.
 */
type ComponentNodeSpecWire = {
  kind: string;
  params: Record<string, unknown>;
};

/** One `mapAgents` dynamic-fan-out node serialized for the wire (matches Rust `MapAgentSpec`). */
type MapAgentSpecWire = {
  overChannel: string;
  joinAt: string;
  agent: AgentSpecWire;
  suspendForApproval: boolean;
};

/**
 * One granted tool on the approve path, with the governance provenance the Rust
 * guard-rail validates (matches Rust `ApprovedTool`, camelCase): the principal who
 * *requested* the approval and the (distinct) principal who *resolved* it. The bridge
 * rejects the resume if `resolvedBy` is empty or equals `requestedBy` (no self-approval).
 */
export type ApprovedToolWire = {
  name: string;
  requestedBy: string;
  resolvedBy: string;
  /**
   * Content-scoped grant key (ADR 0024 phase 2c): `"<name>#<sha256(input)>"` for a
   * guarded fs write, pinning the grant to the exact call. When set, the engine writes
   * THIS key (not the bare name) into `__approvedTools`. Omitted for a name-only grant.
   */
  key?: string;
};

/**
 * A gated tool a reviewer sent back to its agent with a comment (ADR 0062), with the same
 * provenance as a grant. On resume the engine validates it (a resolver who is not the requester,
 * a comment of 1 to 2 000 characters, not granted in the same resume) and the agent's next gated
 * call of that tool gets the comment back, once, instead of a new gate.
 */
export type ChangeRequestWire = {
  name: string;
  requestedBy: string;
  resolvedBy: string;
  comment: string;
};

/** The `EngineSpec` shape the Rust bridge deserializes (camelCase). */
type EngineSpecWire = {
  graph: GraphDefinition;
  fanOutLimits?: FanOutLimits;
  /** Child graphs for `subgraph`-type nodes; the bridge registers their nodes too. */
  subgraphs: GraphDefinition[];
  /** Dynamic-message inbox to pre-queue (`send`): per node id, FIFO inputs. */
  inbox?: Record<string, unknown[]>;
  runId?: string;
  /**
   * Opt-in per-token streaming (ADR 0033 phase 13). When `true`, agent nodes drive the
   * gateway's streaming path and emit observational `token_delta` events; when absent —
   * the default — agents `complete()` and the run is byte-identical. The SDK sets it only
   * for a `messages`-mode stream, the one consumer that renders token-granular output.
   */
  streamTokens?: boolean;
  /**
   * ADR 0049 D1: the host keeps every checkpoint (the `onCheckpoint` callback), awaited before the
   * run goes on. Set by the runner only when a store was installed ({@link keepCheckpointsIn}).
   */
  hostCheckpointer?: boolean;
  initialData?: Record<string, unknown>;
  state?: GraphState;
  /**
   * Replay-as-evidence (ADR 0038): a recorded run journal (`{ decisions, clock }` JSON) re-fed
   * on the replay path so re-execution re-serves the original LLM outputs + timestamps instead
   * of re-sampling. Set only by the replay path.
   */
  replayJournal?: string;
  approvedTools?: ApprovedToolWire[];
  /** ADR 0062 — tools sent back for changes, on the resume path only. */
  changeRequests?: ChangeRequestWire[];
  approvalRecords?: Record<string, unknown>;
  agents: Record<string, AgentSpecWire>;
  /**
   * Per-node native component configuration, keyed by node id. The Phase C carrier:
   * such a node runs a Rust component handler (built at assemble time from `kind` +
   * `params`) and takes precedence over the JS seam even when its id also appears in
   * {@link EngineSpecWire.jsNodeIds}.
   */
  componentNodes: Record<string, ComponentNodeSpecWire>;
  /** Per-node `mapAgents` dynamic-fan-out config (ADR 0027 phase 4b), keyed by node id. */
  mapAgents: Record<string, MapAgentSpecWire>;
  jsNodeIds?: string[];
  /** ADR 0045 D1.1 — the engine's name for {@link jsNodeIds}; a catalog spec carries this one. */
  hostNodeIds?: string[];
  jsToolNames: string[];
  /**
   * Per-provider API keys (ADR 0010), keyed by provider slug. The Rust bridge resolves
   * each agent's key tenant-key-first then env; an empty map means env-only resolution.
   */
  providerKeys: Record<string, string>;
  /** Per-path filesystem permission rules (ADR 0024 phase 2b); empty = fail-closed read-only. */
  fsPolicy: FsPolicyRule[];
  /** The tenant's governed skills (ADR 0049 B-3) → Rust `EngineSpec.skills`; empty = OSS shared store. */
  skills: SkillRecord[];
};

/** The `RunOutcome` shape the Rust bridge serializes back. */
type RunOutcomeWire = {
  approvalRefusal?: string;
  state: GraphState;
  status: string;
  /**
   * Pending approvals when suspended. Every gated call carries `input` (its arguments, so a
   * reviewer sees what is approved), `callInput` (their canonical text, the bytes hashed) and
   * `callKey` (`<name>#<sha256(callInput)>`, the call's identity to sign and compare on replay —
   * ADR 0051 D1). When the grant is the call itself (a content-scoped guarded fs write, ADR 0024
   * phase 2c; a conditioned gate, ADR 0046) it also carries `approvalKey` (the grant to send back
   * on approve, equal to `callKey`).
   */
  pendingApprovals: {
    subject: string;
    reason: string;
    approvalKey?: string;
    input?: unknown;
    callInput?: string;
    callKey?: string;
  }[];
  /**
   * Replay-as-evidence (ADR 0038): the recorded LLM I/O + clock journal (`{ decisions, clock }`
   * JSON) when the run executed in record mode (`AILU_LLM_RECORD`); `undefined` otherwise. The
   * control plane persists it to re-feed a later replay.
   */
  replayJournal?: string;
  /**
   * Replay-as-evidence (ADR 0040): the run's ENTRY state (initial state, before the entry node
   * ran), surfaced only on a record-mode start; `undefined` otherwise. The control plane persists it
   * as the checkpoint a later verify-replay seeds `replayFrom` from, to re-derive the run from start.
   */
  entryState?: GraphState;
};

/** Payload the Rust `on_node` seam sends for a JS node handler or a JS tool. */
type NodePayload =
  | {
      kind: "node";
      nodeId: string;
      input: unknown;
      state: Record<string, unknown>;
      /** ADR 0045 D1.2 — sent by addons from 2.2.0. */
      effectKey?: string;
    }
  | { kind: "tool"; name: string; input: unknown };

/** Payload the Rust `on_condition` seam sends for a named predicate. */
type ConditionPayload = { name: string; state: Record<string, unknown> };

/**
 * Drives a graph on the Rust engine through the napi bridge. One instance per
 * {@link import("./compiled-graph.js").CompiledGraph}; safe to call repeatedly.
 *
 * The TS state the Rust seam hands back is **channels-only** (`{ kind, state }` where
 * `state` is the channel map). We reconstruct a {@link TypedGraphState} carrying those
 * channels so TS conditions and node fns see the same `state.channels` they would on
 * the TS engine — which is what preserves the SDK's typed-state semantics across the
 * boundary. The `GraphState` fields the seam doesn't carry are filled with inert
 * placeholders (SDK conditions and the SDK's own node logic read `state.channels`).
 */
type ProtectedRunResult =
  | { ok: true; outcome: RunOutcomeWire }
  | {
      ok: false;
      error: { message: string } & (
        | { kind: "authorityLost"; reason: AuthorityLossReason }
        | { kind: "alreadyCommitted"; receipt: TransitionReceipt }
        | { kind: "protocol" | "storage" | "engine" }
      );
    };

function protectedOutcome(reply: ProtectedRunResult): RunOutcomeWire {
  if (reply.ok) return reply.outcome;
  const { error } = reply;
  switch (error.kind) {
    case "authorityLost":
      throw new RunAuthorityLostError(error.reason, error.message);
    case "alreadyCommitted":
      throw new TransitionAlreadyCommittedError(error.receipt, error.message);
    case "storage":
      throw new TransitionStorageError(error.message);
    case "protocol":
      throw new TransitionProtocolError(error.message);
    case "engine":
      return rethrowEngineError(new Error(error.message));
  }
}

export class RustGraphRunner<TState extends ChannelValues> {
  private readonly native: NativeEngine;
  private readonly parts: RustRunnerParts<TState>;
  private readonly eventSubscribers = new Set<(event: RunEvent) => void>();
  /** The last run's recorded journal (ADR 0038, record mode); `undefined` outside record mode. */
  private lastReplayJournal: string | undefined;
  /** The last record-mode run's ENTRY state (ADR 0040); `undefined` outside record mode. */
  private lastEntryState: GraphState | undefined;
  /** The last run's pending approvals (the requested subjects when it suspended on a gate). */
  private lastPendingApprovals: RunOutcomeWire["pendingApprovals"] = [];

  /** Construct only after {@link rustEngineAvailable} returned true. */
  public constructor(native: NativeEngine, parts: RustRunnerParts<TState>) {
    this.native = native;
    this.parts = { ...parts, fanOutLimits: validateFanOutLimits(parts.fanOutLimits) };
  }

  /** The recorded LLM I/O + clock journal from the last run, when it ran in record mode
   * (`AILU_LLM_RECORD`) — the control plane persists it to re-feed a replay (ADR 0038). */
  public recordedJournal(): string | undefined {
    return this.lastReplayJournal;
  }

  /** The ENTRY state of the last record-mode run (ADR 0040) — the control plane persists it as the
   * checkpoint a later verify-replay seeds `replay` from. `undefined` outside record mode. */
  public recordedEntryState(): GraphState | undefined {
    return this.lastEntryState;
  }

  /** The pending approvals (requested subjects) from the last run, when it suspended on a gate.
   * On a replay this is what the deterministic re-execution requested — the faithfulness signal. */
  public pendingApprovals(): RunOutcomeWire["pendingApprovals"] {
    return this.lastPendingApprovals;
  }

  /** Whether the installed native addon supports replay (`engineReplay`) — feature-detected. */
  public canReplay(): boolean {
    return typeof this.native.engineReplay === "function";
  }

  /** Subscribe to forwarded run-lifecycle events. Returns an unsubscribe fn. */
  public subscribe(handler: (event: RunEvent) => void): () => void {
    this.eventSubscribers.add(handler);
    return () => {
      this.eventSubscribers.delete(handler);
    };
  }

  /** Lift the channel map the Rust seam sends into a typed (channels-only) state. */
  private liftState(channels: Record<string, unknown>): TypedGraphState<TState> {
    return {
      runId: "" as RunId,
      graphId: this.parts.definition.id,
      currentNodeId: "" as NodeId,
      status: "running",
      channels: channels as TState,
      version: 0,
      createdAt: "",
      updatedAt: ""
    };
  }

  /**
   * The `on_node` seam: dispatch to an async node fn or tool execute and resolve to
   * its JSON. The Rust side awaits this promise (Phase F), so a handler doing real
   * async work round-trips faithfully. A missing fn resolves to `"{}"` (an empty
   * update) rather than rejecting, matching the Rust side's tolerant `parse_update`.
   */
  private readonly onNode: EngineNodeCallback = async (payloadJson) => {
    const payload = JSON.parse(payloadJson) as NodePayload;
    if (payload.kind === "node") {
      const fn = this.parts.nodeFns.get(payload.nodeId);
      if (fn === undefined) {
        return "{}";
      }
      return JSON.stringify(
        await fn(this.liftState(payload.state), {
          nodeId: payload.nodeId,
          effectKey: payload.effectKey
        })
      );
    }
    const tool = this.parts.toolFns.get(payload.name);
    if (tool === undefined) {
      return "{}";
    }
    return JSON.stringify(await tool(payload.input));
  };

  /**
   * The `on_condition` seam: evaluate a named TS predicate against the channels and
   * resolve to its boolean-ish string (`"true"`/`"false"`). The predicate is
   * synchronous (the SDK's {@link TypedCondition} contract), but the Rust side awaits
   * a `Promise<string>`, so we return one. A missing predicate resolves to `"false"`.
   */
  private readonly onCondition: EngineConditionCallback = async (payloadJson) => {
    const payload = JSON.parse(payloadJson) as ConditionPayload;
    const predicate = this.parts.conditions.get(payload.name);
    const value = predicate === undefined ? false : predicate(this.liftState(payload.state));
    return value ? "true" : "false";
  };

  /** The `on_event` seam: forward each run-lifecycle event to subscribers. */
  private readonly onEvent: EngineEventCallback = (payloadJson) => {
    const event = JSON.parse(payloadJson) as RunEvent;
    for (const subscriber of this.eventSubscribers) {
      subscriber(event);
    }
  };

  private readonly onProtectedEvent: EngineEventCallback = (payloadJson) => {
    const event = JSON.parse(payloadJson) as RunEvent;
    for (const subscriber of this.eventSubscribers) {
      try {
        // Observers run after the commit. Their failures cannot change its result.
        void Promise.resolve(subscriber(event)).catch(() => undefined);
      } catch {
        // A synchronous observer failure is equally independent of the run.
      }
    }
  };

  /**
   * Cooperative cancellation (ADR 0044). Installed by {@link cancelWhen}; `undefined` until
   * then, which is what keeps the napi call shape (and therefore engine behaviour) unchanged
   * for every caller that never asks to cancel.
   */
  private cancelCheck?: () => boolean;

  /**
   * Ask the Rust run loop to stop at the next node boundary whenever `check()` returns true.
   * Polled (never pre-emptive): a node already executing always runs to completion and
   * checkpoints, so cancelling can never tear a run's state.
   */
  public cancelWhen(check: () => boolean): void {
    this.cancelCheck = check;
  }

  /** The `is_cancelled` seam: answer the engine's boundary poll. */
  private readonly onCancelled: EngineCancelCallback = async () =>
    this.cancelCheck?.() === true ? "true" : "false";

  /**
   * The napi argument — `undefined` unless a check was installed, so the optional parameter is
   * simply absent on the call and an older addon sees the exact 4-argument shape it expects.
   */
  private get cancelArg(): EngineCancelCallback | undefined {
    return this.cancelCheck === undefined ? undefined : this.onCancelled;
  }

  /**
   * The host's checkpoint store (ADR 0049 D1). Installed by {@link keepCheckpointsIn};
   * `undefined` until then, which keeps the napi call shape and the spec unchanged.
   */
  private checkpointSave?: (checkpoint: Checkpoint) => Promise<void>;

  /**
   * Hand every checkpoint the run writes to `save` — node completion, state mutation,
   * suspension, cancellation, failure — awaited before the run goes on. A rejected `save` stops
   * the run.
   */
  public keepCheckpointsIn(save: (checkpoint: Checkpoint) => Promise<void>): void {
    this.checkpointSave = save;
  }

  /** The `on_checkpoint` seam: keep one checkpoint, then let the engine go on. */
  private readonly onCheckpoint: EngineCheckpointCallback = async (checkpointJson) => {
    await this.checkpointSave?.(JSON.parse(checkpointJson) as Checkpoint);
    return "kept";
  };

  /** The napi argument — `undefined` unless a store was installed. */
  private get checkpointArg(): EngineCheckpointCallback | undefined {
    return this.checkpointSave === undefined ? undefined : this.onCheckpoint;
  }

  /** The spec flag that asks the engine for checkpoints — absent unless a store was installed. */
  private get checkpointSpec(): Pick<EngineSpecWire, "hostCheckpointer"> {
    return this.checkpointSave === undefined ? {} : { hostCheckpointer: true };
  }

  private agentWire(config: RustAgentConfig): AgentSpecWire {
    return {
      provider: config.provider,
      model: config.model,
      tier: config.tier,
      baseUrl: config.baseURL,
      apiKeyEnv: config.apiKeyEnv,
      system: config.system,
      toolNames: config.toolNames,
      toolSpecs: config.toolSpecs?.map((tool) => ({
        name: tool.name,
        description: tool.description,
        inputSchema: tool.jsonSchema
      })),
      maxIterations: config.maxIterations,
      suspendForApproval: config.suspendForApproval,
      approvalToolNames: config.approvalToolNames,
      approvalWhen: config.approvalWhen,
      approvalScope: config.approvalScope,
      outputChannel: config.outputChannel,
      outputStyle: config.outputStyle,
      contextBudget: config.contextBudget,
      todosChannel: config.todosChannel,
      inputBlocksChannel: config.inputBlocksChannel,
      visibleChannels: config.visibleChannels,
      webSearch: config.webSearch,
      memory: config.memory,
      skills: config.skills,
      enableFs: config.enableFs,
      resolvedMiddleware: config.resolvedMiddleware
    };
  }

  private buildAgentsWire(): Record<string, AgentSpecWire> {
    const out: Record<string, AgentSpecWire> = {};
    for (const [nodeId, config] of this.parts.agents) {
      out[nodeId] = this.agentWire(config);
    }
    return out;
  }

  private buildMapAgentsWire(): Record<string, MapAgentSpecWire> {
    const out: Record<string, MapAgentSpecWire> = {};
    for (const [nodeId, config] of this.parts.mapAgents) {
      out[nodeId] = {
        overChannel: config.overChannel,
        joinAt: config.joinAt,
        agent: this.agentWire(config.agent),
        suspendForApproval: config.suspendForApproval
      };
    }
    return out;
  }

  private buildComponentsWire(): Record<string, ComponentNodeSpecWire> {
    const out: Record<string, ComponentNodeSpecWire> = {};
    for (const [nodeId, config] of this.parts.components) {
      out[nodeId] = { kind: config.kind, params: config.params };
    }
    return out;
  }

  private approvalRefusal?: string;

  public protectedApprovalRefusal(): string | undefined {
    return this.approvalRefusal;
  }

  private outcomeToState(outcome: RunOutcomeWire | string): TypedGraphState<TState> {
    if (typeof outcome === "string") outcome = JSON.parse(outcome) as RunOutcomeWire;
    this.approvalRefusal = outcome.approvalRefusal;
    // ADR 0038: capture a record-mode run's journal so callers can persist it (`recordedJournal`).
    this.lastReplayJournal = outcome.replayJournal;
    // ADR 0040: capture the entry state (record mode) + the run's pending approvals (the requested
    // subjects when it suspended on a gate) — both are inputs/outputs the verify-replay flow reads.
    this.lastEntryState = outcome.entryState;
    this.lastPendingApprovals = outcome.pendingApprovals ?? [];
    // The wire state is already a valid camelCase GraphState; channels are the typed
    // shape declared by the builder, so this cast is exact (no field reshaping).
    return outcome.state as unknown as TypedGraphState<TState>;
  }

  private baseSpec(): Pick<
    EngineSpecWire,
    | "graph"
    | "fanOutLimits"
    | "subgraphs"
    | "agents"
    | "componentNodes"
    | "mapAgents"
    | "jsNodeIds"
    | "hostNodeIds"
    | "jsToolNames"
    | "providerKeys"
    | "fsPolicy"
    | "skills"
  > {
    if (this.parts.catalogSpec !== undefined) {
      // The engine built this spec itself, from the catalog graph's carriers (ADR 0045 D3.2).
      return {
        ...this.parts.catalogSpec,
        fanOutLimits: this.parts.fanOutLimits
      } as unknown as EngineSpecWire;
    }
    return {
      graph: this.parts.definition,
      fanOutLimits: this.parts.fanOutLimits,
      subgraphs: this.parts.subgraphs,
      agents: this.buildAgentsWire(),
      componentNodes: this.buildComponentsWire(),
      mapAgents: this.buildMapAgentsWire(),
      jsNodeIds: [...this.parts.jsNodeIds],
      jsToolNames: [...this.parts.jsToolNames],
      providerKeys: this.parts.providerKeys ?? {},
      fsPolicy: this.parts.fsPolicy ?? [],
      skills: this.parts.skills ?? []
    };
  }

  private async invokeProtected(
    entry: "start" | "resume",
    spec: EngineSpecWire,
    binding: PersistenceBinding,
    approvalRecords?: Record<string, unknown>
  ): Promise<TypedGraphState<TState>> {
    const nativeEntry =
      entry === "start" ? this.native.engineRunProtected : this.native.engineResumeProtected;
    if (typeof nativeEntry !== "function") throw new ProtectedPersistenceUnavailableError();
    const response = await nativeEntry(
      JSON.stringify({ ...spec, persistence: { ...binding.spec, approvalRecords } }),
      this.onNode,
      this.onCondition,
      this.onProtectedEvent,
      async (proposal) => {
        let decision: TransitionResult;
        try {
          decision = await binding.commit(JSON.parse(proposal) as NativeTransition);
        } catch (error) {
          if (error instanceof TransitionProtocolError) {
            return JSON.stringify({ kind: "protocolError", message: error.message });
          }
          throw error;
        }
        try {
          return JSON.stringify(decision) ?? "null";
        } catch {
          return JSON.stringify({ kind: "protocolError", message: "Transition result is not JSON." });
        }
      },
      this.cancelArg
    );
    return this.outcomeToState(protectedOutcome(JSON.parse(response) as ProtectedRunResult));
  }

  /** Start a fresh run on the Rust engine. `streamTokens` opts into per-token streaming (ADR 0033). */
  public async run(
    runId: RunId,
    initialData: Record<string, unknown>,
    inbox: Record<string, unknown[]> = {},
    streamTokens = false,
    persistence?: PersistenceBinding
  ): Promise<TypedGraphState<TState>> {
    const spec: EngineSpecWire = {
      ...this.baseSpec(),
      ...this.checkpointSpec,
      runId,
      initialData,
      inbox,
      streamTokens
    };
    if (persistence !== undefined) return this.invokeProtected("start", spec, persistence);
    const outcomeJson = await this.native
      .engineRun(
        JSON.stringify(spec),
        this.onNode,
        this.onCondition,
        this.onEvent,
        this.cancelArg,
        this.checkpointArg
      )
      .catch(rethrowEngineError);
    return this.outcomeToState(outcomeJson);
  }

  /**
   * Resume a suspended run from its serialized state. Optionally carries the
   * human-granted `approvedTools` WITH their `{ name, requestedBy, resolvedBy }`
   * provenance (the production catalog resume path): the Rust bridge re-validates the
   * no-self-approval invariant per tool on `Entry::Resume` and writes only the
   * validated names into `__approvedTools` — so a self-approved (or unresolved) tool
   * aborts the resume here too, not just on the approve path. Omitted (or empty) for
   * an ordinary resume past a non-approval gate, which unlocks no tools.
   */
  public async resume(
    state: GraphState,
    approvedTools: ApprovedToolWire[] = [],
    persistence?: PersistenceBinding,
    approvalRecords?: Record<string, unknown>,
    changeRequests: ChangeRequestWire[] = []
  ): Promise<TypedGraphState<TState>> {
    const spec: EngineSpecWire = {
      ...this.baseSpec(),
      ...this.checkpointSpec,
      state,
      approvedTools,
      changeRequests,
      ...(persistence === undefined ? { approvalRecords } : {})
    };
    if (persistence !== undefined)
      return this.invokeProtected("resume", spec, persistence, approvalRecords);
    const outcomeJson = await this.native
      .engineResume(
        JSON.stringify(spec),
        this.onNode,
        this.onCondition,
        this.onEvent,
        this.cancelArg,
        this.checkpointArg
      )
      .catch(rethrowEngineError);
    return this.outcomeToState(outcomeJson);
  }

  /**
   * Grant the approved tools (each carrying its `{ name, requestedBy, resolvedBy }`
   * provenance), then resume. The Rust bridge re-validates the no-self-approval
   * invariant per tool and writes only the validated names into `__approvedTools`
   * before resuming — a self-approved (or unresolved) tool aborts the resume.
   */
  public async approveAndResume(
    state: GraphState,
    approvedTools: ApprovedToolWire[]
  ): Promise<TypedGraphState<TState>> {
    const spec: EngineSpecWire = { ...this.baseSpec(), ...this.checkpointSpec, state, approvedTools };
    const outcomeJson = await this.native.engineApproveAndResume(
      JSON.stringify(spec),
      this.onNode,
      this.onCondition,
      this.onEvent,
      this.cancelArg,
      this.checkpointArg
    ).catch(rethrowEngineError);
    return this.outcomeToState(outcomeJson);
  }

  /**
   * Deliver an external signal to a suspended run, then resume it. The Rust engine
   * injects `payload` into `__signals[name]` and advances past the node that awaited
   * the signal (a `waitForSignal` suspension is one-shot).
   */
  public async signal(
    state: GraphState,
    name: string,
    payload: unknown
  ): Promise<TypedGraphState<TState>> {
    const spec: EngineSpecWire = { ...this.baseSpec(), ...this.checkpointSpec, state };
    const outcomeJson = await this.native.engineSignal(
      JSON.stringify(spec),
      name,
      JSON.stringify(payload ?? null),
      this.onNode,
      this.onCondition,
      this.onEvent,
      this.cancelArg,
      this.checkpointArg
    ).catch(rethrowEngineError);
    return this.outcomeToState(outcomeJson);
  }

  /**
   * Replay-as-evidence (ADR 0038): re-execute the run from `checkpointId`, re-feeding the recorded
   * `replayJournal` (`{ decisions, clock }` JSON from a record-mode run's {@link recordedJournal})
   * so the re-derivation is deterministic — the same LLM outputs + timestamps, not a re-sample. A
   * forked, read-only run that never opens approval gates. Requires the native addon to expose
   * `engineReplay` (a newer prebuilt); guard with {@link canReplay} first.
   */
  public async replay(
    state: GraphState,
    checkpointId: string,
    replayJournal: string
  ): Promise<TypedGraphState<TState>> {
    if (this.native.engineReplay === undefined) {
      throw new Error(
        "the installed @ailu-ai/napi addon has no replay support (engineReplay) — rebuild/upgrade it"
      );
    }
    const spec: EngineSpecWire = { ...this.baseSpec(), state, replayJournal };
    const outcomeJson = await this.native.engineReplay(
      JSON.stringify(spec),
      checkpointId,
      this.onNode,
      this.onCondition,
      this.onEvent
    ).catch(rethrowEngineError);
    return this.outcomeToState(outcomeJson);
  }
}

/** Build a {@link RustGraphRunner} if the native engine is present, else `null`. */
export const tryCreateRustRunner = <TState extends ChannelValues>(
  parts: RustRunnerParts<TState>
): RustGraphRunner<TState> | null => {
  const native = loadNativeEngine();
  return native === null ? null : new RustGraphRunner<TState>(native, parts);
};
