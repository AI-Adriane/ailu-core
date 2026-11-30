import type { NodeId, RunId } from "@ailu-ai/graph-core";
import type { ArtifactRef } from "@ailu-ai/artifact-store";

export type ApprovalId = string & { readonly __brand: "ApprovalId" };

/** `changes_requested` (ADR 0061): sent back to the agent with a comment; resolved, nothing ran. */
export const APPROVAL_STATUSES = ["pending", "approved", "rejected", "changes_requested"] as const;
export type ApprovalStatus = (typeof APPROVAL_STATUSES)[number];

export type ApprovalRequest = {
  id: ApprovalId;
  runId: RunId;
  nodeId: NodeId;
  requestedBy: string;
  subject: ArtifactRef | { description: string };
  status: ApprovalStatus;
  resolvedBy?: string;
  resolvedAt?: Date;
  rejectionReason?: string;
  /** What the reviewer asked to change; set only when `status` is `changes_requested`. */
  changeRequest?: string;
  createdAt: Date;
  /** Tenant scope (ADR 0036 #4) — set by the control plane; the engine is tenant-agnostic. */
  tenantId?: string;
};

export type ApprovalDecision = { approved: true } | { approved: false; reason: string };
