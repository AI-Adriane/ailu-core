import { expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";
import {
  type ApprovalDto,
  ApprovalDtoSchema,
  ApproveApprovalDtoSchema,
  RejectApprovalDtoSchema,
  RunEventDtoSchema
} from "./index.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

it("accepts a 2.11.0 ApprovalDto literal without revision fields", () => {
  const legacy: ApprovalDto = {
    id: "g1",
    runId: "r",
    nodeId: "review",
    requestedBy: "review",
    subject: "gate:review",
    requestedAt: "2026-01-01T00:00:00Z",
    status: "pending"
  };
  expect(ApprovalDtoSchema.parse(legacy)).toEqual(legacy);
  expect(ApprovalDtoSchema.parse({ ...legacy, changeRound: null }).changeRound).toBe(0);
});

it("keeps revision lineage on approvals and only identifiers and round on events", () => {
  const timestamp = "2026-01-01T00:00:00Z";
  const gate = {
    id: "g2",
    runId: "r",
    nodeId: "review",
    requestedBy: "review",
    subject: "gate:review",
    requestedAt: timestamp,
    status: "changes_requested",
    changeRound: 1,
    changeRequest: "shorter",
    supersedesApprovalId: "g1",
    producer: "draft"
  };
  expect(ApprovalDtoSchema.parse(gate)).toEqual(gate);
  const event = {
    type: "approval_changes_requested",
    runId: "r",
    nodeId: "review",
    approvalId: "g2",
    producer: "draft",
    changeRound: 1,
    timestamp
  };
  expect(RunEventDtoSchema.parse({ ...event, comment: "shorter" })).toEqual(event);
});

const pending = {
  id: "g3",
  runId: "r",
  nodeId: "review",
  requestedBy: "review",
  subject: "gate:review",
  requestedAt: "2026-01-01T00:00:00Z",
  status: "pending"
};

it.each([0, 1, 2, 3])("keeps an approval at change round %i", (changeRound) => {
  expect(ApprovalDtoSchema.parse({ ...pending, changeRound }).changeRound).toBe(changeRound);
});

it("refuses a change round below 0 or above the cap of 3", () => {
  expect(issues(ApprovalDtoSchema, { ...pending, changeRound: -1 })).toEqual([
    "changeRound:too_small"
  ]);
  expect(issues(ApprovalDtoSchema, { ...pending, changeRound: 4 })).toEqual([
    "changeRound:too_big"
  ]);
});

it("does not take a resolver from the body of an approve call", () => {
  // The server derives the resolver from the authenticated principal; a forged one must not parse.
  expect(ApproveApprovalDtoSchema.parse({})).toEqual({});
  expect(issues(ApproveApprovalDtoSchema, { resolvedBy: "someone-else" })).toEqual([
    ":unrecognized_keys"
  ]);
});

it("requires a non-empty reason on a reject call", () => {
  expect(RejectApprovalDtoSchema.parse({ reason: "wrong amount" })).toEqual({
    reason: "wrong amount"
  });
  expect(issues(RejectApprovalDtoSchema, { reason: "" })).toEqual(["reason:too_small"]);
  expect(issues(RejectApprovalDtoSchema, {})).toEqual(["reason:invalid_type"]);
});

it("refuses an approval whose requester is empty", () => {
  expect(issues(ApprovalDtoSchema, { ...pending, requestedBy: "" })).toEqual([
    "requestedBy:too_small"
  ]);
});
