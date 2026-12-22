import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { EvalScoreDtoSchema, ExperimentDtoSchema } from "./eval.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("eval contracts", () => {
  it("weighs a score between 0 and 1 inclusive", () => {
    for (const weight of [0, 1]) {
      expect(EvalScoreDtoSchema.parse({ metric: "f1", value: 0.5, weight }).weight).toBe(weight);
    }
    expect(issues(EvalScoreDtoSchema, { metric: "f1", value: 0.5, weight: 1.01 })).toEqual([
      "weight:too_big"
    ]);
    expect(issues(EvalScoreDtoSchema, { metric: "f1", value: 0.5, weight: -0.01 })).toEqual([
      "weight:too_small"
    ]);
  });

  it.each(["queued", "running", "completed", "failed"])("accepts a %s experiment", (status) => {
    const experiment = {
      id: "e",
      name: "n",
      datasetId: "d",
      model: "m",
      status,
      createdAt: "2026-01-01T00:00:00.000Z"
    };
    expect(ExperimentDtoSchema.parse(experiment)).toEqual(experiment);
  });
});

describe("eval score metric", () => {
  it("names the metric it scores", () => {
    expect(issues(EvalScoreDtoSchema, { metric: "", value: 1 })).toEqual(["metric:too_small"]);
  });
});
