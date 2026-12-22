import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { RouterDecisionDtoSchema, SetModelPolicyDtoSchema } from "./router.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("router contracts", () => {
  it("decides for a named namespace", () => {
    const decision = {
      namespace: "n",
      tier: "fast",
      provider: "anthropic",
      model: "m",
      recommended: true,
      pinned: false,
      canRead: true,
      canWrite: false
    };
    expect(RouterDecisionDtoSchema.parse(decision)).toEqual(decision);
    expect(issues(RouterDecisionDtoSchema, { ...decision, namespace: "" })).toEqual([
      "namespace:too_small"
    ]);
  });

  it("pins a provider, a model, both or neither, but never an empty provider", () => {
    expect(SetModelPolicyDtoSchema.parse({})).toEqual({});
    expect(SetModelPolicyDtoSchema.parse({ provider: "anthropic" })).toEqual({
      provider: "anthropic"
    });
    expect(issues(SetModelPolicyDtoSchema, { provider: "" })).toEqual(["provider:too_small"]);
  });
});
