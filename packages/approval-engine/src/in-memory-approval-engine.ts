import type { RunId } from "@ailu-ai/graph-core";

import type { ApprovalEngine, RequestApprovalParams } from "./interfaces.js";
import type { ApprovalId, ApprovalRequest } from "./types.js";
import {
  ApprovalAlreadyResolvedError,
  ApprovalInvalidChangeRequestError,
  ApprovalNotFoundError,
  ApprovalSelfApprovalError
} from "./errors.js";

/** The longest comment a change request may carry (ADR 0062); the resume enforces it too. */
export const MAX_CHANGE_REQUEST_CHARS = 2000;

const createApprovalId = (): ApprovalId =>
  `approval-${Date.now()}-${Math.random().toString(36).slice(2, 8)}` as ApprovalId;

export class InMemoryApprovalEngine implements ApprovalEngine {
  private readonly approvals = new Map<ApprovalId, ApprovalRequest>();

  public async request(params: RequestApprovalParams): Promise<ApprovalRequest> {
    const id =
      params.supersedesApprovalId === undefined
        ? createApprovalId()
        : (`${params.supersedesApprovalId}:revision` as ApprovalId);
    const existing = this.approvals.get(id);
    if (existing) return existing;
    const approval: ApprovalRequest = {
      id,
      changeRound: params.changeRound ?? 0,
      supersedesApprovalId: params.supersedesApprovalId,
      producer: params.producer,
      runId: params.runId,
      nodeId: params.nodeId,
      requestedBy: params.requestedBy,
      subject: params.subject,
      status: "pending",
      createdAt: new Date(),
      tenantId: params.tenantId
    };

    this.approvals.set(approval.id, approval);
    return approval;
  }

  public async approve(id: ApprovalId, resolvedBy: string): Promise<ApprovalRequest> {
    const approval = this.getOrThrow(id);
    this.ensureCanResolve(approval, resolvedBy);

    const resolved: ApprovalRequest = {
      ...approval,
      status: "approved",
      resolvedBy,
      resolvedAt: new Date(),
      rejectionReason: undefined
    };

    this.approvals.set(id, resolved);
    return resolved;
  }

  public async reject(
    id: ApprovalId,
    resolvedBy: string,
    reason: string
  ): Promise<ApprovalRequest> {
    const approval = this.getOrThrow(id);
    this.ensureCanResolve(approval, resolvedBy);

    const resolved: ApprovalRequest = {
      ...approval,
      status: "rejected",
      resolvedBy,
      resolvedAt: new Date(),
      rejectionReason: reason
    };

    this.approvals.set(id, resolved);
    return resolved;
  }

  public async requestChanges(
    id: ApprovalId,
    resolvedBy: string,
    comment: string
  ): Promise<ApprovalRequest> {
    const approval = this.getOrThrow(id);
    this.ensureCanResolve(approval, resolvedBy);
    const gate =
      "description" in approval.subject && approval.subject.description.startsWith("gate:");
    if (
      !resolvedBy.trim() ||
      !comment.trim() ||
      [...comment].length > (gate ? 500 : MAX_CHANGE_REQUEST_CHARS) ||
      (gate && (!approval.producer || approval.changeRound >= 3))
    ) {
      throw new ApprovalInvalidChangeRequestError(id);
    }

    const resolved: ApprovalRequest = {
      ...approval,
      status: "changes_requested",
      resolvedBy,
      resolvedAt: new Date(),
      rejectionReason: undefined,
      changeRequest: comment
    };

    this.approvals.set(id, resolved);
    return resolved;
  }

  public async getPending(runId?: RunId): Promise<ApprovalRequest[]> {
    const pending = [...this.approvals.values()].filter(
      (approval) => approval.status === "pending"
    );
    if (runId === undefined) {
      return pending;
    }

    return pending.filter((approval) => approval.runId === runId);
  }

  public async getById(id: ApprovalId): Promise<ApprovalRequest | undefined> {
    return this.approvals.get(id);
  }

  private getOrThrow(id: ApprovalId): ApprovalRequest {
    const approval = this.approvals.get(id);
    if (approval === undefined) {
      throw new ApprovalNotFoundError(id);
    }

    return approval;
  }

  private ensureCanResolve(approval: ApprovalRequest, resolvedBy: string): void {
    if (approval.status !== "pending") {
      throw new ApprovalAlreadyResolvedError(approval.id);
    }

    if (approval.requestedBy === resolvedBy) {
      throw new ApprovalSelfApprovalError(approval.id);
    }
  }
}
