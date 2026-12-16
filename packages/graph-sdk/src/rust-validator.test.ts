import { assert, expect, it } from "vitest";

import {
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

// Only TypeScript reports cycles without a recursion limit.
type SharedCode = Exclude<GraphValidationErrorCode, "CYCLE_DETECTED">;
const cases: Record<SharedCode, Partial<GraphDefinition>> = {
  DUPLICATE_NODE_ID: { nodes: [draft, review, draft] },
  DUPLICATE_EDGE_ID: { edges: [edge, edge] },
  MISSING_ENTRY_NODE: { entryNodeId: missing },
  INVALID_EDGE_REFERENCE: { edges: [{ ...edge, to: missing }] },
  INVALID_CONDITION_FORMAT: { edges: [{ ...edge, type: "conditional" }] },
  MULTIPLE_ERROR_EDGES: {
    edges: [
      { ...edge, type: "error" },
      { ...edge, id: "e2" as EdgeId, type: "error" }
    ]
  },
  INVALID_REVISION_PRODUCER: { nodes: [draft, { ...review, producer: missing }] }
};

it.each(Object.entries(cases))("Rust and TypeScript report %s", (code, changes) => {
  const definition = { ...graph, ...changes };
  const ts = validateGraph(definition);
  const rust = tryRustValidate(definition);
  assert.isNotNull(rust, "Expected native validation. Run pnpm napi:build first.");

  // A missing condition triggers both the TypeScript schema and the structural check.
  const tsCodes = new Set(ts.map((error) => error.code));
  expect(tsCodes).toEqual(new Set([code]));
  expect(new Set(rust.map((error) => error.code))).toEqual(tsCodes);

  // Rust paths use IDs and TypeScript paths point to fields. Only these messages match verbatim.
  if (["DUPLICATE_NODE_ID", "DUPLICATE_EDGE_ID", "INVALID_REVISION_PRODUCER"].includes(code)) {
    expect(rust.map((error) => error.message)).toEqual(ts.map((error) => error.message));
  }
});
