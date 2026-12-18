import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { ArtifactDtoSchema } from "./artifacts.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("artifact contract", () => {
  const artifact = {
    runId: "r",
    name: "report.md",
    contentType: "text/markdown",
    content: "# hi",
    createdAt: "2026-01-01T00:00:00.000Z"
  };

  it("keeps an artifact through a parse", () => {
    expect(ArtifactDtoSchema.parse(artifact)).toEqual(artifact);
  });

  it("refuses an artifact with no name or no content type", () => {
    expect(issues(ArtifactDtoSchema, { ...artifact, name: "" })).toEqual(["name:too_small"]);
    expect(issues(ArtifactDtoSchema, { ...artifact, contentType: "" })).toEqual([
      "contentType:too_small"
    ]);
  });
});
