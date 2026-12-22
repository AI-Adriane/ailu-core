import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  CatalogDtoSchema,
  type CatalogDto,
  ComponentCatalogEntryDtoSchema,
  ComponentCategoryDtoSchema,
  ComponentParamDtoSchema,
  ModelTierDtoSchema,
  ModelTierInfoDtoSchema,
  PrebuiltAgentCatalogEntryDtoSchema
} from "./catalog.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The catalog contract is the API↔Studio boundary for the building-block library.
 * We assert a representative `CatalogDto` parses cleanly and round-trips unchanged, so
 * the API can validate the SDK metadata against this schema and forward it.
 */
describe("@ailu-ai/contracts — catalog", () => {
  const sample: CatalogDto = {
    components: [
      {
        kind: "promptBuilder",
        title: "Prompt Builder",
        category: "prompt",
        description: "Render {{var}} placeholders from the channels into a target channel.",
        params: [
          {
            name: "template",
            type: "string",
            required: true,
            description: "Template with {{var}} placeholders."
          },
          {
            name: "into",
            type: "string",
            required: true,
            description: "Channel the rendered string is written into."
          }
        ],
        integration: false
      },
      {
        kind: "httpFetch",
        title: "HTTP Fetch",
        category: "integration",
        description: "Fetch a URL via an injectable fetch impl.",
        params: [
          {
            name: "into",
            type: "string",
            required: true,
            description: "Channel receiving the result."
          }
        ],
        integration: true
      }
    ],
    prebuilt: [
      {
        name: "summarizer",
        title: "Summarizer",
        description: "Condenses input text into a short, faithful summary.",
        tier: "fast",
        tools: [],
        suspendForApproval: false,
        outputChannel: "summary"
      },
      {
        name: "refundApprover",
        title: "Refund Approver",
        description: "Decides whether to issue a refund behind a human approval gate.",
        tier: "balanced",
        tools: ["refund"],
        suspendForApproval: true,
        outputChannel: "refundDecision"
      }
    ],
    tiers: [
      {
        tier: "fast",
        description: "Lowest-latency, lowest-cost models for high-volume simple tasks.",
        models: {
          anthropic: "claude-haiku-4-5",
          mistral: "mistral-small-latest",
          ollama: "mistral"
        }
      }
    ],
    exampleGraphs: [
      {
        slug: "publish-flow",
        name: "Publish flow",
        description: "A human-in-the-loop flow: write, approval gate, publish.",
        definition: {
          version: "1.0.0",
          name: "publish-flow",
          channels: {
            draft: { type: "string", reducer: "replace", default: "" }
          },
          nodes: [
            { id: "write", type: "action", label: "write" },
            { id: "review", type: "human-gate", label: "review" }
          ],
          edges: [{ id: "write->review", from: "write", to: "review", type: "default" }],
          entryNodeId: "write"
        }
      }
    ]
  };

  it("parses a representative CatalogDto", () => {
    const result = CatalogDtoSchema.safeParse(sample);
    expect(result.success).toBe(true);
  });

  it("round-trips a CatalogDto through parse unchanged", () => {
    const parsed = CatalogDtoSchema.parse(sample);
    expect(parsed).toEqual(sample);
  });

  it("rejects an invalid tier", () => {
    const bad = { ...sample, prebuilt: [{ ...sample.prebuilt[0], tier: "ultra" }] };
    expect(CatalogDtoSchema.safeParse(bad).success).toBe(false);
  });

  it("rejects an unknown component category", () => {
    const bad = { ...sample, components: [{ ...sample.components[0], category: "magic" }] };
    expect(CatalogDtoSchema.safeParse(bad).success).toBe(false);
  });
});

describe("@ailu-ai/contracts — catalog vocabularies and required flags", () => {
  it("names the four model tiers the engine's ModelTier serializes", () => {
    expect([...ModelTierDtoSchema.options].sort()).toEqual(
      ["frontier", "balanced", "fast", "creative"].sort()
    );
  });

  it("names the twelve component categories, wave two included", () => {
    expect([...ComponentCategoryDtoSchema.options].sort()).toEqual(
      [
        "prompt",
        "validation",
        "parsing",
        "routing",
        "retrieval",
        "text",
        "data",
        "integration",
        "splitter",
        "generation",
        "evaluation",
        "writer"
      ].sort()
    );
  });

  it("makes every entry say whether it is an integration and every param whether it is required", () => {
    const entry = { kind: "k", title: "t", category: "text", description: "d", params: [] };
    expect(issues(ComponentCatalogEntryDtoSchema, entry)).toEqual(["integration:invalid_type"]);
    expect(
      issues(ComponentParamDtoSchema, { name: "n", type: "string", description: "d" })
    ).toEqual(["required:invalid_type"]);
  });

  it("recommends one model name per provider", () => {
    expect(
      issues(ModelTierInfoDtoSchema, { tier: "fast", description: "d", models: { a: 1 } })
    ).toEqual(["models.a:invalid_type"]);
  });
});

describe("@ailu-ai/contracts — prebuilt agent entries", () => {
  const prebuilt = {
    name: "summarizer",
    title: "Summarizer",
    description: "d",
    tier: "fast",
    tools: [],
    suspendForApproval: false,
    outputChannel: "summary"
  };

  it("names the channel it writes and every tool it may call", () => {
    expect(issues(PrebuiltAgentCatalogEntryDtoSchema, { ...prebuilt, outputChannel: "" })).toEqual([
      "outputChannel:too_small"
    ]);
    expect(issues(PrebuiltAgentCatalogEntryDtoSchema, { ...prebuilt, tools: [""] })).toEqual([
      "tools.0:too_small"
    ]);
  });
});
