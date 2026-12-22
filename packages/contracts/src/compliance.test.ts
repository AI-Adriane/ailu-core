import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  ComplianceApprovalSchema,
  ComplianceEventSchema,
  ComplianceGraphEntrySchema,
  ComplianceRiskSchema,
  ComplianceTenantReportDtoSchema
} from "./compliance.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("compliance contracts", () => {
  it("names the three risk tiers", () => {
    expect([...ComplianceRiskSchema.options].sort()).toEqual(["minimal", "limited", "high"].sort());
  });

  it("reports an empty graph and a tenant nobody supervised yet", () => {
    const graph = {
      id: "g",
      name: "n",
      nodeCount: 0,
      agentNodes: [],
      hasHumanGate: false,
      risk: "minimal"
    };
    expect(ComplianceGraphEntrySchema.parse(graph)).toEqual(graph);
    const report = {
      tenantId: "t",
      graphs: [],
      providers: [],
      knowledgeBases: [],
      supervision: { totalApprovals: 0, resolved: 0, selfApprovalViolations: 0 },
      generatedAt: "2026-01-01T00:00:00.000Z"
    };
    expect(ComplianceTenantReportDtoSchema.parse(report)).toEqual(report);
  });

  it("counts supervision from 0", () => {
    const base = {
      tenantId: "t",
      graphs: [],
      providers: [],
      knowledgeBases: [],
      generatedAt: "2026-01-01T00:00:00.000Z"
    };
    expect(
      issues(ComplianceTenantReportDtoSchema, {
        ...base,
        supervision: { totalApprovals: 0, resolved: 0, selfApprovalViolations: -1 }
      })
    ).toEqual(["supervision.selfApprovalViolations:too_small"]);
  });

  it("records an event outside any node and an approval nobody resolved yet", () => {
    const event = { seq: 1, type: "run_started", nodeId: null, at: "2026-01-01" };
    expect(ComplianceEventSchema.parse(event)).toEqual(event);
    const approval = {
      id: "a",
      nodeId: "n",
      subject: "gate:n",
      requestedBy: "n",
      resolvedBy: null,
      distinctResolver: false,
      status: "pending",
      resolvedAt: null
    };
    expect(ComplianceApprovalSchema.parse(approval)).toEqual(approval);
  });
});

describe("compliance graph entry", () => {
  it("refuses an entry with no graph id", () => {
    expect(
      issues(ComplianceGraphEntrySchema, {
        id: "",
        name: "n",
        nodeCount: 0,
        agentNodes: [],
        hasHumanGate: false,
        risk: "minimal"
      })
    ).toEqual(["id:too_small"]);
  });
});
