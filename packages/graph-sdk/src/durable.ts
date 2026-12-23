import type { GraphState } from "@ailu-ai/graph-core";

/**
 * Durable-timer / external-signal helpers for node handlers (ADR 0009). A node handler
 * returns one of these to make the run SUSPEND after applying its channel update:
 * - {@link sleepUntil} — a durable timer: the run waits until an external scheduler
 *   resumes it at `wakeAt` (the engine never sleeps — `wakeAt` is opaque data).
 * - {@link waitForSignal} — wait for a named external signal delivered via
 *   {@link import("./compiled-graph.js").CompiledGraph.signal}; optionally with a
 *   timeout `wakeAt` (signal-or-timeout).
 *
 * Both are reserved-key markers the Rust engine recognises across the napi seam; they
 * run on the Rust engine (the production runtime), not the TypeScript dev fallback.
 *
 * {@link recoveryNeedsReview} (ADR 0063) is not one of them: it applies no update, and the
 * node runs again on resume.
 */

/** Reserved handler-return key requesting a durable-timer suspension. */
export const SLEEP_UNTIL_KEY = "__sleepUntil";
/** Reserved handler-return key requesting a signal-wait suspension. */
export const WAIT_FOR_SIGNAL_KEY = "__waitForSignal";
/** Channel key carrying the suspend reason + scheduler hints on a suspended run. */
export const SUSPEND_META_KEY = "__suspend";
/** Channel key carrying delivered signal payloads, keyed by signal name. */
export const SIGNALS_KEY = "__signals";
/** The suspend reason of a run that {@link recoveryNeedsReview} stopped (ADR 0063). */
export const RECOVERY_NEEDS_REVIEW = "recovery_needs_review";

/** The external call a suspended run waits on a person to settle (ADR 0063). */
export type CallReference = {
  runId: string;
  nodeId: string;
  /** The run's state version when the node was entered: two passes of a loop differ. */
  occurrence: number;
  /** The number the host node gave the call: two calls of one execution differ. */
  callNumber: number;
  /** The `effectKey` the host node was given. The resumed node is given the same one. */
  effectKey: string;
};

/** Why a run is suspended, with any timer / signal scheduler hints. */
export type SuspendMeta = {
  /** `"human-gate" | "interrupt" | "timer" | "signal" | "recovery_needs_review"`. */
  reason: string;
  /** For a durable timer (or signal-or-timeout): when to resume. Opaque to the engine. */
  wakeAt?: string;
  /** For a signal wait: the signal name a `signal(...)` must deliver. */
  awaitingSignal?: string;
  /**
   * For `"recovery_needs_review"`: the calls to settle, one per uncertain node. A run that waits
   * on a subgraph carries the references of its child runs. The state saved when a run is
   * resumed, or cancelled before the node runs, still lists them.
   */
  calls?: CallReference[];
};

/**
 * Node-handler return: suspend as a **durable timer** until `wakeAt`, applying `update`
 * to the channels first. `wakeAt` is an opaque deadline (e.g. ISO-8601) — the engine
 * stores it and never reads a clock; the control-plane scheduler resumes the run then.
 * On resume the run advances past this node.
 */
export const sleepUntil = (
  wakeAt: string,
  update: Record<string, unknown> = {}
): Record<string, unknown> => ({ ...update, [SLEEP_UNTIL_KEY]: wakeAt });

/**
 * Node-handler return: suspend awaiting the external signal `name`, applying `update`
 * first. Deliver it with {@link import("./compiled-graph.js").CompiledGraph.signal};
 * the payload lands in `__signals[name]`. Pass `wakeAt` for a signal-OR-timeout (the
 * run also wakes at `wakeAt` if the signal never arrives).
 */
export const waitForSignal = (
  name: string,
  options: { wakeAt?: string; update?: Record<string, unknown> } = {}
): Record<string, unknown> => ({
  ...(options.update ?? {}),
  [WAIT_FOR_SIGNAL_KEY]: name,
  ...(options.wakeAt === undefined ? {} : { [SLEEP_UNTIL_KEY]: options.wakeAt })
});

declare const reviewBrand: unique symbol;

/**
 * An opaque record that fits existing handler types. Only the instance built by
 * {@link recoveryNeedsReview} can stop a run. Relayed JSON remains a channel update.
 */
export type RecoveryNeedsReview = Record<string, unknown> & { readonly [reviewBrand]: true };

// Only the SDK sees these members. Neither name can conflict with a user's typed channels.
export class ReviewRequest implements RecoveryNeedsReview {
  readonly [channel: string]: unknown;
  declare readonly [reviewBrand]: true;

  public constructor(public readonly callNumber: number) {}

  /** It is not channel data: inside an update or a tool result, it fails the node. */
  public toJSON(): never {
    throw new TypeError("recoveryNeedsReview() must be the whole return value of a host node");
  }
}

/**
 * Host-node return: stop the run, because the node does not know whether its call `callNumber`
 * took effect (ADR 0063). The node is not done: no update applies, no edge is followed and no
 * retry is spent. The run suspends with the reason `"recovery_needs_review"`, and
 * {@link readSuspendMeta} gives the call to settle.
 *
 * The engine never resumes on its own. Once a person has settled the call, resume the run: the
 * node runs again with the same channels and the same `effectKey`, so it finds what it recorded
 * under that key. `callNumber` is a whole number, zero or more, that the node picks to tell its
 * calls apart. A parallel branch cannot suspend a run: there, this fails the node.
 */
export const recoveryNeedsReview = ({ callNumber }: { callNumber: number }): RecoveryNeedsReview =>
  new ReviewRequest(callNumber);

/**
 * Read the suspend metadata off a (suspended) run state — the control-plane scheduler
 * uses `wakeAt` to know when to resume a timer and `awaitingSignal` to route a signal.
 * Returns `undefined` when the run does not wait on a timer, a signal or a call to settle. The
 * state saved when a run is resumed, or cancelled before the node runs, still names the calls:
 * read `state.status` to know whether the run is suspended.
 */
export const readSuspendMeta = (state: Pick<GraphState, "channels">): SuspendMeta | undefined => {
  const raw = (state.channels as Record<string, unknown>)[SUSPEND_META_KEY];
  if (raw !== null && typeof raw === "object" && typeof (raw as SuspendMeta).reason === "string") {
    return raw as SuspendMeta;
  }
  return undefined;
};

/** Read a delivered signal's payload from a run state's `__signals` channel. */
export const readSignal = (state: Pick<GraphState, "channels">, name: string): unknown => {
  const signals = (state.channels as Record<string, unknown>)[SIGNALS_KEY];
  return signals !== null && typeof signals === "object"
    ? (signals as Record<string, unknown>)[name]
    : undefined;
};
