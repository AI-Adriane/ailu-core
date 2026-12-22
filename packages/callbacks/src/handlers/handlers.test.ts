import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { InMemoryCallbackManager } from "../manager.js";
import type { CallbackEvent } from "../types.js";
import { ConsoleCallbackHandler, MetricsCallbackHandler, NullCallbackHandler } from "./index.js";

const base = { runId: "run-1", timestamp: "2026-01-01T00:00:00.000Z" };

const everyEvent: CallbackEvent[] = [
  { ...base, type: "onLLMStart", input: {} },
  { ...base, type: "onLLMToken", token: "t" },
  { ...base, type: "onLLMEnd", output: {} },
  { ...base, type: "onLLMError", error: "e" },
  { ...base, type: "onToolStart", tool: "x", input: {} },
  { ...base, type: "onToolEnd", tool: "x", output: {} },
  { ...base, type: "onToolError", tool: "x", error: "e" },
  { ...base, type: "onNodeStart", input: {} },
  { ...base, type: "onNodeEnd", output: {} },
  { ...base, type: "onNodeError", error: "e" },
  { ...base, type: "onChainStart", input: {} },
  { ...base, type: "onChainEnd", output: {} },
  { ...base, type: "onChainError", error: "e" },
  { ...base, type: "onAgentAction", action: "a" },
  { ...base, type: "onAgentFinish", result: {} }
];

describe("MetricsCallbackHandler", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000);
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const chainStart = (runId: string) =>
    ({ ...base, runId, type: "onChainStart", input: {} }) as const;
  const chainEnd = (runId: string) => ({ ...base, runId, type: "onChainEnd", output: {} }) as const;

  it("counts node and chain events and records chain duration through the manager", async () => {
    const metrics = new MetricsCallbackHandler();
    const manager = new InMemoryCallbackManager([metrics]);

    await manager.emit(chainStart(base.runId));
    await manager.emit({ ...base, type: "onNodeStart", input: {} });
    vi.advanceTimersByTime(250);
    await manager.emit({ ...base, type: "onNodeEnd", output: {} });
    await manager.emit(chainEnd(base.runId));

    expect(Object.fromEntries(metrics.counts)).toEqual({
      onChainStart: 1,
      onNodeStart: 1,
      onNodeEnd: 1,
      onChainEnd: 1
    });
    expect(metrics.durationsMs.get(base.runId)).toEqual([250]);
  });

  it("counts each counted event type under its own name", async () => {
    const metrics = new MetricsCallbackHandler();
    expect(metrics.counts.size).toBe(0);

    await metrics.onChainStart(chainStart("a"));
    await metrics.onChainEnd(chainEnd("a"));
    await metrics.onNodeStart();
    await metrics.onNodeStart();
    await metrics.onNodeEnd();
    await metrics.onNodeError();
    await metrics.onNodeError();
    await metrics.onNodeError();

    expect(Object.fromEntries(metrics.counts)).toEqual({
      onChainStart: 1,
      onChainEnd: 1,
      onNodeStart: 2,
      onNodeEnd: 1,
      onNodeError: 3
    });
  });

  it("records the elapsed milliseconds between a chain start and its end", async () => {
    const metrics = new MetricsCallbackHandler();
    await metrics.onChainStart(chainStart("a"));
    vi.advanceTimersByTime(250);
    await metrics.onChainEnd(chainEnd("a"));
    expect(metrics.durationsMs.get("a")).toEqual([250]);
  });

  it("records no duration for a chain end without a start, but still counts it", async () => {
    const metrics = new MetricsCallbackHandler();
    await metrics.onChainEnd(chainEnd("ghost"));
    expect(metrics.durationsMs.size).toBe(0);
    expect(metrics.counts.get("onChainEnd")).toBe(1);
  });

  it("measures each run from its own start when runs interleave", async () => {
    const metrics = new MetricsCallbackHandler();
    await metrics.onChainStart(chainStart("a"));
    vi.advanceTimersByTime(100);
    await metrics.onChainStart(chainStart("b"));
    vi.advanceTimersByTime(200);
    await metrics.onChainEnd(chainEnd("a"));
    vi.advanceTimersByTime(100);
    await metrics.onChainEnd(chainEnd("b"));
    expect(metrics.durationsMs.get("a")).toEqual([300]);
    expect(metrics.durationsMs.get("b")).toEqual([300]);
  });

  it("appends a second duration when a run restarts", async () => {
    const metrics = new MetricsCallbackHandler();
    await metrics.onChainStart(chainStart("a"));
    vi.advanceTimersByTime(100);
    await metrics.onChainEnd(chainEnd("a"));
    await metrics.onChainStart(chainStart("a"));
    vi.advanceTimersByTime(40);
    await metrics.onChainEnd(chainEnd("a"));
    expect(metrics.durationsMs.get("a")).toEqual([100, 40]);
  });
});

describe("ConsoleCallbackHandler", () => {
  it("logs every event type with its type name and the event", async () => {
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);
    try {
      const manager = new InMemoryCallbackManager([new ConsoleCallbackHandler()]);
      for (const event of everyEvent) {
        await manager.emit(event);
      }
      expect(log).toHaveBeenCalledTimes(everyEvent.length);
      everyEvent.forEach((event, index) => {
        expect(log.mock.calls[index]?.[0]).toBe(`[callback] ${event.type}`);
        expect(log.mock.calls[index]?.[1]).toMatchObject(event);
      });
    } finally {
      log.mockRestore();
    }
  });
});

describe("NullCallbackHandler", () => {
  it("reacts to no event and prints nothing", async () => {
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);
    try {
      const handler = new NullCallbackHandler();
      expect(Object.getOwnPropertyNames(handler)).toEqual([]);
      expect(Object.getOwnPropertyNames(NullCallbackHandler.prototype)).toEqual(["constructor"]);
      const manager = new InMemoryCallbackManager([handler]);
      for (const event of everyEvent) {
        await manager.emit(event);
      }
      expect(log).not.toHaveBeenCalled();
    } finally {
      log.mockRestore();
    }
  });
});
