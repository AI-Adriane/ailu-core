import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  SkillCatalogEntryDtoSchema,
  SkillFrontmatterDtoSchema,
  SkillProvenanceDtoSchema,
  SkillResourceDtoSchema,
  SkillSpecDtoSchema
} from "./skills.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

const frontmatter = { name: "triage", version: "1.0.0", description: "Triage a support ticket." };

describe("skill catalog entries", () => {
  const entry = {
    ...frontmatter,
    namespace: "skill:acme:org",
    provenance: {},
    createdAt: "2026-01-01T00:00:00.000Z"
  };

  it("is selectable until a registrar tombstones it", () => {
    expect(SkillCatalogEntryDtoSchema.parse(entry).tombstoned).toBe(false);
    expect(SkillCatalogEntryDtoSchema.parse({ ...entry, tombstoned: true }).tombstoned).toBe(true);
  });
});

describe("skill vocabularies and bounds", () => {
  it.each(["artifact", "kb", "path"])("accepts a %s resource", (kind) => {
    expect(SkillResourceDtoSchema.parse({ kind, ref: "x" })).toEqual({ kind, ref: "x" });
  });

  it("refuses a resource kind outside artifact, kb and path", () => {
    expect(issues(SkillResourceDtoSchema, { kind: "url", ref: "x" })).toEqual([
      "kind:invalid_enum_value"
    ]);
  });

  it.each(["asserted", "verified", "rejected"])("accepts a %s provenance status", (status) => {
    expect(SkillProvenanceDtoSchema.parse({ status })).toEqual({ status });
  });

  it("pins an embedding dimension of 1 or more", () => {
    expect(SkillFrontmatterDtoSchema.parse({ ...frontmatter, embeddingDim: 1 }).embeddingDim).toBe(
      1
    );
    expect(issues(SkillFrontmatterDtoSchema, { ...frontmatter, embeddingDim: 0 })).toEqual([
      "embeddingDim:too_small"
    ]);
  });

  it("requires a version, as the engine's SKILL.md parser does", () => {
    expect(issues(SkillFrontmatterDtoSchema, { ...frontmatter, version: "" })).toEqual([
      "version:too_small"
    ]);
  });

  it("accepts an advisory cap of 0 and refuses a negative one", () => {
    expect(SkillSpecDtoSchema.parse({ namespace: "n", advisoryK: 0 }).advisoryK).toBe(0);
    expect(issues(SkillSpecDtoSchema, { namespace: "n", advisoryK: -1 })).toEqual([
      "advisoryK:too_small"
    ]);
  });
});

describe("skill catalog namespace", () => {
  it("refuses an entry with no namespace", () => {
    expect(
      issues(SkillCatalogEntryDtoSchema, {
        ...frontmatter,
        namespace: "",
        provenance: {},
        createdAt: "2026-01-01T00:00:00.000Z"
      })
    ).toEqual(["namespace:too_small"]);
  });
});
