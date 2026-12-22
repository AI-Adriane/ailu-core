import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  ARTIFACT_MEDIA_TYPES,
  EditOpDtoSchema,
  FileContentDtoSchema,
  FileEntryDtoSchema,
  FsBackendRequestDtoSchema,
  FsErrorDtoSchema,
  GrepMatchDtoSchema
} from "./fs.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The external fs backend wire contract (ADR 0024 phase 2e). These schemas mirror the
 * Rust `ailu-fs-backend` types 1:1 — a round-trip here guards the engine↔service
 * boundary (and Studio's rendering of fs content / diffs).
 */
describe("@ailu-ai/contracts — fs (external backend wire)", () => {
  it("parses a FileContent read result", () => {
    const file = FileContentDtoSchema.parse({
      path: "notes.md",
      content: "hi",
      mediaType: "text/markdown",
      version: 2,
      createdAt: "t"
    });
    expect(file.version).toBe(2);
  });

  it("parses the edit-op discriminated union and rejects an unknown op", () => {
    expect(EditOpDtoSchema.parse({ op: "replace", startLine: 1, endLine: 1, text: "x" }).op).toBe(
      "replace"
    );
    expect(EditOpDtoSchema.parse({ op: "insert", afterLine: 0, text: "x" }).op).toBe("insert");
    expect(EditOpDtoSchema.safeParse({ op: "truncate", startLine: 1, endLine: 1 }).success).toBe(
      false
    );
  });

  it("parses a tagged FsError", () => {
    const err = FsErrorDtoSchema.parse({ kind: "notFound", path: "a/b" });
    expect(err.kind).toBe("notFound");
    expect(FsErrorDtoSchema.safeParse({ kind: "bogus" }).success).toBe(false);
  });

  it("accepts a backend request envelope with op-specific args", () => {
    const req = FsBackendRequestDtoSchema.parse({
      op: "write",
      runId: "run-1",
      path: "scratch/a",
      content: "x"
    });
    expect(req.op).toBe("write");
    expect(FsBackendRequestDtoSchema.safeParse({ op: "exec", runId: "r" }).success).toBe(false);
  });
});

describe("@ailu-ai/contracts — fs wire details", () => {
  it("hands the op-specific arguments of a request through untouched", () => {
    const request = {
      op: "edit",
      runId: "run-1",
      path: "scratch/a",
      edits: [{ op: "delete", startLine: 1, endLine: 2 }]
    };
    expect(FsBackendRequestDtoSchema.parse(request)).toEqual(request);
  });

  it.each(["read", "write", "edit", "delete", "rename", "ls", "glob", "grep"])(
    "accepts a %s request",
    (op) => {
      expect(FsBackendRequestDtoSchema.parse({ op, runId: "r" }).op).toBe(op);
    }
  );

  it("names the four media types the artifact store serializes", () => {
    expect([...ARTIFACT_MEDIA_TYPES]).toEqual([
      "application/json",
      "text/plain",
      "text/markdown",
      "application/octet-stream"
    ]);
    for (const mediaType of ARTIFACT_MEDIA_TYPES) {
      const file = { path: "a", content: "c", mediaType, version: 1, createdAt: "t" };
      expect(FileContentDtoSchema.parse(file)).toEqual(file);
    }
    expect(
      issues(FileContentDtoSchema, {
        path: "a",
        content: "c",
        mediaType: "text/html",
        version: 1,
        createdAt: "t"
      })
    ).toEqual(["mediaType:invalid_enum_value"]);
  });

  it("counts versions and line numbers in whole numbers", () => {
    expect(
      issues(FileContentDtoSchema, {
        path: "a",
        content: "c",
        mediaType: "text/plain",
        version: 1.5,
        createdAt: "t"
      })
    ).toEqual(["version:invalid_type"]);
    expect(issues(GrepMatchDtoSchema, { path: "a", lineNumber: 1.5, lineText: "x" })).toEqual([
      "lineNumber:invalid_type"
    ]);
  });

  it("lists a directory without a version", () => {
    expect(FileEntryDtoSchema.parse({ path: "docs", isDir: true })).toEqual({
      path: "docs",
      isDir: true
    });
  });

  it("needs both ends of a deleted line range", () => {
    expect(EditOpDtoSchema.parse({ op: "delete", startLine: 1, endLine: 2 })).toEqual({
      op: "delete",
      startLine: 1,
      endLine: 2
    });
    expect(issues(EditOpDtoSchema, { op: "delete", startLine: 1 })).toEqual([
      "endLine:invalid_type"
    ]);
  });

  it("parses every filesystem error kind with the fields the engine sends", () => {
    const errors = [
      { kind: "notFound", path: "a" },
      { kind: "permissionDenied", action: "write", path: "a" },
      { kind: "invalidPath", reason: "traversal" },
      { kind: "invalidEdit", reason: "out of range" },
      { kind: "notSupported" },
      { kind: "serviceUnavailable", reason: "timeout" },
      { kind: "backend", reason: "boom" }
    ];
    for (const error of errors) {
      expect(FsErrorDtoSchema.parse(error)).toEqual(error);
    }
  });

  it("makes an unavailable service say why, and a denied action say which", () => {
    expect(issues(FsErrorDtoSchema, { kind: "serviceUnavailable" })).toEqual([
      "reason:invalid_type"
    ]);
    expect(issues(FsErrorDtoSchema, { kind: "permissionDenied", path: "a" })).toEqual([
      "action:invalid_type"
    ]);
  });
});
