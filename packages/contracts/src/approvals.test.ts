import { expect, it } from "vitest";
import { ApprovalDtoSchema, RunEventDtoSchema } from "./index.js";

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
