import { assert, expect, it } from "vitest";

import {
  GRAPH_VALIDATION_ERROR_CODES,
  validateGraph,
  type EdgeDefinition,
  type EdgeId,
  type GraphDefinition,
  type GraphId,
  type GraphValidationErrorCode,
  type NodeDefinition,
  type NodeId
} from "@ailu-ai/graph-core";
import { tryRustValidate } from "./rust-validator.js";

const draft: NodeDefinition = { id: "draft" as NodeId, type: "action", label: "Draft" };
const review: NodeDefinition = { id: "review" as NodeId, type: "human-gate", label: "Review" };
const edge: EdgeDefinition = { id: "e1" as EdgeId, from: draft.id, to: review.id, type: "default" };
const missing = "missing" as NodeId;
const graph: GraphDefinition = {
  id: "g" as GraphId,
  version: "1.0.0",
  name: "Review",
  channels: {},
  entryNodeId: draft.id,
  nodes: [draft, review],
  edges: [edge]
};

type ValidationCase = Partial<GraphDefinition> & { errorCount?: number };
const cases: Record<GraphValidationErrorCode, ValidationCase> = {
  DUPLICATE_NODE_ID: { nodes: [draft, review, draft] },
  DUPLICATE_EDGE_ID: { edges: [edge, edge] },
  MISSING_ENTRY_NODE: { entryNodeId: missing },
  INVALID_EDGE_REFERENCE: { edges: [{ ...edge, to: missing }] },
  CYCLE_DETECTED: { edges: [{ ...edge, to: draft.id }] },
  INVALID_CONDITION_FORMAT: { edges: [{ ...edge, type: "conditional" }], errorCount: 2 },
  MULTIPLE_ERROR_EDGES: {
    errorCount: 2,
    nodes: [draft, review, { ...draft, id: "other" as NodeId }],
    edges: [
      { ...edge, type: "error" },
      { ...edge, id: "e2" as EdgeId, from: "other" as NodeId, type: "error" },
      { ...edge, id: "e3" as EdgeId, from: "other" as NodeId, type: "error" },
      { ...edge, id: "e4" as EdgeId, type: "error" }
    ]
  },
  INVALID_REVISION_PRODUCER: { nodes: [draft, { ...review, producer: missing }] }
};

function expectParity(
  { errorCount = 1, ...changes }: ValidationCase,
  code?: GraphValidationErrorCode
) {
  const definition = { ...graph, ...changes };
  const ts = validateGraph(definition);
  const rust = tryRustValidate(definition);
  assert.isNotNull(rust, "Expected native validation. Run pnpm napi:build first.");

  // Rust paths use IDs and TypeScript paths point to fields.
  expect(ts.map((error) => error.code)).toEqual(code ? Array(errorCount).fill(code) : []);
  expect(rust.map((error) => error.code)).toEqual(ts.map((error) => error.code));
  expect(rust.map((error) => error.message)).toEqual(ts.map((error) => error.message));
}

it("returns no errors for a valid graph in either validator", () => {
  expectParity({});
});

it.each(Object.values(GRAPH_VALIDATION_ERROR_CODES))("Rust and TypeScript report %s", (code) => {
  expectParity(cases[code], code);
});

it("accepts a cycle with a recursion limit", () => {
  expectParity({ ...cases.CYCLE_DETECTED, recursionLimit: 3 });
});

it("reports an unknown edge source", () => {
  expectParity({ edges: [{ ...edge, from: missing }] }, "INVALID_EDGE_REFERENCE");
});

it("reports a subgraph without a subgraphId", () => {
  expectParity({ nodes: [{ ...draft, type: "subgraph" }, review] }, "INVALID_EDGE_REFERENCE");
});

it("reports both missing fan-out targets", () => {
  expectParity(
    {
      nodes: [{ ...draft, fanOut: { parallelTo: [missing], joinAt: missing } }, review],
      errorCount: 2
    },
    "INVALID_EDGE_REFERENCE"
  );
});

it.each(["", " ", "\uFEFF"])("reports a blank condition %j on a default edge", (condition) => {
  expectParity({ edges: [{ ...edge, condition }], errorCount: 2 }, "INVALID_CONDITION_FORMAT");
});

it("treats U+0085 as a nonblank character like String.trim", () => {
  expectParity({ edges: [{ ...edge, type: "conditional", condition: "\u0085" }] });
});

it("reports all condition schema errors before structural errors", () => {
  expectParity(
    {
      errorCount: 5,
      edges: [
        { ...edge, type: "conditional", condition: " " },
        { ...edge, id: "e2" as EdgeId, type: "conditional" }
      ]
    },
    "INVALID_CONDITION_FORMAT"
  );
});
