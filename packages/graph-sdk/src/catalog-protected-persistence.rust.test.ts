import { setImmediate as flushNativeEvents } from "node:timers/promises";
import { isDeepStrictEqual } from "node:util";
import { describe, expect, expectTypeOf, it, vi } from "vitest";

import {
  recoveryNeedsReview,
  replayCatalogGraph,
  resumeCatalogGraph,
  RunAuthorityLostError,
  runCatalogGraph,
  TransitionAlreadyCommittedError,
  TransitionProtocolError,
  type ApprovalEngine,
  type ApprovalId,
  type AuthorityLossReason,
  type Checkpoint,
  type Checkpointer,
  type FencedCheckpointer,
  type GraphDefinition,
  type HostNodeBinding,
  type NativePersistence,
  type NativeTransition as Proposal,
  type RequestApprovalParams,
  type RunCatalogGraphOptions,
  type RunEvent,
  type RunId,
  type TransitionCursor as Cursor,
  type TransitionReceipt as Receipt,
  type TransitionResult as Decision
} from "./index.js";

type Reader = Pick<ApprovalEngine, "getById">;
type Commit = FencedCheckpointer["commitTransition"];

const root = "protected-root" as RunId;
const steps = {
  first: "action",
  review: "human-gate",
  send: "action",
  finalReview: "human-gate"
} as const;

const flow = (...ids: (keyof typeof steps)[]): GraphDefinition =>
  ({
    id: "protected-flow",
    name: "protected-flow",
    version: "1",
    channels: { marker: { type: "string", reducer: "replace" } },
    nodes: ids.map((id) => ({ id, type: steps[id], label: id })),
    edges: ids
      .slice(1)
      .map((id, i) => ({ id: `edge-${i}`, from: ids[i], to: id, type: "default" })),
    entryNodeId: ids[0]
  }) as unknown as GraphDefinition;

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
}

function barrier<T>(name: string) {
  const arrived = deferred<T>();
  const released = deferred<void>();
  return {
    arrived: arrived.promise,
    async hold(value: T) {
      arrived.resolve(value);
      await released.promise;
    },
    reach(invocation: Promise<unknown>) {
      return Promise.race([
        arrived.promise,
        invocation.then(
          () => Promise.reject(new Error(`${name}: native invocation returned before the barrier`)),
          (cause: unknown) =>
            Promise.reject(
              new Error(`${name}: native invocation rejected before the barrier`, { cause })
            )
        )
      ]);
    },
    release: () => released.resolve()
  };
}

// Simulated host storage. A record is the transaction's only publication point.
function host(rootRunId = root, children: RunId[] = []) {
  const records: {
    proposal: Proposal;
    receipt: Receipt;
    events: readonly RunEvent[];
    gates: Proposal["gates"];
  }[] = [];
  const targets = new Map<RunId, Receipt>();
  const approved = new Set<ApprovalId>();
  const commands: RunEvent[] = [];
  let revision = 0;
  let epoch = 1;
  let control = "control-1";
  let now = 0;
  let activeTime = 0;
  let deadline = 10;
  const cursor = (target: RunId): Cursor => ({
    rootControlRevision: control,
    targetRevision: targets.get(target)?.cursor.targetRevision ?? null
  });
  const reader: Reader = {
    getById: vi.fn(async (id: ApprovalId) => {
      const gate = records.flatMap(({ gates }) => gates).find((gate) => gate.id === id);
      if (!gate) return undefined;
      return {
        ...gate.request,
        id,
        createdAt: new Date(0),
        ...(approved.has(id)
          ? { status: "approved" as const, resolvedBy: "reviewer", resolvedAt: new Date(0) }
          : { status: "pending" as const })
      };
    })
  };
  const publishTarget = (checkpoint: Checkpoint): Receipt => {
    const receipt = {
      cursor: { rootControlRevision: control, targetRevision: `revision-${++revision}` },
      checkpoint: structuredClone(checkpoint)
    };
    targets.set(checkpoint.runId, receipt);
    return receipt;
  };
  const commit = (
    proposal: Proposal,
    prepare = () => ({
      checkpoint: proposal.checkpoint,
      events: proposal.events,
      gates: proposal.gates
    })
  ): Decision => {
    const previous = records.find(
      (record) => record.proposal.transitionId === proposal.transitionId
    );
    if (previous) {
      if (!isDeepStrictEqual(previous.proposal, proposal))
        throw new TypeError("receipt payload mismatch");
      return { kind: "alreadyCommitted", ...structuredClone(previous.receipt) };
    }
    if (
      proposal.fence.rootRunId !== rootRunId ||
      (proposal.targetRunId !== rootRunId && !children.includes(proposal.targetRunId))
    ) {
      return { kind: "superseded", reason: "status" };
    }
    if (proposal.fence.epoch !== epoch) return { kind: "superseded", reason: "epoch" };
    if (now >= deadline) return { kind: "superseded", reason: "deadline" };
    if (!isDeepStrictEqual(proposal.expectedRevision, cursor(proposal.targetRunId))) {
      return { kind: "superseded", reason: "revision" };
    }
    if (targets.get(rootRunId)?.checkpoint.graphState.status === "cancelled") {
      return { kind: "superseded", reason: "status" };
    }
    const { checkpoint, events, gates } = prepare();
    const receipt = publishTarget(checkpoint);
    records.push(structuredClone({ proposal, receipt, events, gates }));
    return { kind: "committed", ...structuredClone(receipt) };
  };
  const options = (
    commitTransition: Commit = async (proposal) => commit(proposal),
    checkpoints: NativePersistence["checkpoints"] = "perNode"
  ) => ({
    persistence: {
      fence: { rootRunId, epoch },
      rootCursor: cursor(rootRunId),
      childCursors: Object.fromEntries(
        children.filter((id) => targets.has(id)).map((id) => [id, cursor(id)])
      ),
      checkpoints,
      store: { commitTransition }
    }
  });
  return {
    records,
    commands,
    targets,
    commit,
    options,
    cursor,
    reader,
    approved,
    publishTarget,
    cancel: (checkpoint: Checkpoint) => {
      if (targets.get(rootRunId)?.checkpoint.graphState.status === "cancelled") return;
      control = "control-cancelled";
      publishTarget({
        ...checkpoint,
        graphState: { ...checkpoint.graphState, status: "cancelled" }
      });
      commands.push({
        type: "run_cancelled",
        runId: rootRunId,
        nodeId: checkpoint.graphState.currentNodeId!,
        timestamp: String(now)
      });
    },
    renew: () => {
      deadline += 10;
    },
    takeover: () => {
      epoch++;
      control = "control-takeover";
    },
    changeControl: () => {
      control = "control-edited";
    },
    expire: () => {
      now = deadline;
    },
    advanceBy: (ticks: number) => {
      now += ticks;
      if (targets.get(rootRunId)?.checkpoint.graphState.status === "running") activeTime += ticks;
      return activeTime;
    }
  };
}

type FakeHost = ReturnType<typeof host>;

type StartOptions = NonNullable<Parameters<typeof runCatalogGraph>[1]>;
type ResumeOptions = NonNullable<Parameters<typeof resumeCatalogGraph>[2]>;

const node = (id: string) => ({ id, execute: vi.fn(async () => ({})) });

async function expectAuthorityLost(invocation: Promise<unknown>, reason: AuthorityLossReason) {
  await expect(invocation).rejects.toBeInstanceOf(RunAuthorityLostError);
  await expect(invocation).rejects.toMatchObject({ code: "AILU_RUN_AUTHORITY_LOST", reason });
}

const rootSuspension = (proposal: Proposal) =>
  proposal.targetRunId === root && proposal.checkpoint.graphState.status === "suspended";

const childId = (index: number) => `${root}:each:${index}` as RunId;
const siblings = [childId(0), childId(1)];
const mapGraph = (child: GraphDefinition): GraphDefinition =>
  ({
    id: "protected-map",
    name: "protected-map",
    version: "1",
    channels: {
      items: { type: "json", reducer: "replace", default: [{}, {}] },
      results: { type: "json", reducer: "replace" }
    },
    nodes: [
      {
        id: "each",
        type: "subgraph",
        label: "each",
        subgraphId: child.id,
        inputMapping: {},
        mapSubgraph: { overChannel: "items", joinAt: "results" }
      }
    ],
    edges: [],
    entryNodeId: "each"
  }) as unknown as GraphDefinition;

async function startSuspended(
  store: FakeHost,
  graph: GraphDefinition,
  subgraphs?: GraphDefinition[]
) {
  const result = await runCatalogGraph(graph, { ...store.options(), subgraphs });
  expect(result.status).toBe("suspended");
  const kept = store.targets.get(root)?.checkpoint;
  expect(kept, "protected start did not persist its suspension").toBeDefined();
  expect(kept?.graphState.status).toBe("suspended");
  return kept!;
}

function approveGates(store: FakeHost) {
  for (const { gates } of store.records) {
    for (const { id } of gates) store.approved.add(id);
  }
}

const closing = (events: readonly RunEvent[]) =>
  events.filter(({ type }) =>
    ["run_suspended", "run_completed", "run_failed", "run_cancelled"].includes(type)
  );

function observeCommittedEvents(store: FakeHost) {
  const firstRecord = store.records.length;
  const committed = () => store.records.slice(firstRecord).flatMap(({ events }) => events);
  const observed: RunEvent[] = [];
  const deliveredBeforeCommit: RunEvent[] = [];
  const closingDelivered = deferred<RunEvent>();

  return {
    observed,
    committed,
    deliveredBeforeCommit,
    closingDelivered: closingDelivered.promise,
    onEvent(event: RunEvent) {
      observed.push(event);
      // Capture the storage view at delivery because the SDK isolates observer exceptions.
      if (!committed().some((stored) => isDeepStrictEqual(stored, event))) {
        deliveredBeforeCommit.push(event);
      }
      if (closing([event]).length > 0) closingDelivered.resolve(event);
    }
  };
}

function cancelled(proposal: Proposal) {
  const { checkpoint } = proposal;
  const channels = { ...checkpoint.graphState.channels };
  delete channels.__approvalIds;
  return {
    checkpoint: {
      ...checkpoint,
      graphState: { ...checkpoint.graphState, channels, status: "cancelled" as const }
    },
    events: [
      ...proposal.events.filter((event) => closing([event]).length === 0),
      {
        type: "run_cancelled" as const,
        runId: checkpoint.runId,
        nodeId: checkpoint.graphState.currentNodeId!,
        timestamp: closing(proposal.events)[0]?.timestamp ?? checkpoint.createdAt
      }
    ],
    gates: []
  };
}

describe("native protected persistence (ADR 0061)", () => {
  it.each([
    ["unsafe epoch", "Invalid protected persistence options."],
    ["wrong runId", "Protected persistence fence does not match the run ID."],
    ["root in childCursors", "Invalid protected child cursors."],
    ["mismatched child rootControlRevision", "Invalid protected child cursors."]
  ] as const)("rejects %s before invoking callbacks", async (malformed, message) => {
    const store = host(root, siblings);
    const commit = vi.fn(async (proposal: Proposal) => store.commit(proposal));
    const send = node("send");
    const onEvent = vi.fn();
    const { persistence } = store.options(commit);
    const runId = malformed === "wrong runId" ? childId(0) : root;
    if (malformed === "unsafe epoch") persistence.fence.epoch = Number.MAX_SAFE_INTEGER + 1;
    if (malformed === "root in childCursors") persistence.childCursors[root] = store.cursor(root);
    if (malformed === "mismatched child rootControlRevision") {
      persistence.childCursors[childId(0)] = {
        ...store.cursor(childId(0)),
        rootControlRevision: "control-stale"
      };
    }

    const invocation = runCatalogGraph(flow("send"), {
      persistence,
      runId,
      nodes: [send],
      onEvent
    });
    await expect(invocation).rejects.toBeInstanceOf(TransitionProtocolError);
    await expect(invocation).rejects.toMatchObject({ code: "AILU_TRANSITION_PROTOCOL", message });
    await flushNativeEvents();
    expect(commit).not.toHaveBeenCalled();
    expect(send.execute).not.toHaveBeenCalled();
    expect(onEvent).not.toHaveBeenCalled();
  });

  it.each(["before", "after"] as const)(
    "start_suspension_heartbeat: publishes a complete suspension with renewal %s commit",
    async (order) => {
      const store = host();
      const wait = barrier<Proposal>("start_suspension_heartbeat");
      const { observed, committed, deliveredBeforeCommit, closingDelivered, onEvent } =
        observeCommittedEvents(store);
      const invocation = runCatalogGraph(flow("review"), {
        ...store.options(async (proposal) => {
          if (proposal.checkpoint.graphState.status === "suspended") await wait.hold(proposal);
          const result = store.commit(proposal);
          if (rootSuspension(proposal) && order === "after") store.renew();
          return result;
        }),
        onEvent
      });

      try {
        const proposed = await wait.reach(invocation);
        expect(proposed.targetRunId).toBe(root);
        expect(proposed.checkpoint.graphState.channels.__approvalIds).toEqual(
          proposed.gates.map(({ id }) => id)
        );
        expect(proposed.gates).toHaveLength(1);
        expect(closing(proposed.events)).toMatchObject([
          { type: "run_suspended", runId: root, nodeId: "review" }
        ]);
        expect(store.records.map(({ receipt }) => receipt.checkpoint.graphState.status)).toEqual([
          "running"
        ]);
        expect(store.records.flatMap(({ proposal }) => proposal.gates)).toEqual([]);
        expect(closing(store.records.flatMap(({ proposal }) => proposal.events))).toEqual([]);
        await flushNativeEvents();
        expect(closing(observed)).toEqual([]);
        if (order === "before") store.renew();
        wait.release();

        const result = await invocation;
        expect(result.usedRustEngine).toBe(true);
        expect(result.status).toBe("suspended");
        expect(result.state).toEqual(store.records.at(-1)?.receipt.checkpoint.graphState);
        expect(store.records.at(-1)?.proposal.gates).toEqual(proposed.gates);
        expect(await closingDelivered).toEqual(closing(proposed.events)[0]);
        await flushNativeEvents();
        expect(observed).toEqual(committed());
        expect(deliveredBeforeCommit).toEqual([]);
      } finally {
        wait.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each(["perNode", "entryAndOutcome"] as const)(
    "commits a call that needs a review as one transition, and resumes the same call (%s)",
    async (checkpoints) => {
      const store = host();
      const execute = vi.fn<HostNodeBinding["execute"]>(async () => ({}));
      execute.mockResolvedValueOnce(recoveryNeedsReview({ callNumber: 1 }));
      const nodes = [{ id: "send", execute }];
      const stopped = await runCatalogGraph(flow("send"), {
        ...store.options(undefined, checkpoints),
        nodes
      });
      const last = store.records.at(-1);
      expect(last?.receipt.checkpoint.graphState).toEqual(stopped.state);
      expect(last?.gates).toEqual([]);
      expect(closing(store.records.flatMap(({ events }) => events))).toMatchObject([
        { type: "run_suspended", runId: root, nodeId: "send", reason: "recovery_needs_review" }
      ]);

      const done = await resumeCatalogGraph(flow("send"), stopped.state, {
        ...store.options(undefined, checkpoints),
        approvalEngine: store.reader,
        nodes
      });
      expect(done.status).toBe("completed");
      expect(execute.mock.calls[1]).toEqual(execute.mock.calls[0]);
    }
  );

  it("commits the feedback and a stable successor under the resume fence", async () => {
    const graph = flow("first", "review", "send");
    graph.nodes[1]!.producer = graph.nodes[0]!.id;
    const store = host();
    const checkpoint = await startSuspended(store, graph);
    const [gate] = store.records.flatMap((record) => record.gates);
    const result = await resumeCatalogGraph(graph, checkpoint.graphState, {
      ...store.options(),
      approvalEngine: {
        async getById(id) {
          const original = await store.reader.getById(id);
          return (
            original && {
              ...original,
              status: "changes_requested",
              resolvedBy: "reviewer",
              changeRequest: "shorter"
            }
          );
        }
      }
    });
    expect(result.status).toBe("suspended");
    const revision = store.records.find((r) =>
      r.events.some((e) => e.type === "approval_changes_requested")
    );
    expect(revision?.proposal.checkpoint.graphState.channels.humanFeedback).toBe("shorter");
    expect(store.records.at(-1)?.gates).toMatchObject([
      { id: gate!.id + ":revision", request: { changeRound: 1, supersedesApprovalId: gate!.id } }
    ]);
  });

  it.each(["before", "after"] as const)(
    "resume_suspension_heartbeat: publishes the next wait with renewal %s commit",
    async (order) => {
      const graph = flow("review", "first", "finalReview");
      const store = host();
      const checkpoint = await startSuspended(store, graph);
      approveGates(store);
      const oldIds = checkpoint.graphState.channels.__approvalIds;
      const wait = barrier<Proposal>("resume_suspension_heartbeat");
      const { observed, committed, deliveredBeforeCommit, closingDelivered, onEvent } =
        observeCommittedEvents(store);
      const invocation = resumeCatalogGraph(graph, checkpoint.graphState, {
        ...store.options(async (proposal) => {
          if (rootSuspension(proposal)) await wait.hold(proposal);
          const result = store.commit(proposal);
          if (rootSuspension(proposal) && order === "after") store.renew();
          return result;
        }),
        approvalEngine: store.reader,
        onEvent
      });

      try {
        const proposed = await wait.reach(invocation);
        expect(proposed.gates).toHaveLength(1);
        expect(proposed.checkpoint.graphState.channels.__approvalIds).not.toEqual(oldIds);
        await flushNativeEvents();
        expect(closing(observed)).toEqual([]);
        expect(store.records.flatMap(({ proposal }) => proposal.gates)).toHaveLength(1);
        expect(
          store.records.flatMap(({ events }) => events).filter(({ type }) => type === "run_resumed")
        ).toHaveLength(1);
        expect(closing(proposed.events)).toMatchObject([
          { type: "run_suspended", nodeId: "finalReview" }
        ]);
        if (order === "before") store.renew();
        wait.release();
        const result = await invocation;
        expect(result.state).toEqual(store.targets.get(root)?.checkpoint.graphState);
        expect(result.state.channels.__approvalIds).toEqual(proposed.gates.map(({ id }) => id));
        expect(await closingDelivered).toEqual(closing(proposed.events)[0]);
        await flushNativeEvents();
        expect(observed).toEqual(committed());
        expect(deliveredBeforeCommit).toEqual([]);
        expect(store.reader.getById).toHaveBeenCalledTimes(1);
      } finally {
        wait.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each([
    ["old_epoch_after_takeover", "takeover", "epoch"],
    ["deadline_expires_in_lock_wait", "expire", "deadline"]
  ] as const)(
    "%s: refuses an entry while the host write waits",
    async (name, intervene, reason) => {
      const store = host();
      const lock = barrier<Proposal>(name);
      const send = node("send");
      const { observed, deliveredBeforeCommit, onEvent } = observeCommittedEvents(store);
      const invocation = runCatalogGraph(flow("send"), {
        ...store.options(async (proposal) => {
          await lock.hold(proposal);
          return store.commit(proposal);
        }),
        nodes: [send],
        onEvent
      });
      try {
        await lock.reach(invocation);
        await flushNativeEvents();
        expect(observed).toEqual([]);
        expect(send.execute).not.toHaveBeenCalled();
        store[intervene]();
        lock.release();
        await expectAuthorityLost(invocation, reason);
        await flushNativeEvents();
        expect(store.records).toEqual([]);
        expect(deliveredBeforeCommit).toEqual([]);
        expect(observed).toEqual([]);
        expect(send.execute).not.toHaveBeenCalled();
      } finally {
        lock.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it("same_epoch_competing_edit / stale_resume_release_same_checkpoint_id: retains the winning edit", async () => {
    const graph = flow("review", "send");
    const store = host();
    const checkpoint = await startSuspended(store, graph);
    approveGates(store);
    const approvalRead = barrier<ApprovalId>("stale_resume_release_same_checkpoint_id");
    const entry = barrier<Proposal>("same_epoch_competing_edit");
    const send = node("send");
    const { observed, deliveredBeforeCommit, onEvent } = observeCommittedEvents(store);
    const options = store.options(async (proposal) => {
      await entry.hold(proposal);
      return store.commit(proposal);
    });
    const readCursor = structuredClone(options.persistence.rootCursor);
    const invocation = resumeCatalogGraph(graph, checkpoint.graphState, {
      ...options,
      approvalEngine: {
        getById: async (id) => {
          await approvalRead.hold(id);
          return store.reader.getById(id);
        }
      },
      nodes: [send],
      onEvent
    });
    try {
      await approvalRead.reach(invocation);
      await flushNativeEvents();
      expect(observed).toEqual([]);
      const edit = (marker: string) => ({
        ...checkpoint,
        graphState: {
          ...checkpoint.graphState,
          channels: { ...checkpoint.graphState.channels, marker }
        }
      });
      // Two host commands use the same authorized read, preserving checkpoint identity.
      const competing = (marker: string) =>
        isDeepStrictEqual(readCursor, store.cursor(root)) && store.publishTarget(edit(marker));
      expect(competing("winner")).toBeTruthy();
      expect(competing("loser")).toBe(false);
      // A caller can refresh its own object during the approval read.
      Object.assign(options.persistence.rootCursor, store.cursor(root));
      approvalRead.release();
      const proposal = await entry.reach(invocation);
      expect(proposal.expectedRevision).toEqual(readCursor);
      await flushNativeEvents();
      expect(observed).toEqual([]);
      entry.release();
      await expectAuthorityLost(invocation, "revision");
      await flushNativeEvents();
      expect(deliveredBeforeCommit).toEqual([]);
      expect(store.targets.get(root)?.checkpoint).toEqual(edit("winner"));
      expect(send.execute).not.toHaveBeenCalled();
      expect(observed).toEqual([]);
    } finally {
      approvalRead.release();
      entry.release();
      await invocation.catch(() => undefined);
    }
  });

  it.each(["lost_ack_exact_retry", "historical_receipt_after_takeover"] as const)(
    "%s: surfaces the receipt and stops at reconciliation",
    async (name) => {
      const store = host();
      const wait = barrier<Proposal>(name);
      const send = node("send");
      const observed: RunEvent[] = [];
      const acknowledgedEntryDelivered = deferred<void>();
      const historical = name === "historical_receipt_after_takeover";
      let recovered: Decision | undefined;
      const callback = vi.fn(async (proposal: Proposal) => {
        const accepted = store.commit(proposal);
        expect(accepted.kind).toBe("committed");
        if (!historical && !rootSuspension(proposal)) return accepted;
        await wait.hold(proposal);
        recovered = store.commit(structuredClone(proposal));
        return recovered;
      });
      const invocation = runCatalogGraph(historical ? flow("send") : flow("review", "send"), {
        ...store.options(callback),
        nodes: [send],
        onEvent: (event) => {
          observed.push(event);
          if (isDeepStrictEqual(event, store.records[0]?.events.at(-1))) {
            acknowledgedEntryDelivered.resolve();
          }
        }
      });
      try {
        const original = await wait.reach(invocation);
        if (historical) store.takeover();
        expect(send.execute).not.toHaveBeenCalled();
        const acknowledgedEvents = historical ? [] : store.records[0]!.events;
        if (acknowledgedEvents.length > 0) await acknowledgedEntryDelivered.promise;
        await flushNativeEvents();
        expect(observed).toEqual(acknowledgedEvents);
        wait.release();
        await expect(invocation).rejects.toBeInstanceOf(TransitionAlreadyCommittedError);
        await expect(invocation).rejects.toMatchObject({
          code: "AILU_TRANSITION_ALREADY_COMMITTED"
        });
        await expect(invocation).rejects.toHaveProperty("receipt", store.records.at(-1)!.receipt);
        await invocation.catch((error: unknown) => {
          expect(Object.hasOwn(JSON.parse(JSON.stringify(error)), "receipt")).toBe(false);
        });
        await flushNativeEvents();
        expect(recovered).toMatchObject({
          kind: "alreadyCommitted",
          checkpoint: original.checkpoint
        });
        expect(callback).toHaveBeenCalledTimes(historical ? 1 : 2);
        expect(store.records).toHaveLength(historical ? 1 : 2);
        expect(send.execute).not.toHaveBeenCalled();
        expect(observed).toEqual(acknowledgedEvents);
        expect(closing(observed)).toEqual([]);
        if (historical) expect(observed).toEqual([]);
        else {
          expect(store.records.flatMap(({ gates }) => gates)).toEqual(original.gates);
          expect(store.records.flatMap(({ gates }) => gates)).toHaveLength(1);
          expect(closing(store.records.flatMap(({ events }) => events))).toHaveLength(1);
        }
        expect(() =>
          store.commit({
            ...original,
            events: [{ type: "run_failed", runId: root, error: "changed", timestamp: "0" }]
          })
        ).toThrow("receipt payload mismatch");
      } finally {
        wait.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each(["missing", "invalid", "pending", "mismatched"] as const)(
    "protected_resume_missing_reader: refuses a %s approval reader or decision",
    async (condition) => {
      const graph = flow("review", "send");
      const request: RequestApprovalParams = {
        runId: root,
        nodeId: "review" as RequestApprovalParams["nodeId"],
        requestedBy: "review",
        subject: { description: "gate:review" }
      };
      const start = await runCatalogGraph(graph, { runId: root });
      const id = "gate-seeded" as ApprovalId;
      const state = {
        ...start.state,
        channels: { ...start.state.channels, __approvalIds: [id] }
      };
      const store = host();
      const save = vi.fn(async (proposal: Proposal) => store.commit(proposal));
      const send = node("send");
      const onEvent = vi.fn();
      const getById = vi.fn(async () => ({
        ...request,
        createdAt: new Date(0),
        ...(condition === "mismatched"
          ? {
              id: "another-gate" as ApprovalId,
              status: "approved" as const,
              resolvedBy: "reviewer",
              resolvedAt: new Date(0)
            }
          : { id, status: "pending" as const })
      }));
      const options = { ...store.options(save), nodes: [send], onEvent };
      const readerOptions =
        condition === "missing"
          ? options
          : { ...options, approvalEngine: condition === "invalid" ? {} : { getById } };
      const invocation = resumeCatalogGraph(graph, state, readerOptions as ResumeOptions);
      if (condition === "pending" || condition === "mismatched") {
        await expect(invocation).rejects.toMatchObject({ name: "ApprovalNotGrantedError" });
        expect(getById).toHaveBeenCalledWith(id);
      } else {
        await expect(invocation).rejects.toMatchObject({
          name: "TransitionProtocolError",
          code: "AILU_TRANSITION_PROTOCOL",
          message: "Protected resume requires an approvalEngine.getById reader."
        });
        expect(getById).not.toHaveBeenCalled();
      }
      expect(save).not.toHaveBeenCalled();
      expect(onEvent).not.toHaveBeenCalled();
      expect(send.execute).not.toHaveBeenCalled();
    }
  );

  it.each(["journal_failure", "second_gate_rollback"] as const)(
    "%s: leaves the prior checkpoint visible and submits the suspension once",
    async (name) => {
      const child = flow("review");
      const store = host(root, siblings);
      const failure = new Error(name);
      const observed: RunEvent[] = [];
      const callback = vi.fn(async (proposal: Proposal) => {
        if (!rootSuspension(proposal)) return store.commit(proposal);
        expect(proposal.gates.map(({ request }) => request.runId)).toEqual(siblings);
        return store.commit(proposal, () => {
          const gates = proposal.gates.map((gate, index) => {
            if (index === 1 && name === "second_gate_rollback") throw failure;
            return gate;
          });
          const events = proposal.events.map((event) => {
            if (event.type === "run_suspended") throw failure;
            return event;
          });
          return { checkpoint: proposal.checkpoint, gates, events };
        });
      });
      const invocation = runCatalogGraph(mapGraph(child), {
        ...store.options(callback, "entryAndOutcome"),
        subgraphs: [child],
        onEvent: (event) => observed.push(event)
      });
      await expect(invocation).rejects.toMatchObject({
        name: "TransitionStorageError",
        code: "AILU_TRANSITION_STORAGE",
        message: expect.stringContaining(name)
      });
      await flushNativeEvents();
      expect(callback).toHaveBeenCalledTimes(2);
      expect(store.records).toHaveLength(1);
      expect(store.targets.get(root)?.checkpoint.graphState.status).toBe("running");
      expect(store.records.flatMap(({ gates }) => gates)).toEqual([]);
      expect(closing(observed)).toEqual([]);
    }
  );

  it.each([
    ["siblings", undefined],
    ["root control change", "revision"],
    ["unregistered child targets", "status"]
  ] as const)(
    "sibling_targets / root_control_change: respects target authority with %s",
    async (scenario, reason) => {
      const child = flow("first");
      const store = host(root, scenario === "unregistered child targets" ? [] : siblings);
      const left = barrier<Proposal>("sibling_targets:left");
      const right = barrier<Proposal>("sibling_targets:right");
      const attempts: Decision[] = [];
      const invocation = runCatalogGraph(mapGraph(child), {
        ...store.options(async (proposal) => {
          if (proposal.expectedRevision.targetRevision === null) {
            if (proposal.targetRunId === childId(0)) await left.hold(proposal);
            if (proposal.targetRunId === childId(1)) await right.hold(proposal);
          }
          const result = store.commit(proposal);
          if (proposal.targetRunId !== root) attempts.push(result);
          return result;
        }),
        subgraphs: [child]
      });
      try {
        const [leftProposal, rightProposal] = await Promise.all([
          left.reach(invocation),
          right.reach(invocation)
        ]);
        expect(leftProposal.expectedRevision).toEqual(rightProposal.expectedRevision);
        expect(leftProposal.fence).toEqual(rightProposal.fence);
        expect(store.targets.size).toBe(1);
        // Membership is checked by the host; a prefix alone grants no storage scope.
        const outsider = `${root}:each:outside` as RunId;
        expect(
          store.commit({
            ...leftProposal,
            targetRunId: outsider,
            checkpoint: {
              ...leftProposal.checkpoint,
              runId: outsider
            },
            transitionId: "outside"
          })
        ).toEqual({ kind: "superseded", reason: "status" });
        if (scenario === "root control change") store.changeControl();
        left.release();
        right.release();
        if (reason !== undefined) {
          await expectAuthorityLost(invocation, reason);
          expect(attempts).toEqual(Array(2).fill({ kind: "superseded", reason }));
          expect(store.records.map(({ proposal }) => proposal.targetRunId)).toEqual([root]);
        } else {
          await expect(invocation).resolves.toMatchObject({ status: "completed" });
          expect(siblings.map((id) => store.targets.get(id)?.checkpoint.graphState.status)).toEqual(
            ["completed", "completed"]
          );
          expect(attempts.length).toBeGreaterThanOrEqual(4);
          expect(attempts.every(({ kind }) => kind === "committed")).toBe(true);
        }
      } finally {
        left.release();
        right.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each(["current cursor", "mode change", "missing cursor"] as const)(
    "child_target_after_redrive: uses the existing child target with %s",
    async (variant) => {
      const child = flow("first");
      const graph = mapGraph(child);
      const store = host(root, siblings);
      const start = runCatalogGraph(graph, {
        ...store.options(async (proposal) => {
          if (
            proposal.targetRunId === root &&
            proposal.checkpoint.graphState.status === "completed"
          ) {
            throw new Error("process lost before parent outcome");
          }
          return store.commit(proposal);
        }),
        subgraphs: [child]
      });
      await expect(start).rejects.toMatchObject({
        name: "TransitionStorageError",
        code: "AILU_TRANSITION_STORAGE",
        message: expect.stringContaining("process lost before parent outcome")
      });
      const prior = store.targets.get(root)!.checkpoint;
      expect(prior.graphState.status).toBe("running");
      const childCursor = store.cursor(childId(0));
      expect(childCursor.targetRevision).not.toBeNull();
      const before = store.records.length;
      const options = store.options();
      if (variant === "missing cursor") delete options.persistence.childCursors[childId(0)];
      if (variant === "mode change") {
        await expect(
          resumeCatalogGraph(graph, prior.graphState, {
            ...store.options(undefined, "entryAndOutcome"),
            subgraphs: [child],
            approvalEngine: store.reader
          })
        ).resolves.toMatchObject({ status: "completed" });
        expect(store.records.slice(before).map(({ proposal }) => proposal.targetRunId)).toEqual([
          root,
          root
        ]);
        expect(store.cursor(childId(0))).toEqual(childCursor);
        // A later authorized per-node redrive still needs the old durable child revision.
        store.publishTarget(prior);
      }
      const redrive = resumeCatalogGraph(graph, prior.graphState, {
        ...store.options(),
        ...(variant === "missing cursor" ? options : {}),
        subgraphs: [child],
        approvalEngine: store.reader
      });
      if (variant === "missing cursor") {
        await expectAuthorityLost(redrive, "revision");
        expect(store.cursor(childId(0))).toEqual(childCursor);
      } else {
        await expect(redrive).resolves.toMatchObject({ status: "completed" });
        const childEntry = store.records
          .slice(before)
          .find(({ proposal }) => proposal.targetRunId === childId(0));
        expect(childEntry?.proposal.expectedRevision).toEqual(childCursor);
        expect(store.cursor(childId(0))).not.toEqual(childCursor);
      }
    }
  );

  it.each(["perNode", "entryAndOutcome"] as const)(
    "checkpoint mode %s retains the child wait and publishes its gates only at the root",
    async (mode) => {
      const child = flow("first", "review");
      const store = host(root, siblings);
      const wait = barrier<Proposal>(`child_suspension:${mode}`);
      const graph = mapGraph(child);
      const invocation = runCatalogGraph(graph, {
        ...store.options(async (proposal) => {
          if (rootSuspension(proposal)) await wait.hold(proposal);
          return store.commit(proposal);
        }, mode),
        subgraphs: [child]
      });
      try {
        const proposal = await wait.reach(invocation);
        expect(proposal.gates.map(({ request }) => request.runId)).toEqual(siblings);
        expect(
          proposal.gates.every(
            ({ request }) =>
              "description" in request.subject &&
              request.subject.description === `gate:${request.runId}:review`
          )
        ).toBe(true);
        const waits = closing(proposal.events);
        expect(waits.at(-1)).toMatchObject({ type: "run_suspended", runId: root });
        expect(
          waits
            .slice(0, -1)
            .map(({ runId }) => runId)
            .sort()
        ).toEqual(siblings);
        expect(store.records.flatMap(({ gates }) => gates)).toEqual([]);
        expect(closing(store.records.flatMap(({ events }) => events))).toEqual([]);
        expect(store.targets.size).toBe(mode === "perNode" ? 3 : 1);
        const childWrites = store.records.filter(({ proposal }) => proposal.targetRunId !== root);
        for (const id of siblings) {
          expect(
            childWrites
              .filter(({ proposal }) => proposal.targetRunId === id)
              .map(({ receipt }) => receipt.checkpoint.graphState.status)
          ).toEqual(mode === "perNode" ? ["running", "running", "suspended"] : []);
        }
        wait.release();
        const result = await invocation;
        expect(result.state.channels.__approvalIds).toEqual(proposal.gates.map(({ id }) => id));
        expect(result.state.channels.__subgraphStates).toHaveProperty([childId(0)]);
        const allEvents = store.records.flatMap(({ events }) => events);
        for (const id of [...siblings, root]) {
          const lifecycle = allEvents.filter(({ runId }) => runId === id);
          expect(lifecycle.at(-1)?.type).toBe("run_suspended");
          expect(lifecycle.filter(({ type }) => type === "run_suspended")).toHaveLength(1);
        }
      } finally {
        wait.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each(["replacement", "separate command"] as const)(
    "cancel_at_suspension: %s wins without publishing the losing wait",
    async (winner) => {
      const store = host();
      const wait = barrier<Proposal>("cancel_at_suspension");
      const { observed, committed, deliveredBeforeCommit, closingDelivered, onEvent } =
        observeCommittedEvents(store);
      const send = node("send");
      const invocation = runCatalogGraph(flow("review", "send"), {
        ...store.options(async (proposal) => {
          if (!rootSuspension(proposal)) return store.commit(proposal);
          await wait.hold(proposal);
          return winner === "replacement"
            ? store.commit(proposal, () => cancelled(proposal))
            : store.commit(proposal);
        }),
        nodes: [send],
        onEvent
      });
      try {
        const proposed = await wait.reach(invocation);
        const running = store.targets.get(root)!.checkpoint;
        if (winner === "separate command") store.cancel(running);
        wait.release();
        if (winner === "replacement") {
          const result = await invocation;
          expect(result.status).toBe("cancelled");
          expect(result.state).toEqual(cancelled(proposed).checkpoint.graphState);
          expect(await closingDelivered).toMatchObject({ type: "run_cancelled", runId: root });
          await flushNativeEvents();
          expect(observed).toEqual(committed());
        } else {
          await expectAuthorityLost(invocation, "revision");
          expect(store.targets.get(root)?.checkpoint.id).toBe(running.id);
          await flushNativeEvents();
          expect(closing(observed)).toEqual([]);
        }
        expect(deliveredBeforeCommit).toEqual([]);
        expect(store.records.flatMap(({ gates }) => gates)).toEqual([]);
        expect(
          closing([...store.records.flatMap(({ events }) => events), ...store.commands])
        ).toMatchObject([{ type: "run_cancelled", nodeId: "review" }]);
        expect(send.execute).not.toHaveBeenCalled();
      } finally {
        wait.release();
        await invocation.catch(() => undefined);
      }
    }
  );

  it.each(["completed", "descendant"] as const)(
    "safe_cancel_replacement: refuses a cancellation acknowledgement for %s",
    async (outcome) => {
      const child = flow("review");
      const graph = outcome === "completed" ? flow("send") : mapGraph(child);
      const store = host(root, siblings);
      const observed: RunEvent[] = [];
      const callback = vi.fn(async (proposal: Proposal): Promise<Decision> => {
        if (proposal.checkpoint.graphState.status === "running") return store.commit(proposal);
        // Deliberately malformed acknowledgement, leaving the authorized running entry in place.
        return {
          kind: "committed",
          cursor: { ...store.cursor(root), targetRevision: "revision-fresh" },
          checkpoint: cancelled(proposal).checkpoint
        };
      });
      const invocation = runCatalogGraph(graph, {
        ...store.options(callback, "entryAndOutcome"),
        subgraphs: [child],
        onEvent: (event) => observed.push(event)
      });
      await expect(invocation).rejects.toMatchObject({
        name: "TransitionProtocolError",
        code: "AILU_TRANSITION_PROTOCOL",
        message: expect.stringContaining("receipt changed the checkpoint")
      });
      await flushNativeEvents();
      expect(callback).toHaveBeenCalledTimes(2);
      expect(store.targets.get(root)?.checkpoint.graphState.status).toBe("running");
      expect(closing(observed)).toEqual([]);
    }
  );

  it("safe_cancel_replacement: a separately cancelled child wait still requires its committed grants", async () => {
    const child = flow("review");
    const graph = mapGraph(child);
    const store = host(root, siblings);
    const suspended = await startSuspended(store, graph, [child]);
    const state = { ...suspended.graphState, status: "cancelled" as const };
    store.cancel(suspended);
    const commit = vi.fn(async (proposal: Proposal) => store.commit(proposal));
    const onEvent = vi.fn();
    await expect(
      resumeCatalogGraph(graph, state, {
        ...store.options(commit),
        subgraphs: [child],
        approvalEngine: store.reader,
        onEvent
      })
    ).rejects.toMatchObject({ name: "ApprovalNotGrantedError" });
    expect(store.reader.getById).toHaveBeenCalled();
    expect(commit).not.toHaveBeenCalled();
    expect(onEvent).not.toHaveBeenCalled();
  });

  it("late_notify_failure: preserves simulated host cancellation and existing gates", async () => {
    const store = host();
    const send = node("send");
    const notification = barrier<RunEvent>("late_notify_failure");
    const failure = new Error("notification transport down");
    const notifySuspension = vi.fn(async (event: RunEvent) => {
      await notification.hold(event);
      throw failure;
    });
    const commit = vi.fn(async (proposal: Proposal) => store.commit(proposal));
    const observer = observeCommittedEvents(store);
    const invocation = runCatalogGraph(flow("review", "send"), {
      ...store.options(commit),
      nodes: [send],
      onEvent: (event) => {
        observer.onEvent(event);
        if (event.type === "run_suspended") return notifySuspension(event);
      }
    });
    // The native invocation can settle before the fire-and-forget event reaches JS.
    void invocation.catch(() => undefined);
    try {
      const event = await notification.arrived;
      const suspension = store.records.at(-1)!;
      expect(closing(suspension.events)).toEqual([event]);
      const gates = structuredClone(suspension.gates);
      expect(gates).toHaveLength(1);
      expect(commit).toHaveBeenCalledTimes(2);

      store.cancel(suspension.receipt.checkpoint);
      const cancellation = structuredClone(store.targets.get(root));
      expect(cancellation?.checkpoint.graphState.status).toBe("cancelled");
      const recordsAtCancellation = structuredClone(store.records);
      const commandsAtCancellation = structuredClone(store.commands);

      notification.release();
      await expect(notifySuspension.mock.results[0]?.value).rejects.toBe(failure);
      const result = await invocation;
      await flushNativeEvents();
      expect(result.usedRustEngine).toBe(true);
      expect(result.status).toBe("suspended");
      expect(result.state).toEqual(suspension.receipt.checkpoint.graphState);
      expect(store.targets.get(root)).toEqual(cancellation);
      expect(store.records).toEqual(recordsAtCancellation);
      expect(store.commands).toEqual(commandsAtCancellation);
      expect(store.records.flatMap(({ gates }) => gates)).toEqual(gates);
      expect(
        closing([...store.records.flatMap(({ events }) => events), ...store.commands])
      ).toEqual([
        event,
        expect.objectContaining({ type: "run_cancelled", runId: root, nodeId: "review" })
      ]);
      expect(observer.observed).toEqual(observer.committed());
      expect(observer.deliveredBeforeCommit).toEqual([]);
      expect(notifySuspension).toHaveBeenCalledExactlyOnceWith(event);
      expect(commit).toHaveBeenCalledTimes(2);
      expect(send.execute).not.toHaveBeenCalled();
    } finally {
      notification.release();
      await invocation.catch(() => undefined);
    }
  });

  it("legacy_and_invocation_isolation: a legacy invocation finishes while protected entry is held", async () => {
    const store = host();
    const entry = barrier<Proposal>("legacy_and_invocation_isolation");
    const protectedNode = node("send");
    const legacyNode = node("send");
    const save = vi.fn<Checkpointer["save"]>(async () => {});
    const graph = flow("send");
    const invocation = runCatalogGraph(graph, {
      ...store.options(async (proposal) => {
        if (proposal.expectedRevision.targetRevision === null) await entry.hold(proposal);
        return store.commit(proposal);
      }),
      nodes: [protectedNode]
    });
    try {
      await entry.reach(invocation);
      await expect(
        runCatalogGraph(graph, {
          runId: "legacy" as RunId,
          checkpointer: { save },
          nodes: [legacyNode]
        })
      ).resolves.toMatchObject({ status: "completed" });
      expect(legacyNode.execute).toHaveBeenCalledTimes(1);
      expect(save.mock.calls.map(([checkpoint]) => checkpoint.runId)).toEqual(["legacy", "legacy"]);
      expect(store.records).toEqual([]);
      expect(protectedNode.execute).not.toHaveBeenCalled();
      entry.release();
      await expect(invocation).resolves.toMatchObject({ status: "completed" });
      expect(protectedNode.execute).toHaveBeenCalledTimes(1);
      expect(save).toHaveBeenCalledTimes(2);
    } finally {
      entry.release();
      await invocation.catch(() => undefined);
    }
  });

  it("legacy_and_invocation_isolation: rejects mixed persistence options before callbacks", async () => {
    const store = host();
    const commit = vi.fn(async (proposal: Proposal) => store.commit(proposal));
    const save = vi.fn(async () => {});
    const send = node("send");
    const onEvent = vi.fn();
    const protectedOptions = store.options(commit);
    const legacyOptions = { checkpointer: { save }, nodes: [send], onEvent };
    const readerOptions = { ...protectedOptions, approvalEngine: store.reader };
    const mixed = { ...protectedOptions, ...legacyOptions };
    expectTypeOf(protectedOptions).toExtend<StartOptions>();
    expectTypeOf(legacyOptions).toExtend<RunCatalogGraphOptions>();
    expectTypeOf(mixed).not.toExtend<StartOptions>();
    expectTypeOf(readerOptions).toExtend<ResumeOptions>();
    expectTypeOf(legacyOptions).toExtend<ResumeOptions>();
    expectTypeOf(protectedOptions).not.toExtend<ResumeOptions>();
    expectTypeOf({ ...mixed, approvalEngine: store.reader }).not.toExtend<ResumeOptions>();
    // Exercise runtime validation as an untyped caller could.
    await expect(
      runCatalogGraph(flow("send"), mixed as unknown as Parameters<typeof runCatalogGraph>[1])
    ).rejects.toMatchObject({
      name: "TransitionProtocolError",
      code: "AILU_TRANSITION_PROTOCOL",
      message: "persistence and checkpointer are mutually exclusive."
    });
    expect(commit).not.toHaveBeenCalled();
    expect(save).not.toHaveBeenCalled();
    expect(send.execute).not.toHaveBeenCalled();
    expect(onEvent).not.toHaveBeenCalled();
  });

  it("elapsed_time_and_replay_roles: a host wait adds no engine ticks and replay writes nothing", async () => {
    vi.stubEnv("AILU_LLM_RECORD", "1");
    const graph = flow("first", "review");
    const store = host();
    const wait = barrier<Proposal>("elapsed_time_and_replay_roles");
    const commits = vi.fn(async (proposal: Proposal) => {
      if (rootSuspension(proposal)) await wait.hold(proposal);
      return store.commit(proposal);
    });
    const invocation = runCatalogGraph(graph, {
      ...store.options(commits, "entryAndOutcome"),
      runId: root
    });
    try {
      await wait.reach(invocation);
      expect(store.advanceBy(4)).toBe(4);
      store.renew();
      wait.release();
      const recorded = await invocation;
      const legacy = await runCatalogGraph(graph);
      expect(recorded.replayJournal).toBeDefined();
      expect(legacy.replayJournal).toBeDefined();
      expect(JSON.parse(recorded.replayJournal!).clock).toHaveLength(
        JSON.parse(legacy.replayJournal!).clock.length
      );
      expect(store.advanceBy(15)).toBe(4);
      store.expire();
      const entry = store.records[0]!.receipt.checkpoint;
      const replayed = await replayCatalogGraph(
        graph,
        recorded.entryState!,
        entry.id,
        recorded.replayJournal!
      );
      expect(replayed.status).toBe("suspended");
      expect(replayed.state.runId).not.toBe(root);
      expect(commits).toHaveBeenCalledTimes(2);
      expect(store.reader.getById).not.toHaveBeenCalled();
      expect(store.targets.get(root)?.checkpoint.graphState).toEqual(recorded.state);

      const fork = host("live-fork" as RunId);
      await expect(
        runCatalogGraph(graph, { ...fork.options(), runId: "live-fork" as RunId })
      ).resolves.toMatchObject({
        state: { runId: "live-fork" }
      });
      expect(store.records).toHaveLength(2);
    } finally {
      wait.release();
      await invocation.catch(() => undefined);
      vi.unstubAllEnvs();
    }
  });

  it("child_target_after_redrive: a cycle revisits the same child under its latest target revision", async () => {
    const child = flow("first");
    const mapped = mapGraph(child);
    const graph = {
      ...mapped,
      recursionLimit: 10,
      nodes: [...mapped.nodes, ...flow("review").nodes],
      edges: [
        { id: "park", from: "each", to: "review", type: "default" },
        { id: "loop", from: "review", to: "each", type: "default" }
      ]
    } as unknown as GraphDefinition;
    const store = host(root, siblings);
    const suspended = await startSuspended(store, graph, [child]);
    approveGates(store);
    const expected = store.cursor(childId(0));
    const priorCount = store.records.length;
    expect(expected.targetRevision).not.toBeNull();
    await expect(
      resumeCatalogGraph(graph, suspended.graphState, {
        ...store.options(),
        approvalEngine: store.reader,
        subgraphs: [child]
      })
    ).resolves.toMatchObject({ status: "suspended" });
    expect(
      store.records.slice(priorCount).find(({ proposal }) => proposal.targetRunId === childId(0))
        ?.proposal.expectedRevision
    ).toEqual(expected);
  });

  it("legacy_and_invocation_isolation: a legacy-only addon refuses protected work", async () => {
    const nativeModule = await import("node:module");
    const requireNative = nativeModule.createRequire(import.meta.url);
    const legacy = requireNative("@ailu-ai/napi") as Record<string, unknown>;
    // Keep actual N-API functions while emulating an installed addon with only legacy exports.
    const legacyExports = [
      "engineRun",
      "engineResume",
      "engineApproveAndResume",
      "engineSignal",
      "engineSpecFromCatalog",
      "engineCatalogApprovalPlan",
      "engineCatalogApprovalsToCheck",
      "engineCatalogResumeProblems"
    ];
    vi.resetModules();
    vi.doMock("node:module", () => ({
      ...nativeModule,
      createRequire: (url: string) => {
        const requireOther = nativeModule.createRequire(url);
        return (name: string) =>
          name === "@ailu-ai/napi"
            ? Object.fromEntries(legacyExports.map((key) => [key, legacy[key]]))
            : requireOther(name);
      }
    }));
    try {
      const sdk = await import("./index.js");
      const graph = flow("send");
      await expect(sdk.runCatalogGraph(graph)).resolves.toMatchObject({ usedRustEngine: true });
      const send = node("send");
      const onEvent = vi.fn();
      const store = host();
      const commit = vi.fn(async (proposal: Proposal) => store.commit(proposal));
      await expect(
        sdk.runCatalogGraph(graph, {
          ...store.options(commit),
          nodes: [send],
          onEvent
        })
      ).rejects.toMatchObject({
        name: "ProtectedPersistenceUnavailableError",
        code: "AILU_PROTECTED_PERSISTENCE_UNAVAILABLE",
        message: "The installed @ailu-ai/napi addon does not support protected persistence."
      });
      expect(commit).not.toHaveBeenCalled();
      expect(send.execute).not.toHaveBeenCalled();
      expect(onEvent).not.toHaveBeenCalled();
    } finally {
      vi.doUnmock("node:module");
      vi.resetModules();
    }
  });
});
