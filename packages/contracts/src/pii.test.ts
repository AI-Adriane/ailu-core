import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { PiiLevelSchema, PiiRedactBatchResultDtoSchema, SetPiiPolicyDtoSchema } from "./pii.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("pii contracts", () => {
  it("names the four policy levels, off included", () => {
    expect([...PiiLevelSchema.options].sort()).toEqual(["off", "detect", "redact", "block"].sort());
  });

  it("takes a detection threshold from 0 to 1 inclusive", () => {
    for (const threshold of [0, 1]) {
      expect(SetPiiPolicyDtoSchema.parse({ threshold }).threshold).toBe(threshold);
    }
    expect(issues(SetPiiPolicyDtoSchema, { threshold: 1.01 })).toEqual(["threshold:too_big"]);
    expect(issues(SetPiiPolicyDtoSchema, { threshold: -0.01 })).toEqual(["threshold:too_small"]);
  });

  it("leaves a field the owner did not send out of a policy update", () => {
    expect(SetPiiPolicyDtoSchema.parse({})).toEqual({});
  });

  it("always says whether a redaction batch was blocked", () => {
    expect(PiiRedactBatchResultDtoSchema.parse({ texts: ["a"], blocked: false })).toEqual({
      texts: ["a"],
      blocked: false
    });
    expect(issues(PiiRedactBatchResultDtoSchema, { texts: ["a"] })).toEqual([
      "blocked:invalid_type"
    ]);
  });
});
