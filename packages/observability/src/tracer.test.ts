import { afterEach, describe, expect, it, vi } from "vitest";

import { InMemoryTracer } from "./in-memory-tracer.js";
import type { SpanId, TraceId } from "./types.js";

describe("InMemoryTracer", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("start/end span updates lifecycle fields", () => {
    const tracer = new InMemoryTracer();
    const span = tracer.startSpan("graph.run", { phase: "start" });

    tracer.endSpan(span.id, "ok");

    const ended = tracer.getSpan(span.id);
    expect(ended).toBeDefined();
    expect(ended?.status).toBe("ok");
    expect(ended?.endedAt).toBeInstanceOf(Date);
  });

  it("supports parent-child spans", () => {
    const tracer = new InMemoryTracer();
    const parent = tracer.startSpan("parent");
    const child = tracer.startSpan("child", { nested: true }, parent.id);

    expect(child.parentSpanId).toBe(parent.id);
    expect(child.traceId).toBe(parent.traceId);
  });

  it("getTrace returns all spans in same trace", () => {
    const tracer = new InMemoryTracer();
    const root = tracer.startSpan("root");
    const child1 = tracer.startSpan("child1", undefined, root.id);
    const child2 = tracer.startSpan("child2", undefined, root.id);
    tracer.startSpan("other-trace");

    const traceSpans = tracer.getTrace(root.traceId);
    const ids = traceSpans.map((span) => span.id);

    expect(ids).toContain(root.id);
    expect(ids).toContain(child1.id);
    expect(ids).toContain(child2.id);
    expect(traceSpans).toHaveLength(3);
  });

  it("starts an open ok span carrying its name, attributes and start time", () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-01-02T03:04:05.000Z"));
    const tracer = new InMemoryTracer();
    const attrs = { phase: "start", retries: 2 };

    const span = tracer.startSpan("graph.run", attrs);

    expect(span.name).toBe("graph.run");
    expect(span.status).toBe("ok");
    expect(span.attributes).toEqual({ phase: "start", retries: 2 });
    expect(span.startedAt).toEqual(new Date("2026-01-02T03:04:05.000Z"));
    expect(span.endedAt).toBeUndefined();
    expect(span.error).toBeUndefined();
    expect(span.parentSpanId).toBeUndefined();
    expect(tracer.getSpan(span.id)).toEqual(span);
  });

  it("defaults attributes to an empty record", () => {
    const tracer = new InMemoryTracer();

    expect(tracer.startSpan("bare").attributes).toEqual({});
  });

  it("mints timestamped, prefixed and unique span and trace ids", () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(1_700_000_000_000);
    const tracer = new InMemoryTracer();

    const spans = Array.from({ length: 50 }, () => tracer.startSpan("s"));

    for (const span of spans) {
      expect(span.id).toMatch(/^span-1700000000000-[a-z0-9]{1,6}$/);
      expect(span.traceId).toMatch(/^trace-1700000000000-[a-z0-9]{1,6}$/);
    }
    expect(new Set(spans.map((span) => span.id)).size).toBe(50);
    expect(new Set(spans.map((span) => span.traceId)).size).toBe(50);
  });

  it("keeps an unknown parent id but starts a new trace", () => {
    const tracer = new InMemoryTracer();
    const ghost = "span-ghost" as SpanId;

    const orphan = tracer.startSpan("orphan", {}, ghost);

    expect(orphan.parentSpanId).toBe(ghost);
    expect(orphan.traceId).toMatch(/^trace-/);
    expect(orphan.traceId).not.toBe(ghost);
    expect(tracer.getTrace(orphan.traceId)).toEqual([orphan]);
  });

  it("stores the end status, error and end time on the span", () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-01-02T03:04:05.000Z"));
    const tracer = new InMemoryTracer();
    const span = tracer.startSpan("graph.run", { phase: "start" });
    vi.setSystemTime(new Date("2026-01-02T03:04:09.000Z"));

    tracer.endSpan(span.id, "error", "boom");

    expect(tracer.getSpan(span.id)).toEqual({
      ...span,
      status: "error",
      error: "boom",
      endedAt: new Date("2026-01-02T03:04:09.000Z")
    });
  });

  it("leaves the span returned by startSpan untouched when it ends", () => {
    const tracer = new InMemoryTracer();
    const span = tracer.startSpan("graph.run");

    tracer.endSpan(span.id, "error", "boom");

    expect(span.status).toBe("ok");
    expect(span.endedAt).toBeUndefined();
    expect(span.error).toBeUndefined();
  });

  it("ignores the end of an unknown span", () => {
    const tracer = new InMemoryTracer();
    const ghost = "span-ghost" as SpanId;

    expect(() => tracer.endSpan(ghost, "error", "boom")).not.toThrow();

    expect(tracer.getSpan(ghost)).toBeUndefined();
  });

  it("replaces the status and error when a span ends again", () => {
    const tracer = new InMemoryTracer();
    const span = tracer.startSpan("graph.run");

    tracer.endSpan(span.id, "error", "boom");
    tracer.endSpan(span.id, "ok");

    const ended = tracer.getSpan(span.id);
    expect(ended?.status).toBe("ok");
    expect(ended?.error).toBeUndefined();
  });

  it("getTrace keeps start order after spans end and ignores other traces", () => {
    const tracer = new InMemoryTracer();
    const root = tracer.startSpan("root");
    const other = tracer.startSpan("other");
    const child = tracer.startSpan("child", {}, root.id);

    tracer.endSpan(root.id, "ok");

    expect(tracer.getTrace(root.traceId).map((span) => span.name)).toEqual(["root", "child"]);
    expect(tracer.getSpan(child.id)?.endedAt).toBeUndefined();
    expect(tracer.getSpan(other.id)?.endedAt).toBeUndefined();
    expect(tracer.getTrace(other.traceId).map((span) => span.id)).toEqual([other.id]);
    expect(tracer.getTrace(child.traceId)).toHaveLength(2);
  });

  it("getTrace returns nothing for an unknown trace", () => {
    const tracer = new InMemoryTracer();
    tracer.startSpan("root");

    expect(tracer.getTrace("trace-ghost" as TraceId)).toEqual([]);
  });
});
