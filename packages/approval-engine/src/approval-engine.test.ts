import { describe, expect, it } from "vitest";
import type { NodeId, RunId } from "@ailu-ai/graph-core";
import type { ArtifactRef } from "@ailu-ai/artifact-store";

import {
  ApprovalAlreadyResolvedError,
  ApprovalInvalidChangeRequestError,
  ApprovalSelfApprovalError
} from "./errors.js";
import { InMemoryApprovalEngine } from "./in-memory-approval-engine.js";

const runId = "run-1" as RunId;
const otherRunId = "run-2" as RunId;
const nodeId = "node-1" as NodeId;
const subject = { description: "Risky publish action" } satisfies { description: string };
const artifactSubject = { id: "artifact-1", version: 1 } as ArtifactRef;

describe("InMemoryApprovalEngine", () => {
  it("request creates a pending approval", async () => {
    const engine = new InMemoryApprovalEngine();

    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject
    });

    expect(approval.status).toBe("pending");
    expect(approval.requestedBy).toBe("node:agent-review");
  });

  it("approve resolves approval", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject: artifactSubject
    });

    const resolved = await engine.approve(approval.id, "user:alice");

    expect(resolved.status).toBe("approved");
    expect(resolved.resolvedBy).toBe("user:alice");
    expect(resolved.resolvedAt).toBeInstanceOf(Date);
  });

  it("reject resolves approval with reason", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject
    });

    const resolved = await engine.reject(approval.id, "user:bob", "Missing business context");

    expect(resolved.status).toBe("rejected");
    expect(resolved.rejectionReason).toBe("Missing business context");
  });

  it("keeps a tool pending when a reviewer requests changes", async () => {
    const engine = new InMemoryApprovalEngine();
    const tool = await engine.request({
      runId,
      nodeId,
      requestedBy: "assistant",
      subject: { description: "tool:refund" },
      producer: "draft" as NodeId
    });
    await expect(engine.requestChanges(tool.id, "reviewer", "revise")).rejects.toBeInstanceOf(
      ApprovalInvalidChangeRequestError
    );
    expect(await engine.getPending()).toEqual([tool]);
  });

  const gate = {
    runId,
    nodeId,
    requestedBy: "node:agent-review",
    subject: { description: `gate:${nodeId}` },
    producer: "draft" as NodeId
  };

  it("requestChanges resolves the approval with the comment (ADR 0062)", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request(gate);

    const resolved = await engine.requestChanges(approval.id, "user:bob", "Refund 40, not 400.");

    expect(resolved.status).toBe("changes_requested");
    expect(resolved.changeRequest).toBe("Refund 40, not 400.");
    expect(resolved.rejectionReason).toBeUndefined();
    expect(await engine.getPending(runId)).toEqual([]);
    await expect(engine.approve(approval.id, "user:carol")).rejects.toBeInstanceOf(
      ApprovalAlreadyResolvedError
    );
  });

  it("requestChanges needs a comment and another principal", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request(gate);

    await expect(engine.requestChanges(approval.id, "user:bob", "  ")).rejects.toBeInstanceOf(
      ApprovalInvalidChangeRequestError
    );
    await expect(
      engine.requestChanges(approval.id, "user:bob", "x".repeat(501))
    ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
    await expect(
      engine.requestChanges(approval.id, "node:agent-review", "Smaller amount.")
    ).rejects.toBeInstanceOf(ApprovalSelfApprovalError);
    expect((await engine.getById(approval.id))?.status).toBe("pending");
  });

  it("a blank resolver cannot request changes", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request(gate);

    await expect(
      engine.requestChanges(approval.id, "  ", "Smaller amount.")
    ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
    expect((await engine.getById(approval.id))?.status).toBe("pending");
  });

  it("a change request comment counts characters up to 500", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request(gate);

    // 500 astral characters are 1000 UTF-16 code units.
    const resolved = await engine.requestChanges(approval.id, "user:bob", "😀".repeat(500));

    expect(resolved.status).toBe("changes_requested");
  });

  it("only a gate prefix marks a gate", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      ...gate,
      subject: { description: "tool:gate:refund" }
    });

    await expect(engine.requestChanges(approval.id, "user:bob", "revise")).rejects.toBeInstanceOf(
      ApprovalInvalidChangeRequestError
    );
  });

  it("a gate without a producer takes no change request", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({ ...gate, producer: undefined });

    await expect(engine.requestChanges(approval.id, "user:bob", "revise")).rejects.toBeInstanceOf(
      ApprovalInvalidChangeRequestError
    );
    expect((await engine.getById(approval.id))?.status).toBe("pending");
  });

  it("a gate takes change requests until its third round", async () => {
    const engine = new InMemoryApprovalEngine();
    const parent = await engine.request(gate);
    const second = await engine.request({
      ...gate,
      supersedesApprovalId: parent.id,
      changeRound: 2
    });
    const third = await engine.request({
      ...gate,
      supersedesApprovalId: second.id,
      changeRound: 3
    });

    expect((await engine.requestChanges(second.id, "user:bob", "revise")).status).toBe(
      "changes_requested"
    );
    await expect(engine.requestChanges(third.id, "user:bob", "revise")).rejects.toBeInstanceOf(
      ApprovalInvalidChangeRequestError
    );
    expect((await engine.getById(third.id))?.status).toBe("pending");
  });

  it("a revision returns one successor that keeps its parent and round (ADR 0062)", async () => {
    const engine = new InMemoryApprovalEngine();
    const parent = await engine.request(gate);
    await engine.requestChanges(parent.id, "user:bob", "revise");
    const revision = { ...gate, supersedesApprovalId: parent.id, changeRound: 1 };

    const successor = await engine.request(revision);
    expect(successor.id).not.toBe(parent.id);
    expect(successor.supersedesApprovalId).toBe(parent.id);
    expect(successor.changeRound).toBe(1);
    expect(successor.status).toBe("pending");

    await engine.approve(successor.id, "user:carol");
    const retried = await engine.request(revision);
    expect(retried.id).toBe(successor.id);
    expect(retried.status).toBe("approved");
  });

  it("keeps the tenant of a request", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject,
      tenantId: "tenant-1"
    });

    expect(approval.tenantId).toBe("tenant-1");
  });

  it("a resolved request reports already resolved even to its requester", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject
    });
    await engine.approve(approval.id, "user:alice");

    await expect(
      engine.reject(approval.id, "node:agent-review", "Too late")
    ).rejects.toBeInstanceOf(ApprovalAlreadyResolvedError);
  });

  it("self-approval throws ApprovalSelfApprovalError", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "user:alice",
      subject
    });

    await expect(engine.approve(approval.id, "user:alice")).rejects.toBeInstanceOf(
      ApprovalSelfApprovalError
    );
  });

  it("double resolution throws ApprovalAlreadyResolvedError", async () => {
    const engine = new InMemoryApprovalEngine();
    const approval = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:agent-review",
      subject
    });

    await engine.approve(approval.id, "user:alice");

    await expect(engine.reject(approval.id, "user:bob", "Too late")).rejects.toBeInstanceOf(
      ApprovalAlreadyResolvedError
    );
  });

  it("getPending filters by runId", async () => {
    const engine = new InMemoryApprovalEngine();
    await engine.request({
      runId,
      nodeId,
      requestedBy: "node:a",
      subject
    });
    const approvalToResolve = await engine.request({
      runId,
      nodeId,
      requestedBy: "node:b",
      subject
    });
    await engine.request({
      runId: otherRunId,
      nodeId,
      requestedBy: "node:c",
      subject
    });

    await engine.approve(approvalToResolve.id, "user:alice");

    const pendingAll = await engine.getPending();
    const pendingRun1 = await engine.getPending(runId);
    const pendingRun2 = await engine.getPending(otherRunId);

    expect(pendingAll).toHaveLength(2);
    expect(pendingRun1).toHaveLength(1);
    expect(pendingRun2).toHaveLength(1);
  });
});
