import { describe, expect, it } from "vitest";

import type { ZodTypeAny } from "zod/v3";

import {
  ActivateDtoSchema,
  ActivationResultDtoSchema,
  IngestApiDtoSchema,
  IngestKbDocumentsDtoSchema,
  IngestOkfBundleDtoSchema,
  IngestUrlDtoSchema,
  KbDocumentDtoSchema,
  OkfBundleDtoSchema
} from "./knowledge.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("IngestKbDocumentsDtoSchema (issue #453 — bounded documents array)", () => {
  it("accepts a batch within the 500-document cap", () => {
    const documents = Array.from({ length: 500 }, (_, i) => ({ content: `doc-${i}` }));
    expect(() => IngestKbDocumentsDtoSchema.parse({ documents })).not.toThrow();
  });

  it("rejects a batch over the 500-document cap", () => {
    const documents = Array.from({ length: 501 }, (_, i) => ({ content: `doc-${i}` }));
    expect(() => IngestKbDocumentsDtoSchema.parse({ documents })).toThrow();
  });

  it("still rejects an empty batch (pre-existing .min(1))", () => {
    expect(() => IngestKbDocumentsDtoSchema.parse({ documents: [] })).toThrow();
  });
});

describe("IngestOkfBundleDtoSchema (issue #453 — bounded files array)", () => {
  it("rejects a bundle over the 500-file cap", () => {
    const files = Array.from({ length: 501 }, (_, i) => ({ path: `f${i}.md`, content: "x" }));
    expect(() => IngestOkfBundleDtoSchema.parse({ files })).toThrow();
  });
});

describe("IngestOkfBundleDtoSchema and OkfBundleDtoSchema", () => {
  it("refuses an ingest bundle without a file, but exports an empty bundle", () => {
    expect(issues(IngestOkfBundleDtoSchema, { files: [] })).toEqual(["files:too_small"]);
    expect(OkfBundleDtoSchema.parse({ files: [] })).toEqual({ files: [] });
  });
});

describe("ActivateDtoSchema", () => {
  const body = { query: "refunds", webhookUrl: "https://example.test/hook" };

  it("takes between 1 and 20 hits", () => {
    expect(ActivateDtoSchema.parse({ ...body, k: 1 }).k).toBe(1);
    expect(ActivateDtoSchema.parse({ ...body, k: 20 }).k).toBe(20);
    expect(issues(ActivateDtoSchema, { ...body, k: 0 })).toEqual(["k:too_small"]);
    expect(issues(ActivateDtoSchema, { ...body, k: 21 })).toEqual(["k:too_big"]);
  });

  it("only pushes to a URL", () => {
    expect(issues(ActivateDtoSchema, { ...body, webhookUrl: "not a url" })).toEqual([
      "webhookUrl:invalid_string"
    ]);
  });

  it("reports a delivery that found no hit", () => {
    const result = { delivered: true, status: 204, hits: 0 };
    expect(ActivationResultDtoSchema.parse(result)).toEqual(result);
  });
});

describe("ingest by URL", () => {
  it("fetches a page or an API only from a URL", () => {
    expect(issues(IngestUrlDtoSchema, { url: "not a url" })).toEqual(["url:invalid_string"]);
    expect(issues(IngestApiDtoSchema, { url: "not a url", contentField: "text" })).toEqual([
      "url:invalid_string"
    ]);
    expect(IngestUrlDtoSchema.parse({ url: "https://example.test/page" }).url).toBe(
      "https://example.test/page"
    );
  });
});

describe("ingest bodies and stored documents refuse empty text where it is the payload", () => {
  it("refuses a document to ingest with no content and an API ingest with no content field", () => {
    expect(issues(IngestKbDocumentsDtoSchema, { documents: [{ content: "" }] })).toEqual([
      "documents.0.content:too_small"
    ]);
    expect(
      issues(IngestApiDtoSchema, { url: "https://example.test/api", contentField: "" })
    ).toEqual(["contentField:too_small"]);
  });

  it("refuses an OKF file with no path", () => {
    expect(issues(IngestOkfBundleDtoSchema, { files: [{ path: "", content: "x" }] })).toEqual([
      "files.0.path:too_small"
    ]);
  });

  it("refuses a stored document with no type, the one required OKF field", () => {
    expect(
      issues(KbDocumentDtoSchema, {
        id: "d",
        namespace: "n",
        content: "c",
        type: "",
        createdAt: "2026-01-01T00:00:00.000Z"
      })
    ).toEqual(["type:too_small"]);
  });
});
