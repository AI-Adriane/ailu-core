import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { AlertRuleDtoSchema, MetricDtoSchema, SpanDtoSchema } from "./observability.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("observability contracts", () => {
  it.each(["gt", "gte", "lt", "lte", "eq"])("accepts the %s alert operator", (operator) => {
    const rule = { id: "a", name: "n", metric: "m", operator, threshold: 1, enabled: true };
    expect(AlertRuleDtoSchema.parse(rule)).toEqual(rule);
  });

  it("refuses an alert operator outside the five", () => {
    expect(
      issues(AlertRuleDtoSchema, {
        id: "a",
        name: "n",
        metric: "m",
        operator: "neq",
        threshold: 1,
        enabled: true
      })
    ).toEqual(["operator:invalid_enum_value"]);
  });

  describe("spans", () => {
    const span = {
      id: "s",
      traceId: "t",
      name: "node",
      startedAt: "2026-01-01T00:00:00.000Z",
      status: "ok",
      attributes: {}
    };

    it("accepts an errored span", () => {
      const failed = { ...span, status: "error", error: "boom" };
      expect(SpanDtoSchema.parse(failed)).toEqual(failed);
    });

    it("dates its end like its start", () => {
      expect(issues(SpanDtoSchema, { ...span, endedAt: "later" })).toEqual([
        "endedAt:invalid_string"
      ]);
    });
  });

  it("tags a metric with strings only", () => {
    const metric = { name: "m", value: 1, unit: "ms", timestamp: "2026-01-01T00:00:00.000Z" };
    expect(MetricDtoSchema.parse({ ...metric, tags: { node: "a" } }).tags).toEqual({ node: "a" });
    expect(issues(MetricDtoSchema, { ...metric, tags: { node: 1 } })).toEqual([
      "tags.node:invalid_type"
    ]);
  });
});

describe("observability identifiers", () => {
  it("refuses an empty unit and an empty parent span id", () => {
    expect(
      issues(MetricDtoSchema, {
        name: "m",
        value: 1,
        unit: "",
        tags: {},
        timestamp: "2026-01-01T00:00:00.000Z"
      })
    ).toEqual(["unit:too_small"]);
    expect(
      issues(SpanDtoSchema, {
        id: "s",
        traceId: "t",
        parentSpanId: "",
        name: "node",
        startedAt: "2026-01-01T00:00:00.000Z",
        status: "ok",
        attributes: {}
      })
    ).toEqual(["parentSpanId:too_small"]);
  });
});
