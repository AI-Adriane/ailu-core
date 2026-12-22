import { describe, expect, it } from "vitest";

import { InMemoryObservabilityBus } from "./in-memory-observability-bus.js";
import type { Metric, ObservabilityEvent } from "./types.js";

const metric = (name: string): Metric => ({
  name,
  value: 1,
  unit: "ms",
  tags: {},
  timestamp: new Date(0)
});

describe("InMemoryObservabilityBus", () => {
  it("delivers each emitted event, unchanged and in order, to every subscriber", () => {
    const bus = new InMemoryObservabilityBus();
    const calls: string[] = [];
    const seen: ObservabilityEvent[] = [];
    const first = metric("first");
    const second = metric("second");

    bus.subscribe(() => calls.push("a"));
    bus.subscribe(() => calls.push("b"));
    bus.subscribe((event) => seen.push(event));

    bus.emit(first);
    bus.emit(second);

    expect(calls).toEqual(["a", "b", "a", "b"]);
    expect(seen).toHaveLength(2);
    expect(seen[0]).toBe(first);
    expect(seen[1]).toBe(second);
  });

  it("does nothing when nobody is subscribed", () => {
    const bus = new InMemoryObservabilityBus();

    expect(() => bus.emit(metric("lonely"))).not.toThrow();
  });

  it("stops delivery to the unsubscribed handler only", () => {
    const bus = new InMemoryObservabilityBus();
    const kept: ObservabilityEvent[] = [];
    const dropped: ObservabilityEvent[] = [];
    const before = metric("before");
    const after = metric("after");

    bus.subscribe((event) => kept.push(event));
    const unsubscribe = bus.subscribe((event) => dropped.push(event));

    bus.emit(before);
    unsubscribe();
    // A second call is harmless.
    unsubscribe();
    bus.emit(after);

    expect(kept).toEqual([before, after]);
    expect(dropped).toEqual([before]);
  });

  it("does not deliver events emitted before a handler subscribed", () => {
    const bus = new InMemoryObservabilityBus();
    const seen: ObservabilityEvent[] = [];
    const late = metric("late");

    bus.emit(metric("early"));
    bus.subscribe((event) => seen.push(event));
    bus.emit(late);

    expect(seen).toEqual([late]);
  });
});
