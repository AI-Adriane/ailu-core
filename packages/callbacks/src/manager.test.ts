import { describe, expect, it } from "vitest";

import { InMemoryCallbackManager } from "./manager.js";
import type { CallbackHandler } from "./interfaces.js";

describe("InMemoryCallbackManager", () => {
  it("emit calls matching handler method", async () => {
    const calls: string[] = [];
    const handler: CallbackHandler = {
      onNodeStart: async () => {
        calls.push("onNodeStart");
      }
    };
    const manager = new InMemoryCallbackManager([handler]);
    await manager.emit({
      type: "onNodeStart",
      runId: "run-1",
      timestamp: new Date().toISOString(),
      input: {}
    });
    expect(calls).toEqual(["onNodeStart"]);
  });

  it("child inherits handlers and adds tags/metadata", async () => {
    const seenTags: string[][] = [];
    const seenMetadata: Array<Record<string, unknown> | undefined> = [];
    const handler: CallbackHandler = {
      onChainStart: async (event) => {
        seenTags.push(event.tags ?? []);
        seenMetadata.push(event.metadata);
      }
    };
    const root = new InMemoryCallbackManager([handler], ["root"], { scope: "global" });
    const child = root.createChild(["child"], { unit: "test" });

    await child.emit({
      type: "onChainStart",
      runId: "run-2",
      timestamp: new Date().toISOString(),
      input: {}
    });

    expect(seenTags[0]).toEqual(["root", "child"]);
    expect(seenMetadata[0]).toEqual({ scope: "global", unit: "test" });
  });

  it("handler errors do not break emit", async () => {
    const calls: string[] = [];
    const manager = new InMemoryCallbackManager([
      {
        onNodeEnd: async () => {
          throw new Error("boom");
        }
      },
      {
        onNodeEnd: async () => {
          calls.push("second");
        }
      }
    ]);

    await manager.emit({
      type: "onNodeEnd",
      runId: "run-3",
      timestamp: new Date().toISOString(),
      output: {}
    });

    expect(calls).toEqual(["second"]);
  });

  const nodeStart = (extra: { tags?: string[]; metadata?: Record<string, unknown> } = {}) =>
    ({
      type: "onNodeStart",
      runId: "run-x",
      nodeId: "node-1",
      timestamp: "2026-01-01T00:00:00.000Z",
      input: { q: 1 },
      ...extra
    }) as const;

  const record = (seen: unknown[]): CallbackHandler => ({
    onNodeStart: (event) => {
      seen.push(event);
    }
  });

  const context = (event: unknown) => {
    const { tags, metadata } = event as { tags: unknown; metadata: unknown };
    return { tags, metadata };
  };

  const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

  it("runs handlers one after another in registration order", async () => {
    const log: string[] = [];
    const slow: CallbackHandler = {
      onNodeStart: async () => {
        log.push("slow:start");
        await tick();
        log.push("slow:end");
      }
    };
    const fast: CallbackHandler = {
      onNodeStart: () => {
        log.push("fast");
      }
    };
    await new InMemoryCallbackManager([slow, fast]).emit(nodeStart());
    expect(log).toEqual(["slow:start", "slow:end", "fast"]);
  });

  it("only calls the method that matches the event type", async () => {
    const log: string[] = [];
    const handler: CallbackHandler = {
      onNodeStart: () => {
        log.push("start");
      },
      onNodeEnd: () => {
        log.push("end");
      }
    };
    const manager = new InMemoryCallbackManager([handler]);
    await manager.emit({
      type: "onNodeEnd",
      runId: "r",
      timestamp: "2026-01-01T00:00:00.000Z",
      output: {}
    });
    expect(log).toEqual(["end"]);
  });

  it("skips handlers without a method for the event and still calls the others", async () => {
    const seen: unknown[] = [];
    const manager = new InMemoryCallbackManager([{ onNodeEnd: () => undefined }, record(seen)]);
    await manager.emit(nodeStart());
    expect(seen).toHaveLength(1);
  });

  it("swallows a synchronous handler error and keeps calling later handlers", async () => {
    const seen: unknown[] = [];
    const manager = new InMemoryCallbackManager([
      {
        onNodeStart: () => {
          throw new Error("sync boom");
        }
      },
      record(seen)
    ]);
    await expect(manager.emit(nodeStart())).resolves.toBeUndefined();
    expect(seen).toHaveLength(1);
  });

  it("addHandler appends after the existing handlers", async () => {
    const log: string[] = [];
    const named = (name: string): CallbackHandler => ({
      onNodeStart: () => {
        log.push(name);
      }
    });
    const manager = new InMemoryCallbackManager([named("first")]);
    manager.addHandler(named("second"));
    manager.addHandler(named("third"));
    await manager.emit(nodeStart());
    expect(log).toEqual(["first", "second", "third"]);
  });

  it("removeHandler stops delivery to that handler only", async () => {
    const removedSeen: unknown[] = [];
    const keptSeen: unknown[] = [];
    const removed = record(removedSeen);
    const manager = new InMemoryCallbackManager([removed, record(keptSeen)]);
    manager.removeHandler(removed);
    manager.removeHandler({});
    await manager.emit(nodeStart());
    expect(removedSeen).toHaveLength(0);
    expect(keptSeen).toHaveLength(1);
  });

  it("gives the handler the event with inherited tags first and empty defaults", async () => {
    const seen: unknown[] = [];
    const bare = new InMemoryCallbackManager([record(seen)]);
    await bare.emit(nodeStart());
    expect(seen[0]).toEqual({ ...nodeStart(), tags: [], metadata: {} });

    const seenInherited: unknown[] = [];
    const inherited = new InMemoryCallbackManager([record(seenInherited)], ["a", "b"], { k: 1 });
    await inherited.emit(nodeStart({ tags: ["c"], metadata: { j: 2 } }));
    expect(seenInherited[0]).toEqual({
      ...nodeStart(),
      tags: ["a", "b", "c"],
      metadata: { k: 1, j: 2 }
    });
  });

  it("event metadata overrides inherited metadata for the same key", async () => {
    const seen: unknown[] = [];
    const manager = new InMemoryCallbackManager([record(seen)], [], { k: "inherited", keep: 1 });
    await manager.emit(nodeStart({ metadata: { k: "event" } }));
    expect(context(seen[0])).toEqual({ tags: [], metadata: { k: "event", keep: 1 } });
  });

  it("does not mutate the emitted event", async () => {
    const event = nodeStart({ tags: ["own"], metadata: { own: true } });
    const copy = structuredClone(event);
    const first: unknown[] = [];
    const second: unknown[] = [];
    await new InMemoryCallbackManager([record(first)], ["x"], { x: 1 }).emit(event);
    await new InMemoryCallbackManager([record(second)], ["y"], { y: 1 }).emit(event);
    expect(event).toEqual(copy);
    expect(context(first[0])).toEqual({ tags: ["x", "own"], metadata: { x: 1, own: true } });
    expect(context(second[0])).toEqual({ tags: ["y", "own"], metadata: { y: 1, own: true } });
  });

  it("createChild accumulates tags and metadata, nearest scope wins", async () => {
    const seen: unknown[] = [];
    const root = new InMemoryCallbackManager([record(seen)], ["root"], { k: "root", r: 1 });
    const child = root.createChild(["child"], { k: "child", c: 1 });
    const grandchild = child.createChild(["grand"], { k: "grand" });
    await grandchild.emit(nodeStart({ tags: ["event"] }));
    expect(context(seen[0])).toEqual({
      tags: ["root", "child", "grand", "event"],
      metadata: { k: "grand", r: 1, c: 1 }
    });

    await child.emit(nodeStart({ metadata: { k: "event" } }));
    expect(context(seen[1])).toEqual({
      tags: ["root", "child"],
      metadata: { k: "event", r: 1, c: 1 }
    });
  });

  it("createChild without arguments keeps the parent's context and leaves the parent alone", async () => {
    const seen: unknown[] = [];
    const root = new InMemoryCallbackManager([record(seen)], ["root"], { r: 1 });
    const child = root.createChild();
    await child.emit(nodeStart());
    expect(context(seen[0])).toEqual({ tags: ["root"], metadata: { r: 1 } });

    root.createChild(["extra"], { e: 1 });
    await root.emit(nodeStart());
    expect(context(seen[1])).toEqual({ tags: ["root"], metadata: { r: 1 } });
  });

  it("a child is a snapshot: handler changes on either side do not cross over", async () => {
    const parentSeen: unknown[] = [];
    const childSeen: unknown[] = [];
    const lateParentSeen: unknown[] = [];
    const parentHandler = record(parentSeen);
    const root = new InMemoryCallbackManager([parentHandler]);
    const child = root.createChild();

    child.addHandler(record(childSeen));
    root.addHandler(record(lateParentSeen));
    await root.emit(nodeStart());
    await child.emit(nodeStart());
    expect(parentSeen).toHaveLength(2);
    expect(childSeen).toHaveLength(1);
    expect(lateParentSeen).toHaveLength(1);

    child.removeHandler(parentHandler);
    await root.emit(nodeStart());
    await child.emit(nodeStart());
    expect(parentSeen).toHaveLength(3);
  });
});
