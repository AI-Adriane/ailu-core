import { describe, expect, it } from "vitest";

import type { ZodTypeAny } from "zod/v3";

import {
  CreateGraphDtoSchema,
  ExampleGraphDtoSchema,
  type ExampleGraphDto,
  GraphDtoSchema
} from "./graphs.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

/**
 * The example-graph contract is the API↔Studio boundary for SDK-authored example
 * graphs. We assert a representative `ExampleGraphDto` parses cleanly and round-trips
 * unchanged, so the API can validate the SDK metadata against this schema and forward
 * it, and the Studio can render the preview + create flow from plain data.
 */
describe("@ailu-ai/contracts — example graphs", () => {
  const sample: ExampleGraphDto = {
    slug: "publish-flow",
    name: "Publish flow",
    description: "A human-in-the-loop flow: write, approval gate, publish.",
    definition: {
      version: "1.0.0",
      name: "publish-flow",
      channels: {
        draft: { type: "string", reducer: "replace", default: "" },
        approved: { type: "boolean", reducer: "replace", default: false }
      },
      nodes: [
        { id: "write", type: "action", label: "write" },
        { id: "review", type: "human-gate", label: "review" },
        { id: "publish", type: "action", label: "publish" }
      ],
      edges: [
        { id: "write->review", from: "write", to: "review", type: "default" },
        { id: "review->publish", from: "review", to: "publish", type: "default" }
      ],
      entryNodeId: "write"
    }
  };

  it("parses a representative ExampleGraphDto", () => {
    const result = ExampleGraphDtoSchema.safeParse(sample);
    expect(result.success).toBe(true);
  });

  it("round-trips an ExampleGraphDto through parse unchanged", () => {
    const parsed = ExampleGraphDtoSchema.parse(sample);
    expect(parsed).toEqual(sample);
  });

  it("accepts an optional id on the definition", () => {
    const withId: ExampleGraphDto = {
      ...sample,
      definition: { ...sample.definition, id: "graph_123" }
    };
    expect(ExampleGraphDtoSchema.safeParse(withId).success).toBe(true);
  });

  it("rejects an unknown node type", () => {
    const bad = {
      ...sample,
      definition: {
        ...sample.definition,
        nodes: [{ id: "write", type: "magic", label: "write" }]
      }
    };
    expect(ExampleGraphDtoSchema.safeParse(bad).success).toBe(false);
  });

  it("rejects a definition missing its entry node id", () => {
    const definition: Record<string, unknown> = { ...sample.definition };
    delete definition.entryNodeId;
    const bad = { ...sample, definition };
    expect(ExampleGraphDtoSchema.safeParse(bad).success).toBe(false);
  });
});

describe("@ailu-ai/contracts — graph definition vocabulary", () => {
  const graph = {
    version: "1.0.0",
    name: "g",
    channels: { draft: { type: "string", reducer: "replace" } },
    nodes: [{ id: "a", type: "action", label: "a" }],
    edges: [],
    entryNodeId: "a"
  };

  it.each(["replace", "append", "merge"])("accepts the %s channel reducer", (reducer) => {
    const channels = { draft: { type: "string", reducer } };
    expect(CreateGraphDtoSchema.parse({ ...graph, channels }).channels).toEqual(channels);
  });

  it("refuses a reducer outside replace, append and merge", () => {
    const channels = { draft: { type: "string", reducer: "last" } };
    expect(issues(CreateGraphDtoSchema, { ...graph, channels })).toEqual([
      "channels.draft.reducer:invalid_enum_value"
    ]);
  });

  it.each(["action", "agent", "tool", "human-gate", "subgraph"])("accepts a %s node", (type) => {
    const nodes = [{ id: "a", type, label: "a" }];
    expect(CreateGraphDtoSchema.parse({ ...graph, nodes }).nodes).toEqual(nodes);
  });

  it("accepts a conditional edge that names its condition", () => {
    const edges = [{ id: "e", from: "a", to: "b", type: "conditional", condition: "isDone" }];
    expect(CreateGraphDtoSchema.parse({ ...graph, edges }).edges).toEqual(edges);
  });

  it("accepts a retry policy that waits 0 ms and a recursion limit of 1", () => {
    const nodes = [
      { id: "a", type: "action", label: "a", retryPolicy: { maxAttempts: 1, backoffMs: 0 } }
    ];
    const parsed = CreateGraphDtoSchema.parse({ ...graph, nodes, recursionLimit: 1 });
    expect(parsed.nodes[0]?.retryPolicy).toEqual({ maxAttempts: 1, backoffMs: 0 });
    expect(parsed.recursionLimit).toBe(1);
    expect(
      issues(CreateGraphDtoSchema, {
        ...graph,
        nodes: [{ ...nodes[0], retryPolicy: { maxAttempts: 1, backoffMs: -1 } }]
      })
    ).toEqual(["nodes.0.retryPolicy.backoffMs:too_small"]);
  });
});

describe("@ailu-ai/contracts — graph definition names and ownership", () => {
  const graph = {
    version: "1.0.0",
    name: "g",
    channels: {},
    nodes: [{ id: "a", type: "action", label: "a" }],
    edges: [],
    entryNodeId: "a"
  };

  it("refuses an empty edge condition, since a condition is a registered name", () => {
    const edges = [{ id: "e", from: "a", to: "b", type: "conditional", condition: "" }];
    expect(issues(CreateGraphDtoSchema, { ...graph, edges })).toEqual([
      "edges.0.condition:too_small"
    ]);
  });

  it("refuses an empty subgraph id and an empty fan-out join node", () => {
    expect(
      issues(CreateGraphDtoSchema, {
        ...graph,
        nodes: [{ id: "a", type: "subgraph", label: "a", subgraphId: "" }]
      })
    ).toEqual(["nodes.0.subgraphId:too_small"]);
    expect(
      issues(CreateGraphDtoSchema, {
        ...graph,
        nodes: [{ id: "a", type: "action", label: "a", fanOut: { parallelTo: ["b"], joinAt: "" } }]
      })
    ).toEqual(["nodes.0.fanOut.joinAt:too_small"]);
  });

  it("refuses an empty creator on a stored graph", () => {
    expect(issues(GraphDtoSchema, { ...graph, id: "g1", createdBy: "" })).toEqual([
      "createdBy:too_small"
    ]);
  });

  it("drops an id sent in a create body", () => {
    expect(CreateGraphDtoSchema.parse({ ...graph, id: "chosen-by-client" })).not.toHaveProperty(
      "id"
    );
  });
});
