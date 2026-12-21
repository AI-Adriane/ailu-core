import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  CreateRunDtoSchema,
  InterruptRunDtoSchema,
  ListRunsQueryDtoSchema,
  PatchRunStateDtoSchema,
  RESERVED_PATCH_CHANNELS,
  RunDtoSchema,
  RunListDtoSchema,
  RunSummaryDtoSchema
} from "./runs.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The patch-run-state contract gates the `PATCH /runs/:id/state` boundary. A client
 * may write ordinary channels, but never the reserved governance channels
 * (`__approvedTools` / `__approvalIds`) — writing those directly would be a
 * self-approval back door (forge an unlock, or erase the pending ids the resume gate
 * reads). The schema rejects such a patch so it surfaces as a 400/422, not a silent
 * state mutation.
 */
describe("@ailu-ai/contracts — PatchRunStateDtoSchema reserved-channel gate", () => {
  it.each(["humanFeedback", "__gateRevision"])("rejects a patch to %s", (key) => {
    expect(PatchRunStateDtoSchema.safeParse({ patch: { [key]: "forged" } }).success).toBe(false);
  });

  it("accepts a patch of ordinary channels", () => {
    const result = PatchRunStateDtoSchema.safeParse({
      patch: { draft: "hello", count: 3 },
      resumeFrom: "node-a"
    });
    expect(result.success).toBe(true);
  });

  it("rejects a patch that writes __approvedTools", () => {
    const result = PatchRunStateDtoSchema.safeParse({
      patch: { __approvedTools: ["refund"] }
    });
    expect(result.success).toBe(false);
    if (!result.success) {
      expect(result.error.issues[0]?.message).toContain("__approvedTools");
    }
  });

  it("rejects a patch that writes __approvalIds", () => {
    const result = PatchRunStateDtoSchema.safeParse({
      patch: { __approvalIds: [] }
    });
    expect(result.success).toBe(false);
    if (!result.success) {
      expect(result.error.issues[0]?.message).toContain("__approvalIds");
    }
  });

  it("rejects a patch that mixes a reserved channel with ordinary ones", () => {
    const result = PatchRunStateDtoSchema.safeParse({
      patch: { draft: "ok", __approvedTools: ["wire"] }
    });
    expect(result.success).toBe(false);
  });

  it("names all reserved governance channels", () => {
    expect([...RESERVED_PATCH_CHANNELS]).toEqual([
      "__approvedTools",
      "__approvalIds",
      "__gateRevision",
      "humanFeedback"
    ]);
  });
});

/**
 * ADR 0044 — `cancelled` is a first-class terminal run status on the wire. A control plane that
 * stops a run must be able to say so WITHOUT lying: not "failed" (nothing malfunctioned) and not
 * "rejected" (no gate was refused). These tests pin that the published contract accepts it
 * everywhere a status appears, since the whole point is that the distinction survives the API
 * boundary.
 */
describe("@ailu-ai/contracts — cancelled run status", () => {
  const baseRun = {
    id: "graph-support:run:1",
    graphId: "graph-support",
    channels: {},
    version: 3,
    createdAt: "2026-09-16T10:15:00.000Z",
    updatedAt: "2026-09-16T10:15:42.000Z"
  };

  it("accepts a cancelled run on RunDtoSchema", () => {
    const result = RunDtoSchema.safeParse({ ...baseRun, status: "cancelled" });
    expect(result.success).toBe(true);
  });

  it("keeps cancelled distinct from failed and rejected", () => {
    for (const status of ["cancelled", "failed", "rejected"]) {
      expect(RunDtoSchema.safeParse({ ...baseRun, status }).success).toBe(true);
    }
    // A status outside the vocabulary is still refused — the enum did not become a free string.
    expect(RunDtoSchema.safeParse({ ...baseRun, status: "aborted" }).success).toBe(false);
  });

  it("lets the run list be filtered by status=cancelled", () => {
    const result = ListRunsQueryDtoSchema.safeParse({ status: "cancelled" });
    expect(result.success).toBe(true);
  });
});

describe("@ailu-ai/contracts — run list query", () => {
  it("pages 50 runs from offset 0 when the query says nothing", () => {
    expect(ListRunsQueryDtoSchema.parse({})).toEqual({ limit: 50, offset: 0 });
  });

  it("coerces the string parameters an HTTP query carries", () => {
    expect(ListRunsQueryDtoSchema.parse({ limit: "25", offset: "100" })).toEqual({
      limit: 25,
      offset: 100
    });
  });

  it("takes limits from 1 to 200", () => {
    expect(ListRunsQueryDtoSchema.parse({ limit: "1" }).limit).toBe(1);
    expect(ListRunsQueryDtoSchema.parse({ limit: "200" }).limit).toBe(200);
    expect(issues(ListRunsQueryDtoSchema, { limit: "0" })).toEqual(["limit:too_small"]);
    expect(issues(ListRunsQueryDtoSchema, { limit: "201" })).toEqual(["limit:too_big"]);
  });

  it("refuses a negative offset", () => {
    expect(issues(ListRunsQueryDtoSchema, { offset: "-1" })).toEqual(["offset:too_small"]);
  });
});

describe("@ailu-ai/contracts — run request bodies", () => {
  it("starts a run with empty initial data when none is sent", () => {
    expect(CreateRunDtoSchema.parse({ graphId: "g" })).toEqual({ graphId: "g", initialData: {} });
  });

  it("interrupts a node before or after it runs, nothing else", () => {
    expect(InterruptRunDtoSchema.parse({ nodeId: "n", when: "before" }).when).toBe("before");
    expect(InterruptRunDtoSchema.parse({ nodeId: "n", when: "after" }).when).toBe("after");
    expect(issues(InterruptRunDtoSchema, { nodeId: "n", when: "during" })).toEqual([
      "when:invalid_enum_value"
    ]);
  });

  it("lists every reserved channel a patch wrote, in the reserved order", () => {
    const result = PatchRunStateDtoSchema.safeParse({
      patch: { __approvalIds: [], draft: "ok", __approvedTools: [] }
    });
    expect(result.success).toBe(false);
    if (!result.success) {
      expect(result.error.issues).toHaveLength(1);
      expect(result.error.issues[0]).toMatchObject({
        path: ["patch"],
        code: "custom",
        message:
          "patch may not write the reserved governance channel(s): __approvedTools, __approvalIds"
      });
    }
  });
});

describe("@ailu-ai/contracts — run list and counters", () => {
  const timestamps = {
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z"
  };

  it("lists a run that has not reached a node yet, with a null current node", () => {
    const summary = { id: "r", graphId: "g", status: "idle", currentNodeId: null, ...timestamps };
    expect(RunSummaryDtoSchema.parse(summary)).toEqual(summary);
  });

  it("accepts an empty page, a total of 0 and a version of 0", () => {
    const page = { items: [], total: 0, limit: 1, offset: 0 };
    expect(RunListDtoSchema.parse(page)).toEqual(page);
    const run = { id: "r", graphId: "g", status: "idle", channels: {}, version: 0, ...timestamps };
    expect(RunDtoSchema.parse(run).version).toBe(0);
    expect(issues(RunDtoSchema, { ...run, version: -1 })).toEqual(["version:too_small"]);
  });

  it("refuses a page limit of 0", () => {
    expect(issues(RunListDtoSchema, { items: [], total: 0, limit: 0, offset: 0 })).toEqual([
      "limit:too_small"
    ]);
  });
});

describe("@ailu-ai/contracts — patch resume point", () => {
  it("names a node to resume from or none, never an empty name", () => {
    expect(PatchRunStateDtoSchema.parse({ patch: {}, resumeFrom: "n" }).resumeFrom).toBe("n");
    expect(issues(PatchRunStateDtoSchema, { patch: {}, resumeFrom: "" })).toEqual([
      "resumeFrom:too_small"
    ]);
  });
});
