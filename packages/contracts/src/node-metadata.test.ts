import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  AgentNodeMetadataSchema,
  CatalogNodeMetadataSchema,
  ComponentNodeMetadataSchema,
  MapAgentNodeMetadataSchema,
  readAgentMetadata,
  readComponentMetadata,
  readMapAgentMetadata
} from "./node-metadata.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The agent carrier is the API↔Studio boundary for a persisted agent node. The
 * ADR 0014 (outputStyle/contextBudget) and ADR 0022/0023 (todosChannel) knobs must
 * SURVIVE a parse round-trip — Zod strips unknown keys, so a field missing from the
 * schema would be silently dropped on the catalog/Studio path (the bug this guards).
 */
describe("@ailu-ai/contracts — AgentNodeMetadataSchema", () => {
  it("keeps outputStyle, contextBudget, todosChannel and enableFs through a parse round-trip", () => {
    const carrier = {
      provider: "anthropic",
      toolNames: ["writeTodos"],
      outputChannel: "agentResult",
      outputStyle: "terse" as const,
      contextBudget: 4000,
      todosChannel: "__todos",
      enableFs: true
    };
    const parsed = AgentNodeMetadataSchema.parse(carrier);
    expect(parsed.outputStyle).toBe("terse");
    expect(parsed.contextBudget).toBe(4000);
    expect(parsed.todosChannel).toBe("__todos");
    expect(parsed.enableFs).toBe(true);
  });

  it("reads the carrier off an open metadata bag without dropping the new fields", () => {
    const meta = readAgentMetadata({ agent: { provider: "anthropic", todosChannel: "__todos" } });
    expect(meta?.todosChannel).toBe("__todos");
  });

  it("keeps approvalWhen conditions, a threshold or named values, and refuses one without a single test", () => {
    // ADR 0046, 0048 — exactly one test per condition, never dropped on the catalog/Studio path.
    const approvalWhen = {
      a2a_delegate: [
        { argument: "agentName", in: ["Nordlys"] },
        { argument: "budget", above: 1000 }
      ]
    };
    expect(AgentNodeMetadataSchema.parse({ approvalWhen }).approvalWhen).toEqual(approvalWhen);
    const refused = (condition: Record<string, unknown>) =>
      AgentNodeMetadataSchema.safeParse({ approvalWhen: { a2a_delegate: [condition] } }).success;
    expect(refused({ argument: "agentName", in: ["Nordlys"], above: 1 })).toBe(false);
    expect(refused({ argument: "agentName" })).toBe(false);
    expect(refused({ argument: "agentName", in: [] })).toBe(false);
    expect(refused({ argument: "agentName", in: [""] })).toBe(false);
    expect(refused({ argument: "", in: ["Nordlys"] })).toBe(false);
  });

  it("rejects an outputStyle other than terse", () => {
    expect(AgentNodeMetadataSchema.safeParse({ outputStyle: "verbose" }).success).toBe(false);
  });

  it("leaves the new fields undefined when omitted", () => {
    const parsed = AgentNodeMetadataSchema.parse({ provider: "anthropic" });
    expect(parsed.todosChannel).toBeUndefined();
    expect(parsed.outputStyle).toBeUndefined();
    expect(parsed.contextBudget).toBeUndefined();
    expect(parsed.mcpConnectionId).toBeUndefined();
  });

  // ADR 0075 (issue #566 G3) — the MCP connection carrier.
  it("keeps mcpConnectionId through a parse round-trip", () => {
    const parsed = AgentNodeMetadataSchema.parse({
      provider: "anthropic",
      mcpConnectionId: "conn-1"
    });
    expect(parsed.mcpConnectionId).toBe("conn-1");
  });

  it("rejects an empty mcpConnectionId", () => {
    expect(AgentNodeMetadataSchema.safeParse({ mcpConnectionId: "" }).success).toBe(false);
  });

  // Issue #566 G19 — governed action-tool connectors, generalized (keyed by provider id).
  it("keeps actionConnections through a parse round-trip", () => {
    const parsed = AgentNodeMetadataSchema.parse({
      provider: "anthropic",
      actionConnections: { slack: "conn-1" }
    });
    expect(parsed.actionConnections).toEqual({ slack: "conn-1" });
  });

  it("rejects an actionConnections entry with an empty value", () => {
    expect(AgentNodeMetadataSchema.safeParse({ actionConnections: { slack: "" } }).success).toBe(
      false
    );
  });

  // ADR 0025 phase 3d — the persisted resolvedMiddleware gate.
  it("keeps an efficiency-only resolvedMiddleware list through a parse round-trip", () => {
    const parsed = AgentNodeMetadataSchema.parse({
      provider: "anthropic",
      resolvedMiddleware: [
        { kind: "compress" },
        { kind: "terse" },
        { kind: "contextBudget", params: { chars: 4000 } }
      ]
    });
    expect(parsed.resolvedMiddleware?.map((m) => m.kind)).toEqual([
      "compress",
      "terse",
      "contextBudget"
    ]);
  });

  it("rejects a GOVERNANCE kind in resolvedMiddleware by construction (the persisted reject gate)", () => {
    // A governance kind is not in the efficiency-only discriminated union → safeParse fails →
    // readAgentMetadata drops the whole malformed agent. An ungoverned stack is unrepresentable.
    for (const kind of ["redact", "approvalGate", "fsPolicy"]) {
      expect(AgentNodeMetadataSchema.safeParse({ resolvedMiddleware: [{ kind }] }).success).toBe(
        false
      );
      expect(
        readAgentMetadata({ agent: { provider: "anthropic", resolvedMiddleware: [{ kind }] } })
      ).toBeUndefined();
    }
  });

  it("rejects a contextBudget entry missing its chars param", () => {
    expect(
      AgentNodeMetadataSchema.safeParse({ resolvedMiddleware: [{ kind: "contextBudget" }] }).success
    ).toBe(false);
  });

  // ADR 0025 phase 3e — reflection variant.
  it("accepts a reflection entry (bare and with a threshold), rejects an out-of-range threshold", () => {
    expect(
      AgentNodeMetadataSchema.safeParse({ resolvedMiddleware: [{ kind: "reflection" }] }).success
    ).toBe(true);
    expect(
      AgentNodeMetadataSchema.safeParse({
        resolvedMiddleware: [{ kind: "reflection", params: { threshold: 0.9 } }]
      }).success
    ).toBe(true);
    expect(
      AgentNodeMetadataSchema.safeParse({
        resolvedMiddleware: [{ kind: "reflection", params: { threshold: 1.5 } }]
      }).success
    ).toBe(false);
  });
});

// ADR 0027 phase 4b / ADR 0049 — the mapAgents (dynamic fan-out) carrier.
describe("@ailu-ai/contracts — MapAgentNodeMetadataSchema", () => {
  it("keeps overChannel/joinAt/subAgent through a parse round-trip", () => {
    const parsed = MapAgentNodeMetadataSchema.parse({
      overChannel: "items",
      joinAt: "results",
      subAgent: { provider: "anthropic", system: "Summarize the item.", enableFs: true },
      suspendForApproval: true
    });
    expect(parsed.overChannel).toBe("items");
    expect(parsed.joinAt).toBe("results");
    expect(parsed.subAgent.system).toBe("Summarize the item.");
    expect(parsed.subAgent.enableFs).toBe(true);
    expect(parsed.suspendForApproval).toBe(true);
  });

  it("requires overChannel, joinAt and subAgent", () => {
    expect(MapAgentNodeMetadataSchema.safeParse({ joinAt: "r", subAgent: {} }).success).toBe(false);
    expect(MapAgentNodeMetadataSchema.safeParse({ overChannel: "i", subAgent: {} }).success).toBe(
      false
    );
    expect(MapAgentNodeMetadataSchema.safeParse({ overChannel: "i", joinAt: "r" }).success).toBe(
      false
    );
  });

  it("readMapAgentMetadata narrows the carrier off an open metadata bag", () => {
    const meta = readMapAgentMetadata({
      mapAgents: { overChannel: "items", joinAt: "results", subAgent: { provider: "anthropic" } }
    });
    expect(meta?.overChannel).toBe("items");
    expect(readMapAgentMetadata({ agent: { provider: "anthropic" } })).toBeUndefined();
    expect(readMapAgentMetadata(undefined)).toBeUndefined();
  });
});

describe("@ailu-ai/contracts — agent carrier vocabularies and bounds", () => {
  it("accepts a memory recall of vector, graph or both, and nothing else", () => {
    for (const recall of ["vector", "graph", "both"]) {
      expect(
        AgentNodeMetadataSchema.parse({ memory: { namespace: "n", recall } }).memory?.recall
      ).toBe(recall);
    }
    expect(issues(AgentNodeMetadataSchema, { memory: { namespace: "n", recall: "none" } })).toEqual(
      ["memory.recall:invalid_enum_value"]
    );
  });

  it("accepts an approval scope of tool or call, and nothing else", () => {
    for (const approvalScope of ["tool", "call"]) {
      expect(AgentNodeMetadataSchema.parse({ approvalScope }).approvalScope).toBe(approvalScope);
    }
    expect(issues(AgentNodeMetadataSchema, { approvalScope: "run" })).toEqual([
      "approvalScope:invalid_enum_value"
    ]);
  });

  it("accepts an advisory skill cap of 0 and refuses a negative one", () => {
    expect(
      AgentNodeMetadataSchema.parse({ skills: { namespace: "n", advisoryK: 0 } }).skills
    ).toEqual({ namespace: "n", advisoryK: 0 });
    expect(issues(AgentNodeMetadataSchema, { skills: { namespace: "n", advisoryK: -1 } })).toEqual([
      "skills.advisoryK:too_small"
    ]);
  });

  it("accepts a reflection threshold at both ends of 0 to 1 and refuses one below 0", () => {
    const withThreshold = (threshold: number) => ({
      resolvedMiddleware: [{ kind: "reflection", params: { threshold } }]
    });
    expect(AgentNodeMetadataSchema.safeParse(withThreshold(0)).success).toBe(true);
    expect(AgentNodeMetadataSchema.safeParse(withThreshold(1)).success).toBe(true);
    expect(issues(AgentNodeMetadataSchema, withThreshold(-0.1))).toEqual([
      "resolvedMiddleware.0.params.threshold:too_small"
    ]);
  });

  it("keeps a structured-output middleware, a retry cap of 0, and its lenient mode", () => {
    const structured = {
      kind: "structuredOutput",
      params: { schema: { type: "object" }, mode: "lenient", retryCap: 0 }
    };
    expect(
      AgentNodeMetadataSchema.parse({ resolvedMiddleware: [structured] }).resolvedMiddleware
    ).toEqual([structured]);
    const withRequired = { ...structured, params: { ...structured.params, mode: "required" } };
    expect(AgentNodeMetadataSchema.safeParse({ resolvedMiddleware: [withRequired] }).success).toBe(
      true
    );
    expect(
      issues(AgentNodeMetadataSchema, {
        resolvedMiddleware: [{ ...structured, params: { ...structured.params, mode: "strict" } }]
      })
    ).toEqual(["resolvedMiddleware.0.params.mode:invalid_enum_value"]);
    expect(
      issues(AgentNodeMetadataSchema, {
        resolvedMiddleware: [{ ...structured, params: { ...structured.params, retryCap: -1 } }]
      })
    ).toEqual(["resolvedMiddleware.0.params.retryCap:too_small"]);
  });

  it("refuses a gated tool that lists no condition, as the engine does when it builds the agent", () => {
    expect(issues(AgentNodeMetadataSchema, { approvalWhen: { refund: [] } })).toEqual([
      "approvalWhen.refund:too_small"
    ]);
  });

  it("accepts a negative approval threshold and refuses an infinite one", () => {
    const withAbove = (above: number) => ({
      approvalWhen: { refund: [{ argument: "amount", above }] }
    });
    expect(AgentNodeMetadataSchema.safeParse(withAbove(-5)).success).toBe(true);
    expect(issues(AgentNodeMetadataSchema, withAbove(Infinity))).toEqual([
      "approvalWhen.refund.0.above:not_finite"
    ]);
  });
});

describe("@ailu-ai/contracts — carrier readers and the catalog slice", () => {
  const component = { kind: "promptBuilder", params: { into: "prompt" } };

  it("reads a component carrier off a metadata bag", () => {
    expect(readComponentMetadata({ component })).toEqual(component);
  });

  it("reads no component from an absent bag, an absent key or an invalid carrier", () => {
    expect(readComponentMetadata(undefined)).toBeUndefined();
    expect(readComponentMetadata({ agent: { provider: "anthropic" } })).toBeUndefined();
    expect(readComponentMetadata({ component: { kind: "", params: {} } })).toBeUndefined();
  });

  it("requires the parameter bag of a component, even an empty one", () => {
    expect(ComponentNodeMetadataSchema.parse({ kind: "k", params: {} })).toEqual({
      kind: "k",
      params: {}
    });
    expect(issues(ComponentNodeMetadataSchema, { kind: "k" })).toEqual(["params:invalid_type"]);
  });

  it("leaves the metadata keys it does not own untouched", () => {
    const parsed = CatalogNodeMetadataSchema.parse({
      agent: { provider: "anthropic" },
      owner: "studio",
      layout: { x: 1, y: 2 }
    });
    expect(parsed).toEqual({
      agent: { provider: "anthropic" },
      owner: "studio",
      layout: { x: 1, y: 2 }
    });
  });

  it("leaves a map-agents carrier's suspend flag unset when it is omitted", () => {
    const parsed = MapAgentNodeMetadataSchema.parse({
      overChannel: "i",
      joinAt: "r",
      subAgent: {}
    });
    expect(parsed.suspendForApproval).toBeUndefined();
  });
});

describe("@ailu-ai/contracts — agent tool specs", () => {
  it("names every tool it describes", () => {
    expect(issues(AgentNodeMetadataSchema, { toolSpecs: [{ name: "" }] })).toEqual([
      "toolSpecs.0.name:too_small"
    ]);
  });
});
