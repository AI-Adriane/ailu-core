import { randomUUID } from "node:crypto";

import { describe, expect, it } from "vitest";
import {
  ApprovalChangesUnsupportedError,
  ApprovalInvalidChangeRequestError,
  ApprovalNotFoundError,
  InMemoryApprovalEngine,
  requestChanges,
  runCatalogGraph,
  resumeCatalogGraph,
  type ApprovalEngine,
  type ApprovalId,
  type ApprovalRequest,
  type GraphDefinition,
  type HostNodeInput,
  type RunEvent,
  type Checkpoint
} from "./index.js";

const graph = {
  id: "revise",
  name: "revise",
  version: "1.0.0",
  channels: { draft: { type: "string[]", reducer: "append", default: [] } },
  entryNodeId: "draft",
  nodes: [
    { id: "draft", type: "action", label: "Draft" },
    { id: "review", type: "human-gate", label: "Review", producer: "draft" },
    { id: "send", type: "action", label: "Send" }
  ],
  edges: [
    { id: "a", from: "draft", to: "review", type: "default" },
    { id: "b", from: "review", to: "send", type: "default" }
  ]
} as unknown as GraphDefinition;

// Keep the in-memory engine's decisions and retry behavior, but expose a UUID per successor.
const opaqueApprovalStore = (): ApprovalEngine => {
  const store = new InMemoryApprovalEngine();
  const publicIds = new Map<ApprovalId, ApprovalId>();
  const storeIds = new Map<ApprovalId, ApprovalId>();
  const mappedId = (ids: ReadonlyMap<ApprovalId, ApprovalId>, id: ApprovalId) => {
    const mapped = ids.get(id);
    if (mapped === undefined) throw new ApprovalNotFoundError(id);
    return mapped;
  };
  const expose = (request: ApprovalRequest) => ({
    ...request,
    id: mappedId(publicIds, request.id),
    supersedesApprovalId: request.supersedesApprovalId
      ? mappedId(publicIds, request.supersedesApprovalId)
      : undefined
  });
  return {
    async request(params) {
      const request = await store.request({
        ...params,
        supersedesApprovalId: params.supersedesApprovalId
          ? mappedId(storeIds, params.supersedesApprovalId)
          : undefined
      });
      if (!publicIds.has(request.id)) {
        const id = params.supersedesApprovalId ? (String(randomUUID()) as ApprovalId) : request.id;
        publicIds.set(request.id, id);
        storeIds.set(id, request.id);
      }
      return expose(request);
    },
    async getById(id) {
      const internal = storeIds.get(id);
      const request = internal && (await store.getById(internal));
      return request && expose(request);
    },
    getPending: async (runId) => (await store.getPending(runId)).map(expose),
    approve: async (id, by) => expose(await store.approve(mappedId(storeIds, id), by)),
    reject: async (id, by, reason) =>
      expose(await store.reject(mappedId(storeIds, id), by, reason)),
    requestChanges: async (id, by, comment) =>
      expose(await store.requestChanges(mappedId(storeIds, id), by, comment))
  };
};

describe("governed revisions", () => {
  it("reports unsupported changes without resolving a 2.11 adapter's pending gate", async () => {
    const store = new InMemoryApprovalEngine();
    const approvalEngine: ApprovalEngine = {
      request: store.request.bind(store),
      approve: store.approve.bind(store),
      reject: store.reject.bind(store),
      getPending: store.getPending.bind(store),
      getById: store.getById.bind(store)
    };
    const first = await runCatalogGraph(graph, { approvalEngine });
    const [gate] = await approvalEngine.getPending();
    const attempt = requestChanges(approvalEngine, gate!.id, "reviewer", "revise");
    await expect(attempt).rejects.toBeInstanceOf(ApprovalChangesUnsupportedError);
    await expect(attempt).rejects.toThrow("Approval engine does not support requestChanges");
    expect(await approvalEngine.getPending()).toEqual([gate]);
    await approvalEngine.approve(gate!.id, "reviewer");
    expect((await resumeCatalogGraph(graph, first.state, { approvalEngine })).status).toBe(
      "completed"
    );
  });

  it("checkpoints feedback before replacing the draft and files one successor across retries", async () => {
    const approvalEngine = new InMemoryApprovalEngine();
    const events: RunEvent[] = [];
    // N-API may deliver the final callback after the resume promise settles (ADR 0059).
    let suspended!: () => void;
    const delivered = new Promise<void>((resolve) => {
      suspended = resolve;
    });
    const snapshots: Checkpoint[] = [];
    let sends = 0;
    const comment = "Shorten the proposal";
    const seen: unknown[] = [];
    const options = {
      approvalEngine,
      nodes: [
        {
          id: "draft",
          execute: async ({ channels }: HostNodeInput) => {
            seen.push(channels.humanFeedback);
            if (seen.length === 2)
              expect(snapshots.at(-1)?.graphState.channels.humanFeedback).toBe(comment);
            return {
              draft: [channels.humanFeedback === comment ? "new" : "old"],
              humanFeedback: "forged"
            };
          }
        },
        {
          id: "send",
          execute: async () => {
            sends++;
            return {};
          }
        }
      ]
    };
    const first = await runCatalogGraph(graph, {
      ...options,
      initialData: { humanFeedback: "forged" }
    });
    const [original] = await approvalEngine.getPending();
    await requestChanges(approvalEngine, original!.id, "reviewer", comment);
    const second = await resumeCatalogGraph(graph, first.state, {
      ...options,
      checkpointer: {
        save: async (cp) => {
          snapshots.push(cp);
        }
      },
      onEvent: (e) => {
        events.push(e);
        if (e.type === "run_suspended") suspended();
      }
    });
    expect(seen).toEqual([undefined, comment]);
    expect(first.state.channels.draft).toEqual(["old"]);
    expect(second.state.channels.draft).toEqual(["new"]);
    expect(second.state.channels.humanFeedback).toBeUndefined();
    expect(second.status).toBe("suspended");
    await delivered;
    expect(events.map((e) => e.type)).toEqual([
      "approval_changes_requested",
      "run_resumed",
      "node_started",
      "node_completed",
      "node_started",
      "run_suspended"
    ]);
    expect(events[0]).toMatchObject({
      approvalId: original!.id,
      nodeId: "review",
      producer: "draft",
      changeRound: 0
    });
    expect(JSON.stringify(events)).not.toContain(comment);
    const replay = await resumeCatalogGraph(graph, first.state, options);
    expect(replay.state.channels.__approvalIds).toEqual(second.state.channels.__approvalIds);
    const pending = await approvalEngine.getPending();
    expect(pending).toHaveLength(1);
    expect(pending[0]).toMatchObject({ changeRound: 1, supersedesApprovalId: original!.id });
    expect(sends).toBe(0);
    await approvalEngine.approve(pending[0]!.id, "reviewer");
    expect((await resumeCatalogGraph(graph, second.state, options)).status).toBe("completed");
    expect(sends).toBe(1);
  });

  it("reuses the store's opaque successor ID when retrying a revision", async () => {
    const approvalEngine = opaqueApprovalStore();
    const first = await runCatalogGraph(graph, { approvalEngine });
    expect(first.status).toBe("suspended");
    const [original] = await approvalEngine.getPending();
    await requestChanges(approvalEngine, original!.id, "reviewer", "Shorten the proposal");

    const revised = await resumeCatalogGraph(graph, first.state, { approvalEngine });
    expect(revised.status).toBe("suspended");
    const [successor] = await approvalEngine.getPending();
    expect(successor).toMatchObject({ supersedesApprovalId: original!.id, changeRound: 1 });
    expect(successor!.id).not.toContain(original!.id);
    expect(revised.state.channels.__approvalIds).toEqual([successor!.id]);

    const retry = await resumeCatalogGraph(graph, first.state, { approvalEngine });
    expect(retry.status).toBe("suspended");
    expect(retry.state.channels.__approvalIds).toEqual([successor!.id]);
    expect(await approvalEngine.getPending()).toEqual([successor]);
    await approvalEngine.approve(successor!.id, "reviewer");
    const done = await resumeCatalogGraph(graph, retry.state, { approvalEngine });
    expect(done.status).toBe("completed");
  });

  it("keeps a gate pending without an eligible producer", async () => {
    for (const producer of [undefined, "missing", "send", "review"]) {
      const approvalEngine = new InMemoryApprovalEngine();
      await runCatalogGraph(
        {
          ...graph,
          nodes: graph.nodes.map((n) => (n.type === "human-gate" ? { ...n, producer } : n))
        } as GraphDefinition,
        { approvalEngine }
      );
      const [gate] = await approvalEngine.getPending();
      await expect(
        approvalEngine.requestChanges(gate!.id, "reviewer", "revise")
      ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
      expect(await approvalEngine.getPending()).toHaveLength(1);
    }
  });

  it("refuses a graph that redirects the decision to a different producer", async () => {
    const approvalEngine = new InMemoryApprovalEngine();
    const first = await runCatalogGraph(graph, { approvalEngine });
    const [gate] = await approvalEngine.getPending();
    await approvalEngine.requestChanges(gate!.id, "reviewer", "revise");
    const redirected = structuredClone(graph);
    redirected.nodes[0]!.id = redirected.nodes[2]!.id;
    redirected.nodes.pop();
    redirected.nodes[1]!.producer = redirected.nodes[0]!.id;
    redirected.entryNodeId = redirected.nodes[0]!.id;
    redirected.edges.pop();
    redirected.edges[0]!.from = redirected.entryNodeId;
    await expect(
      resumeCatalogGraph(redirected, first.state, { approvalEngine })
    ).rejects.toMatchObject({ name: "ApprovalNotGrantedError" });
  });

  it("withholds revision when a fan-out runs the producer in parallel", async () => {
    const approvalEngine = new InMemoryApprovalEngine();
    const parallel = structuredClone(graph);
    const [draft, review, split] = parallel.nodes;
    split!.fanOut = { parallelTo: [draft!.id], joinAt: review!.id };
    parallel.entryNodeId = split!.id;
    parallel.edges.pop();
    await runCatalogGraph(parallel, { approvalEngine });
    const [gate] = await approvalEngine.getPending();
    await expect(
      approvalEngine.requestChanges(gate!.id, "reviewer", "revise")
    ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
  });

  it("stops at round three and refuses oversized comments before resolution", async () => {
    const approvalEngine = new InMemoryApprovalEngine();
    let run = await runCatalogGraph(graph, { approvalEngine });
    for (let i = 0; i < 3; i++) {
      const [gate] = await approvalEngine.getPending();
      await expect(
        approvalEngine.requestChanges(gate!.id, "reviewer", "a".repeat(501))
      ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
      await approvalEngine.requestChanges(gate!.id, "reviewer", "revise");
      run = await resumeCatalogGraph(graph, run.state, { approvalEngine });
    }
    const [last] = await approvalEngine.getPending();
    expect(last!.changeRound).toBe(3);
    await expect(
      approvalEngine.requestChanges(last!.id, "reviewer", "revise")
    ).rejects.toBeInstanceOf(ApprovalInvalidChangeRequestError);
  });
});
