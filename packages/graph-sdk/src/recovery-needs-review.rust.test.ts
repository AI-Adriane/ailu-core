import { createRequire } from "node:module";
import { setImmediate as flushNativeEvents } from "node:timers/promises";
import { afterEach, describe, expect, expectTypeOf, it } from "vitest";
import type { EngineNodeCallback, engineRunProtected } from "@ailu-ai/napi";
import { InMemoryApprovalEngine } from "../../approval-engine/src/in-memory-approval-engine.js";

import {
  explainRun,
  readSuspendMeta,
  recoveryNeedsReview,
  replayCatalogGraph,
  resumeCatalogGraph,
  runCatalogGraph,
  rustEngineAvailable,
  RECOVERY_NEEDS_REVIEW,
  type CatalogRunOutcome,
  type ChannelUpdate,
  type Command,
  type GraphDefinition,
  type GraphState,
  type HostNodeBinding,
  type HostNodeInput,
  type RunEvent,
  type RunId,
  type TypedNodeHandler
} from "./index.js";

/**
 * ADR 0063 — a host node that does not know whether a call took effect stops its run, on the
 * catalog path. Each resume below gets the state through JSON and builds a new native runtime, as
 * another process does.
 */
const graph = (
  id: string,
  nodes: ({ id: string } & Record<string, unknown>)[],
  edges: [from: string, to: string][] = []
): GraphDefinition =>
  ({
    id,
    name: id,
    version: "1",
    channels: {
      note: { type: "string", reducer: "replace" },
      receipt: { type: "string", reducer: "replace" }
    },
    nodes: nodes.map((node) => ({ type: "action", label: node.id, ...node })),
    edges: edges.map(([from, to]) => ({ id: `${from}-${to}`, from, to, type: "default" })),
    entryNodeId: nodes[0]?.id
  }) as unknown as GraphDefinition;

/** `send`, then a gate that leads back to it: every pass of the loop waits there. */
const passes = graph(
  "passes",
  [{ id: "send" }, { id: "review", type: "human-gate" }],
  [
    ["send", "review"],
    ["review", "send"]
  ]
);

const unsure = (callNumber: number) => recoveryNeedsReview({ callNumber });

/** A `send` that gives `replies` in turn and keeps what it received. */
const scripted = (...replies: Awaited<ReturnType<HostNodeBinding["execute"]>>[]) => {
  const received: HostNodeInput[] = [];
  const execute: HostNodeBinding["execute"] = (input) => {
    received.push(input);
    const reply = replies.shift();
    if (reply === undefined) throw new Error("called once too often");
    return reply;
  };
  return { received, nodes: [{ id: "send", execute }] };
};

const elsewhere = ({ state }: CatalogRunOutcome) => JSON.parse(JSON.stringify(state)) as GraphState;
const calls = ({ state }: CatalogRunOutcome) => readSuspendMeta(state)?.calls;
const reasons = (events: RunEvent[]) =>
  events.flatMap((event) => (event.type === "run_suspended" ? [[event.runId, event.reason]] : []));

it("keeps the existing host, builder and native callback results", async () => {
  const node: HostNodeBinding = { id: "send", execute: () => ({ receipt: "r-1" }) };
  const update: Record<string, unknown> = await node.execute({
    nodeId: node.id,
    channels: {},
    effectKey: "key"
  });
  expect(update.receipt).toBe("r-1");

  type Channels = { receipt: string; callNumber: string };
  type Update = (Partial<Channels> & Record<string, unknown>) | Command;
  expectTypeOf<ChannelUpdate<Channels>>().toEqualTypeOf<Update>();
  expectTypeOf<TypedNodeHandler<Channels>>().returns.toEqualTypeOf<Promise<Update>>();
  expectTypeOf(unsure(1)).toExtend<ChannelUpdate<Channels>>();
  expectTypeOf<EngineNodeCallback>().returns.toEqualTypeOf<string | Promise<string>>();
  expectTypeOf<Parameters<typeof engineRunProtected>[1]>().returns.toEqualTypeOf<Promise<string>>();
});

const native = rustEngineAvailable() ? describe : describe.skip;

native("@ailu-ai/graph-sdk — a call that needs a review (ADR 0063)", () => {
  afterEach(() => {
    delete process.env.AILU_LLM_RECORD;
  });

  it("stops on the call, gives each resume the same input, and the next pass another key", async () => {
    const runId = "run_unsure" as RunId;
    const send = scripted(unsure(1), unsure(2), { receipt: "r-1" }, unsure(1));
    const events: RunEvent[] = [];
    const stopped = await runCatalogGraph(passes, {
      runId,
      initialData: { note: "n-1" },
      nodes: send.nodes,
      onEvent: (event) => events.push(event)
    });
    await flushNativeEvents();
    expect(stopped.status).toBe("suspended");
    expect(events).toHaveLength(2);
    expect(events).toMatchObject([
      { type: "node_started", nodeId: "send" },
      { type: "run_suspended", nodeId: "send", reason: "recovery_needs_review" }
    ]);
    const { __suspend, ...channels } = stopped.state.channels as Record<string, unknown>;
    expect(channels).toEqual({ note: "n-1", receipt: null });

    const again = await resumeCatalogGraph(passes, elsewhere(stopped), send);
    const sent = await resumeCatalogGraph(passes, elsewhere(again), send);
    const nextPass = await resumeCatalogGraph(passes, elsewhere(sent), send);
    const waits = [again, sent, nextPass].map(({ state }) => [
      state.currentNodeId,
      readSuspendMeta(state)?.reason
    ]);
    expect(waits).toEqual([
      ["send", RECOVERY_NEEDS_REVIEW],
      ["review", undefined],
      ["send", RECOVERY_NEEDS_REVIEW]
    ]);
    expect(sent.state.channels.receipt).toBe("r-1");

    const [first, second, third, other] = send.received;
    expect(second).toEqual(first);
    expect(third).toEqual(first);
    expect(other?.effectKey).not.toBe(first?.effectKey);
    const reference = (occurrence: number, callNumber: number, input?: HostNodeInput) => [
      { runId, nodeId: "send", occurrence, callNumber, effectKey: input?.effectKey }
    ];
    expect(__suspend).toEqual({ reason: RECOVERY_NEEDS_REVIEW, calls: reference(0, 1, first) });
    expect(calls(again)).toEqual(reference(0, 2, first));
    expect(calls(nextPass)).toEqual(reference(nextPass.state.version, 1, other));
    expect(explainRun(again.state).suspended).toMatchObject({
      reason: RECOVERY_NEEDS_REVIEW,
      node: "send",
      calls: calls(again)
    });
  });

  it("replays each segment as the same stop, without calling the node", async () => {
    process.env.AILU_LLM_RECORD = "1";
    const send = scripted(unsure(1), unsure(2), { receipt: "r-1" });
    const started = await runCatalogGraph(passes, { runId: "run_replayed" as RunId, ...send });
    const again = await resumeCatalogGraph(passes, elsewhere(started), send);
    const sent = await resumeCatalogGraph(passes, elsewhere(again), send);
    delete process.env.AILU_LLM_RECORD;

    const segments = [
      { from: started.entryState ?? started.state, to: started },
      { from: started.state, to: again },
      { from: again.state, to: sent }
    ];
    for (const { from, to } of segments) {
      // No binding is given: were the node called, it would be an empty step and end there.
      const replayed = await replayCatalogGraph(passes, from, "cp", to.replayJournal ?? "{}");
      expect(replayed.status).toBe("suspended");
      // On a resume, the SDK clears the approval ids of the answered wait; a replay has none.
      expect(replayed.state.channels).toEqual({ ...to.state.channels, __approvalIds: undefined });
      expect(replayed.state.version).toBe(to.state.version);
    }
    expect(send.received).toHaveLength(3);
  });

  it("gives every parent the reason and the call, two levels up", async () => {
    const over = (id: string, child: string) =>
      graph(id, [{ id: child, type: "subgraph", subgraphId: child }]);
    const runId = "run_nested" as RunId;
    const leafRun = `${runId}:middle:leaf`;
    const send = scripted(unsure(1), unsure(1), { receipt: "r-1" });
    const root = over("root", "middle");
    const subgraphs = [over("middle", "leaf"), graph("leaf", [{ id: "send" }])];
    const events: RunEvent[] = [];
    const options = { ...send, subgraphs, onEvent: (event: RunEvent) => events.push(event) };

    const stopped = await runCatalogGraph(root, { ...options, runId });
    const again = await resumeCatalogGraph(root, elsewhere(stopped), options);
    await flushNativeEvents();
    const once = [leafRun, `${runId}:middle`, runId].map((run) => [run, RECOVERY_NEEDS_REVIEW]);
    expect(reasons(events)).toEqual([...once, ...once]);
    expect(calls(stopped)).toMatchObject([{ runId: leafRun, nodeId: "send", callNumber: 1 }]);
    expect(calls(again)).toEqual(calls(stopped));

    const done = await resumeCatalogGraph(root, elsewhere(again), options);
    expect(done.status).toBe("completed");
    expect(send.received[1]).toEqual(send.received[0]);
    expect(send.received[2]).toEqual(send.received[0]);
  });

  it("names the uncertain call when another item waits at a gate", async () => {
    const each = { id: "each", type: "subgraph", subgraphId: "item" };
    const root = graph("root", [
      { ...each, mapSubgraph: { overChannel: "items", joinAt: "results" } }
    ]);
    const item = graph(
      "item",
      [{ id: "send" }, { id: "review", type: "human-gate" }],
      [["send", "review"]]
    );
    let settled = false;
    const execute = ({ channels }: HostNodeInput) =>
      channels.note === "unsure" && !settled ? unsure(1) : { receipt: "r-1" };
    const options = { subgraphs: [item], nodes: [{ id: "send", execute }] };
    const runId = "run_items" as RunId;
    const items = [{ note: "sent" }, { note: "unsure" }, { note: "sent" }];

    const stopped = await runCatalogGraph(root, { ...options, runId, initialData: { items } });
    expect(readSuspendMeta(stopped.state)).toMatchObject({
      reason: RECOVERY_NEEDS_REVIEW,
      calls: [{ runId: `${runId}:each:1`, nodeId: "send", occurrence: 0, callNumber: 1 }]
    });
    settled = true;
    const atGate = await resumeCatalogGraph(root, elsewhere(stopped), options);
    expect(atGate.status).toBe("suspended");
    expect(readSuspendMeta(atGate.state)).toBeUndefined();
    const done = await resumeCatalogGraph(root, elsewhere(atGate), options);
    expect(done.status).toBe("completed");
  });

  it("gives a governed run back the approvals it answered, and files nothing for the stop", async () => {
    const gated = graph(
      "gated",
      [{ id: "review", type: "human-gate" }, { id: "send" }],
      [["review", "send"]]
    );
    const approvalEngine = new InMemoryApprovalEngine();
    const send = scripted(unsure(1), { receipt: "r-1" });
    const options = { ...send, approvalEngine };
    const waiting = await runCatalogGraph(gated, { ...options, runId: "run_governed" as RunId });
    const [request] = await approvalEngine.getPending();
    await approvalEngine.approve(request!.id, "alice");

    const stopped = await resumeCatalogGraph(gated, elsewhere(waiting), options);
    expect(readSuspendMeta(stopped.state)?.reason).toBe(RECOVERY_NEEDS_REVIEW);
    expect(await approvalEngine.getPending()).toEqual([]);
    const done = await resumeCatalogGraph(gated, elsewhere(stopped), options);
    expect(done.status).toBe("completed");
    expect(send.received[0]?.channels.__approvalIds).toEqual([request!.id]);
    expect(send.received[1]).toEqual(send.received[0]);
  });

  it("gives a second node that stops the same channels at each entry", async () => {
    const two = graph("two", [{ id: "send" }, { id: "notify" }], [["send", "notify"]]);
    const send = scripted(unsure(1), { receipt: "r-1" });
    const notify = scripted(unsure(1), { note: "n-1" });
    const nodes = [...send.nodes, { ...notify.nodes[0]!, id: "notify" }];
    const first = await runCatalogGraph(two, { runId: "run_two" as RunId, nodes });
    const second = await resumeCatalogGraph(two, elsewhere(first), { nodes });
    expect(second.state.currentNodeId).toBe("notify");
    const done = await resumeCatalogGraph(two, elsewhere(second), { nodes });
    expect(done.status).toBe("completed");
    expect(notify.received).toHaveLength(2);
    expect(notify.received[1]).toEqual(notify.received[0]);
  });

  it("fails the node on a call number that is not a whole number JavaScript keeps", async () => {
    for (const callNumber of [-1, 1.5, Number.NaN, 2 ** 53]) {
      const outcome = await runCatalogGraph(passes, scripted(unsure(callNumber)));
      expect(outcome.status, String(callNumber)).toBe("failed");
    }
  });

  it("takes no data for an interruption, and no interruption for data", async () => {
    // What a model's answer or a request body could hold: an update like any other.
    const lookalike = { reason: RECOVERY_NEEDS_REVIEW, callNumber: 1, interrupt: "{}" };
    const relayed = await runCatalogGraph(passes, scripted(lookalike));
    expect(relayed.state.currentNodeId).toBe("review");
    expect(readSuspendMeta(relayed.state)).toBeUndefined();
    expect(relayed.state.channels).toMatchObject(lookalike);

    // Left inside an update, it would be lost and the node done: the node fails instead.
    const nested = await runCatalogGraph(passes, scripted({ receipt: unsure(1) }));
    expect(nested.status).toBe("failed");
  });

  it("ignores a review patch in initial data and in relayed JSON", async () => {
    const call = { runId: "run", nodeId: "send", occurrence: 0, callNumber: 7, effectKey: "key" };
    const patch = { __suspend: call };
    const relayed = { reason: RECOVERY_NEEDS_REVIEW, patch, ...patch };
    const send = scripted(relayed);
    const outcome = await runCatalogGraph(graph("relay", [{ id: "send" }]), {
      initialData: patch,
      ...send
    });
    expect(send.received[0]?.channels).not.toHaveProperty("__suspend");
    expect(outcome.status).toBe("completed");
    expect(outcome.state.channels).not.toHaveProperty("__suspend");
    expect(outcome.state.channels.patch).toEqual(patch);
  });

  it("refuses another reason at the native seam", async () => {
    type Seam = (...args: unknown[]) => Promise<string>;
    const addon = createRequire(import.meta.url)("@ailu-ai/napi") as { engineRun: Seam };
    const spec = JSON.stringify({ graph: passes, runId: "run_raw", hostNodeIds: ["send"] });
    const run = async (reason: string) => {
      const interrupt = JSON.stringify({ reason, callNumber: 1 });
      const outcome = await addon.engineRun(
        spec,
        async () => ({ interrupt }),
        async () => "false",
        () => undefined
      );
      return (JSON.parse(outcome) as CatalogRunOutcome).status;
    };
    expect(await run("signal")).toBe("failed");
    expect(await run(RECOVERY_NEEDS_REVIEW)).toBe("suspended");
  });

  it("fails the run, with a clear error, from a parallel branch", async () => {
    const split = graph("split", [
      { id: "split", fanOut: { parallelTo: ["send", "other"], joinAt: "join" } },
      { id: "send" },
      { id: "other" },
      { id: "join" }
    ]);
    const events: RunEvent[] = [];
    const outcome = await runCatalogGraph(split, {
      ...scripted(unsure(1)),
      onEvent: (event) => events.push(event)
    });
    await flushNativeEvents();
    expect(outcome.status).toBe("failed");
    const error = expect.stringMatching(/'send'.*a parallel branch cannot suspend/) as string;
    expect(events.at(-1)).toMatchObject({ type: "run_failed", error });
  });
});
