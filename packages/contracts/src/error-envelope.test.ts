import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { ErrorEnvelopeSchema } from "./error-envelope.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("error envelope", () => {
  it("carries a code, a message and optionally the path that failed", () => {
    const envelope = { code: "bad_request", message: "nope", path: "body.name" };
    expect(ErrorEnvelopeSchema.parse(envelope)).toEqual(envelope);
    expect(ErrorEnvelopeSchema.parse({ code: "bad_request", message: "nope" })).toEqual({
      code: "bad_request",
      message: "nope"
    });
  });

  it("refuses an empty code and an empty path", () => {
    expect(issues(ErrorEnvelopeSchema, { code: "", message: "nope" })).toEqual(["code:too_small"]);
    expect(issues(ErrorEnvelopeSchema, { code: "c", message: "nope", path: "" })).toEqual([
      "path:too_small"
    ]);
  });
});
