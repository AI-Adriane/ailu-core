import { describe, expect, it } from "vitest";

import * as contracts from "./index.js";

/** One schema or value each module of the package must put on the public entry point. */
const exportsByModule = {
  admin: "LlmProviderSchema",
  "error-envelope": "ErrorEnvelopeSchema",
  connectors: "ConnectorProviderDtoSchema",
  graphs: "GraphDtoSchema",
  runs: "RunDtoSchema",
  artifacts: "ArtifactDtoSchema",
  approvals: "ApprovalDtoSchema",
  events: "RunEventDtoSchema",
  registries: "NodeTypesDtoSchema",
  eval: "EvalDatasetDtoSchema",
  observability: "TraceDtoSchema",
  fleet: "FleetSummaryDtoSchema",
  tenant: "TenantDtoSchema",
  catalog: "CatalogDtoSchema",
  compliance: "ComplianceRiskSchema",
  knowledge: "KbDocumentDtoSchema",
  skills: "SkillFrontmatterDtoSchema",
  "fs-policy": "FsPolicyDtoSchema",
  fs: "FileContentDtoSchema",
  "node-metadata": "AgentNodeMetadataSchema",
  pii: "PiiLevelSchema",
  principal: "PrincipalDtoSchema",
  router: "RouterDecisionDtoSchema",
  search: "SearchHitDtoSchema"
} as const;

describe("@ailu-ai/contracts exports", () => {
  it("exposes contract modules", () => {
    expect(contracts).toBeTypeOf("object");
    expect(Object.keys(contracts).length).toBeGreaterThan(0);
  });

  it.each(Object.entries(exportsByModule))("re-exports the %s module as %s", (_module, name) => {
    expect(contracts).toHaveProperty(name);
  });
});
