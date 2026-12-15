import type { NodeId, RunId } from "@ailu-ai/graph-core";
import type { ArtifactRef } from "@ailu-ai/artifact-store";

import { ApprovalChangesUnsupportedError } from "./errors.js";
import type { ApprovalId, ApprovalRequest } from "./types.js";

export type RequestApprovalParams = {
  runId: RunId;
  nodeId: NodeId;
  requestedBy: string;
  producer?: NodeId;
  supersedesApprovalId?: ApprovalId;
  changeRound?: number;
  subject: ArtifactRef | { description: string };
  /**
   * Tenant the approval belongs to (ADR 0036 #4). Optional + back-compat: the engine itself is
   * tenant-agnostic and omits it; the CONTROL PLANE supplies it so an approval can be tenant-scoped
   * at the persistence layer (and so off-run gates — e.g. A2A outbound delegation — carry a tenant
   * even without a real run row). When set, an impl SHOULD persist + filter on it.
   */
  tenantId?: string;
};

export interface ApprovalEngine {
  /**
   * Assign an opaque ID distinct from the parent. For revisions, store `supersedesApprovalId`
   * and `changeRound` and return the same successor on retries, even after resolution (ADR 0062).
   */
  request(params: RequestApprovalParams): Promise<ApprovalRequest>;
  approve(id: ApprovalId, resolvedBy: string): Promise<ApprovalRequest>;
  reject(id: ApprovalId, resolvedBy: string, reason: string): Promise<ApprovalRequest>;
  /**
   * Optional for 2.11 adapters. Use the SDK requestChanges helper for a typed refusal.
   * ADR 0062 — return a human gate proposal to its producer, resolved as
   * `changes_requested`, by another principal than the requester, with a non-blank comment.
   */
  requestChanges?(id: ApprovalId, resolvedBy: string, comment: string): Promise<ApprovalRequest>;
  getPending(runId?: RunId): Promise<ApprovalRequest[]>;
  getById(id: ApprovalId): Promise<ApprovalRequest | undefined>;
}

/** Request a revision through an approval adapter that may predate ADR 0062. */
export async function requestChanges(
  engine: ApprovalEngine,
  id: ApprovalId,
  resolvedBy: string,
  comment: string
): Promise<ApprovalRequest> {
  if (typeof engine.requestChanges !== "function") {
    throw new ApprovalChangesUnsupportedError();
  }
  return engine.requestChanges(id, resolvedBy, comment);
}
