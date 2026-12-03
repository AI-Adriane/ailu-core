import type { ApprovalId, RequestApprovalParams } from "@ailu-ai/approval-engine";
import type { RunId } from "@ailu-ai/graph-core";
import type { Checkpoint, RunEvent } from "@ailu-ai/graph-runtime";
import { z } from "zod";

import { AiluSdkError } from "./errors.js";

export interface RunFence {
  readonly rootRunId: RunId;
  readonly epoch: number;
}

export interface TransitionCursor {
  readonly rootControlRevision: string;
  readonly targetRevision: string | null;
}

export interface NativeTransition {
  readonly fence: RunFence;
  readonly targetRunId: RunId;
  readonly expectedRevision: TransitionCursor;
  readonly transitionId: string;
  readonly checkpoint: Checkpoint;
  readonly events: readonly RunEvent[];
  readonly gates: readonly {
    readonly id: ApprovalId;
    readonly request: RequestApprovalParams;
  }[];
}

export type TransitionReceipt = {
  readonly cursor: TransitionCursor;
  readonly checkpoint: Checkpoint;
};

export type TransitionResult =
  | ({ readonly kind: "committed" | "alreadyCommitted" } & TransitionReceipt)
  | { readonly kind: "superseded"; readonly reason: AuthorityLossReason };

export interface FencedCheckpointer {
  commitTransition(change: NativeTransition): Promise<TransitionResult>;
}

export interface NativePersistence {
  readonly fence: RunFence;
  readonly rootCursor: TransitionCursor;
  readonly childCursors: Readonly<Record<string, TransitionCursor>>;
  readonly checkpoints: "perNode" | "entryAndOutcome";
  readonly store: FencedCheckpointer;
}

export type AuthorityLossReason = "epoch" | "deadline" | "revision" | "status";

export class RunAuthorityLostError extends AiluSdkError {
  public constructor(
    public readonly reason: AuthorityLossReason,
    message: string
  ) {
    super(message, { code: "AILU_RUN_AUTHORITY_LOST" });
    this.name = "RunAuthorityLostError";
  }
}

export class TransitionAlreadyCommittedError extends AiluSdkError {
  declare public readonly receipt: TransitionReceipt;

  public constructor(receipt: TransitionReceipt, message: string) {
    super(message, { code: "AILU_TRANSITION_ALREADY_COMMITTED" });
    this.name = "TransitionAlreadyCommittedError";
    Object.defineProperty(this, "receipt", { value: receipt, enumerable: false });
  }
}

export class TransitionProtocolError extends AiluSdkError {
  public constructor(message: string) {
    super(message, { code: "AILU_TRANSITION_PROTOCOL" });
    this.name = "TransitionProtocolError";
  }
}

export class TransitionStorageError extends AiluSdkError {
  public constructor(message: string) {
    super(message, { code: "AILU_TRANSITION_STORAGE" });
    this.name = "TransitionStorageError";
  }
}

export class ProtectedPersistenceUnavailableError extends AiluSdkError {
  public constructor() {
    super("The installed @ailu-ai/napi addon does not support protected persistence.", {
      code: "AILU_PROTECTED_PERSISTENCE_UNAVAILABLE"
    });
    this.name = "ProtectedPersistenceUnavailableError";
  }
}

const revision = z.string();
const cursor = z.strictObject({
  rootControlRevision: revision,
  targetRevision: revision.nullable()
});
const persistenceSpec = z.strictObject({
  fence: z.strictObject({ rootRunId: z.string().min(1), epoch: z.int().nonnegative() }),
  rootCursor: cursor,
  childCursors: z.record(z.string().min(1), cursor),
  checkpoints: z.enum(["perNode", "entryAndOutcome"])
});

export type PersistenceBinding = {
  readonly spec: Omit<NativePersistence, "store">;
  readonly commit: FencedCheckpointer["commitTransition"];
};

export function capturePersistence(
  persistence: NativePersistence | undefined,
  checkpointer: unknown,
  runId: RunId | undefined
): PersistenceBinding | undefined {
  if (persistence === undefined) return undefined;
  if (checkpointer !== undefined) {
    throw new TransitionProtocolError("persistence and checkpointer are mutually exclusive.");
  }
  if (typeof persistence !== "object" || persistence === null) {
    throw new TransitionProtocolError("Invalid protected persistence options.");
  }
  const { fence, rootCursor, childCursors, checkpoints, store } = persistence;
  const parsed = persistenceSpec.safeParse({ fence, rootCursor, childCursors, checkpoints });
  const commit = store?.commitTransition;
  if (!parsed.success || typeof commit !== "function") {
    throw new TransitionProtocolError("Invalid protected persistence options.");
  }
  const spec = parsed.data;
  const root = spec.fence.rootRunId as RunId;
  if (runId !== undefined && runId !== root) {
    throw new TransitionProtocolError("Protected persistence fence does not match the run ID.");
  }
  if (
    Object.hasOwn(spec.childCursors, root) ||
    Object.values(spec.childCursors).some(
      (child) => child.rootControlRevision !== spec.rootCursor.rootControlRevision
    )
  ) {
    throw new TransitionProtocolError("Invalid protected child cursors.");
  }
  // Zod returns a copy. Bind the method once so later caller mutations cannot change the store.
  return {
    spec: { ...spec, fence: { ...spec.fence, rootRunId: root } },
    commit: commit.bind(store)
  };
}
