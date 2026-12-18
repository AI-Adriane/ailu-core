import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  FsPermVerbSchema,
  FsPolicyDtoSchema,
  FsResolvedPolicyDtoSchema,
  SetFsPolicyDtoSchema,
  FsPathRuleSchema
} from "./fs-policy.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The fs policy contract is the API↔Studio boundary for the owner-only per-path
 * permission rules (ADR 0024 phase 2d). Verbs are a closed set; a resolved policy
 * carries server-computed capability flags.
 */
describe("@ailu-ai/contracts — fs-policy", () => {
  it("parses a set-policy body with valid rules", () => {
    const body = SetFsPolicyDtoSchema.parse({
      rules: [
        { glob: "scratch/**", verb: "write" },
        { glob: "review/**", verb: "gate" },
        { glob: "secret/**", verb: "deny" }
      ]
    });
    expect(body.rules).toHaveLength(3);
    expect(body.rules[1]?.verb).toBe("gate");
  });

  it("rejects an unknown verb", () => {
    expect(FsPathRuleSchema.safeParse({ glob: "x/**", verb: "execute" }).success).toBe(false);
  });

  it("parses a resolved policy with capability flags", () => {
    const resolved = FsResolvedPolicyDtoSchema.parse({
      path: "review/doc.md",
      verb: "gate",
      canRead: true,
      canWrite: true,
      requiresGate: true
    });
    expect(resolved.requiresGate).toBe(true);
    expect(resolved.canWrite).toBe(true);
  });

  it("names the four verbs, read included", () => {
    expect([...FsPermVerbSchema.options].sort()).toEqual(["deny", "read", "write", "gate"].sort());
  });

  it("makes the server state what a caller can do, never leaving a flag to default", () => {
    expect(issues(FsPolicyDtoSchema, { namespace: "n", rules: [] })).toEqual([
      "canEditPolicy:invalid_type"
    ]);
    expect(
      issues(FsResolvedPolicyDtoSchema, {
        path: "a",
        verb: "read",
        canRead: true,
        canWrite: false
      })
    ).toEqual(["requiresGate:invalid_type"]);
  });
});

describe("fs policy rule glob", () => {
  it("refuses a rule that matches no path because its glob is empty", () => {
    expect(issues(FsPathRuleSchema, { glob: "", verb: "read" })).toEqual(["glob:too_small"]);
  });
});
