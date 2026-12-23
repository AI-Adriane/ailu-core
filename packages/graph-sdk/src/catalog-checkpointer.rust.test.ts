import { describe, expect, it } from "vitest";

import {
  resumeCatalogGraph,
  runCatalogGraph,
  rustEngineAvailable,
  type Checkpoint,
  type GraphDefinition,
  type HostNodeInput
} from "./index.js";

/**
 * ADR 0049 D1 — the host keeps each checkpoint. `RunCatalogGraphOptions.checkpointer` receives
 * every checkpoint the run writes, awaited before the run goes on; a `save` that rejects stops
 * the run.
 */
const channels = {
  proposal: { type: "string", reducer: "replace" },
  receipt: { type: "string", reducer: "replace" }
};

/** One plain step, `send`, bound to the caller's code. */
const sendGraph = {
  id: "checkpointer-send",
  version: "1",
  name: "checkpointer-send",
  channels,
  nodes: [{ id: "send", type: "action", label: "send" }],
  edges: [],
  entryNodeId: "send"
} as unknown as GraphDefinition;

/** A human gate, then the step that acts. */
const gatedSendGraph = {
  id: "checkpointer-gated-send",
  version: "1",
  name: "checkpointer-gated-send",
  channels,
  nodes: [
    { id: "review", type: "human-gate", label: "review" },
    { id: "send", type: "action", label: "send" }
  ],
  edges: [{ id: "e1", from: "review", to: "send", type: "default" }],
  entryNodeId: "review"
} as unknown as GraphDefinition;

const recordingSend = () => {
  const calls: HostNodeInput[] = [];
  return {
    calls,
    binding: {
      id: "send",
      execute: async (input: HostNodeInput) => {
        calls.push(input);
        return { receipt: "r-1" };
      }
    }
  };
};

/** A store that keeps every checkpoint it is given. */
const keepingStore = () => {
  const kept: Checkpoint[] = [];
  return {
    kept,
    store: {
      save: async (checkpoint: Checkpoint) => {
        kept.push(checkpoint);
      }
    }
  };
};

/** Two plain steps, `first -> second`, both bound to the caller's code. */
const twoStepGraph = {
  id: "checkpointer-two-steps",
  version: "1",
  name: "checkpointer-two-steps",
  channels,
  nodes: [
    { id: "first", type: "action", label: "first" },
    { id: "second", type: "action", label: "second" }
  ],
  edges: [{ id: "e1", from: "first", to: "second", type: "default" }],
  entryNodeId: "first"
} as unknown as GraphDefinition;

/** Bindings for `first` and `second` that record which steps ran. */
const recordingSteps = () => {
  const ran: string[] = [];
  const step = (id: string) => ({
    id,
    execute: async () => {
      ran.push(id);
      return {};
    }
  });
  return { ran, nodes: [step("first"), step("second")] };
};

/** `sendGraph` once per element of `items`, then `after`. */
const mapGraph = {
  id: "checkpointer-map",
  version: "1",
  name: "checkpointer-map",
  channels: {
    items: { type: "json", reducer: "replace" },
    results: { type: "json", reducer: "replace" }
  },
  nodes: [
    {
      id: "each",
      type: "subgraph",
      label: "each",
      subgraphId: "checkpointer-send",
      inputMapping: {},
      mapSubgraph: { overChannel: "items", joinAt: "results" }
    },
    { id: "after", type: "action", label: "after" }
  ],
  edges: [{ id: "e1", from: "each", to: "after", type: "default" }],
  entryNodeId: "each"
} as unknown as GraphDefinition;

const native = rustEngineAvailable() ? it : it.skip;

describe("@ailu-ai/graph-sdk — the host keeps each checkpoint (ADR 0049 D1)", () => {
  native("hands every checkpoint to the store, the last one being the outcome's", async () => {
    const send = recordingSend();
    const { kept, store } = keepingStore();

    const outcome = await runCatalogGraph(sendGraph, {
      runId: "run-kept" as never,
      initialData: { proposal: "p-1" },
      nodes: [send.binding],
      checkpointer: store
    });

    expect(outcome.status).toBe("completed");
    expect(kept.map((checkpoint) => checkpoint.graphState.status)).toEqual([
      "running",
      "completed"
    ]);
    expect(kept.every((checkpoint) => checkpoint.runId === "run-kept")).toBe(true);
    expect(kept.at(-1)?.id).toBe(outcome.state.checkpointId);
    expect(kept.at(-1)?.graphState.channels.receipt).toBe("r-1");
  });

  native("a store that cannot keep a checkpoint stops the run before its next node", async () => {
    const send = recordingSend();

    await expect(
      runCatalogGraph(sendGraph, {
        runId: "run-store-down" as never,
        initialData: { proposal: "p-1" },
        nodes: [send.binding],
        checkpointer: {
          save: async () => {
            throw new Error("store down");
          }
        }
      })
    ).rejects.toThrow(/could not keep checkpoint/);
    expect(send.calls).toHaveLength(0);
  });

  native("a store that cannot keep a checkpoint of a map item stops the run", async () => {
    const send = recordingSend();
    const { kept, store } = keepingStore();
    let afterRuns = 0;
    const options = {
      subgraphs: [sendGraph],
      nodes: [
        send.binding,
        {
          id: "after",
          execute: async () => {
            afterRuns += 1;
            return {};
          }
        }
      ]
    };

    await expect(
      runCatalogGraph(mapGraph, {
        ...options,
        runId: "run-item" as never,
        initialData: { items: [{ proposal: "p-1" }, { proposal: "p-2" }] },
        checkpointer: {
          save: async (checkpoint) => {
            if (
              checkpoint.runId === "run-item:each:1" &&
              checkpoint.graphState.status === "completed"
            ) {
              throw new Error("store down");
            }
            await store.save(checkpoint);
          }
        }
      })
    ).rejects.toThrow(/could not keep checkpoint/);
    expect(afterRuns).toBe(0);

    // The run goes on from its last kept checkpoint, and each item's step keeps its key.
    const last = kept.filter((checkpoint) => checkpoint.runId === "run-item").at(-1);
    const done = await resumeCatalogGraph(mapGraph, last!.graphState, options);
    expect(done.status).toBe("completed");
    expect(done.state.channels.results).toMatchObject([{ receipt: "r-1" }, { receipt: "r-1" }]);
    expect(new Set(send.calls.map((call) => call.effectKey)).size).toBe(2);
    const keyOfItem = send.calls.map((call) => `${call.channels.proposal}: ${call.effectKey}`);
    expect(new Set(keyOfItem).size).toBe(2);
    expect(afterRuns).toBe(1);
  });

  native("a run without a store is never asked to keep one", async () => {
    const send = recordingSend();

    const outcome = await runCatalogGraph(sendGraph, {
      initialData: { proposal: "p-1" },
      nodes: [send.binding]
    });

    expect(outcome.status).toBe("completed");
  });

  native("a suspension is kept, and a resume hands its checkpoints over too", async () => {
    const { kept, store } = keepingStore();

    const suspended = await runCatalogGraph(gatedSendGraph, {
      runId: "run-gated-kept" as never,
      initialData: { proposal: "p-1" },
      nodes: [recordingSend().binding],
      checkpointer: store
    });
    expect(suspended.status).toBe("suspended");
    expect(kept.at(-1)?.graphState.status).toBe("suspended");

    const before = kept.length;
    const finished = await resumeCatalogGraph(gatedSendGraph, suspended.state, {
      nodes: [recordingSend().binding],
      checkpointer: store
    });
    expect(finished.status).toBe("completed");
    expect(kept.length).toBeGreaterThan(before);
    expect(kept.at(-1)?.graphState.status).toBe("completed");
  });

  native("a run resumed from a running checkpoint runs its current step again, and only it", async () => {
    // ADR 0049 D3: a process that died while `second` ran left the checkpoint written after
    // `first`. Resuming from it runs `second` again and never `first`.
    const { kept, store } = keepingStore();
    const steps = recordingSteps();
    await runCatalogGraph(twoStepGraph, {
      runId: "run-recover" as never,
      nodes: steps.nodes,
      checkpointer: store
    });
    const afterFirst = kept.find(
      (checkpoint) =>
        checkpoint.graphState.status === "running" &&
        checkpoint.graphState.currentNodeId === "second"
    );
    expect(afterFirst).toBeDefined();

    const recovery = recordingSteps();
    const recovered = await resumeCatalogGraph(twoStepGraph, afterFirst!.graphState, {
      nodes: recovery.nodes
    });

    expect(recovered.status).toBe("completed");
    expect(recovery.ran).toEqual(["second"]);
  });
});
