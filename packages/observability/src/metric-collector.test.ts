import { afterEach, describe, expect, it, vi } from "vitest";

import { InMemoryMetricCollector } from "./in-memory-metric-collector.js";

describe("InMemoryMetricCollector", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("records metrics with timestamp", () => {
    const collector = new InMemoryMetricCollector();

    collector.record({
      name: "runtime.duration",
      value: 120,
      unit: "ms",
      tags: { runId: "run-1" }
    });

    const metrics = collector.query("runtime.duration");
    expect(metrics).toHaveLength(1);
    expect(metrics[0]?.timestamp).toBeInstanceOf(Date);
  });

  it("queries by name and tags", () => {
    const collector = new InMemoryMetricCollector();
    collector.record({
      name: "runtime.duration",
      value: 120,
      unit: "ms",
      tags: { runId: "run-1", nodeId: "A" }
    });
    collector.record({
      name: "runtime.duration",
      value: 220,
      unit: "ms",
      tags: { runId: "run-2", nodeId: "B" }
    });
    collector.record({
      name: "tokens.prompt",
      value: 42,
      unit: "count",
      tags: { runId: "run-1" }
    });

    const run1Duration = collector.query("runtime.duration", { runId: "run-1" });
    const run2Duration = collector.query("runtime.duration", { runId: "run-2" });
    const allDuration = collector.query("runtime.duration");

    expect(run1Duration).toHaveLength(1);
    expect(run2Duration).toHaveLength(1);
    expect(allDuration).toHaveLength(2);
  });

  it("stamps each metric with the time it was recorded and keeps its fields", () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-01-02T03:04:05.000Z"));
    const collector = new InMemoryMetricCollector();
    const input = { name: "runtime.duration", value: 120, unit: "ms", tags: { runId: "run-1" } };

    collector.record(input);

    expect(collector.query("runtime.duration")).toEqual([
      { ...input, timestamp: new Date("2026-01-02T03:04:05.000Z") }
    ]);
    expect(input).not.toHaveProperty("timestamp");
  });

  it("returns metrics in recording order and matches the name exactly", () => {
    const collector = new InMemoryMetricCollector();
    for (const value of [3, 1, 2]) {
      collector.record({ name: "m", value, unit: "ms", tags: {} });
    }
    collector.record({ name: "m.sub", value: 9, unit: "ms", tags: {} });

    expect(collector.query("m").map((metric) => metric.value)).toEqual([3, 1, 2]);
    expect(collector.query("unknown")).toEqual([]);
    expect(collector.query("M")).toEqual([]);
    expect(collector.query("unknown", { runId: "run-1" })).toEqual([]);
  });

  it("requires every queried tag to match, and an empty tag filter matches all", () => {
    const collector = new InMemoryMetricCollector();
    collector.record({ name: "m", value: 1, unit: "ms", tags: { runId: "run-1", nodeId: "A" } });
    collector.record({ name: "m", value: 2, unit: "ms", tags: { runId: "run-1", nodeId: "B" } });
    collector.record({ name: "m", value: 3, unit: "ms", tags: {} });

    const both = collector.query("m", { runId: "run-1", nodeId: "A" });
    const oneWrong = collector.query("m", { runId: "run-1", nodeId: "Z" });
    const missingKey = collector.query("m", { region: "eu" });
    const otherCase = collector.query("m", { runId: "RUN-1" });

    expect(both.map((metric) => metric.value)).toEqual([1]);
    expect(oneWrong).toEqual([]);
    expect(missingKey).toEqual([]);
    expect(otherCase).toEqual([]);
    expect(collector.query("m", {}).map((metric) => metric.value)).toEqual([1, 2, 3]);
  });
});
