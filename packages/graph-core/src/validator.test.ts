import { describe, expect, it } from "vitest";

import { GRAPH_VALIDATION_ERROR_CODES } from "./errors.js";
import { validateGraph } from "./validator.js";
import type { EdgeId, GraphDefinition, NodeDefinition, NodeId } from "./types.js";

const createValidGraph = (): GraphDefinition => ({
  id: "graph-1" as GraphDefinition["id"],
  version: "1.0.0",
  name: "Valid Graph",
  channels: {
    result: { type: "object", reducer: "merge", default: {} }
  },
  entryNodeId: "node-1" as GraphDefinition["entryNodeId"],
  nodes: [
    {
      id: "node-1" as GraphDefinition["nodes"][number]["id"],
      type: "action",
      label: "Start"
    },
    {
      id: "node-2" as GraphDefinition["nodes"][number]["id"],
      type: "tool",
      label: "Continue"
    }
  ],
  edges: [
    {
      id: "edge-1" as GraphDefinition["edges"][number]["id"],
      from: "node-1" as GraphDefinition["nodes"][number]["id"],
      to: "node-2" as GraphDefinition["nodes"][number]["id"],
      type: "default"
    }
  ]
});

describe("validateGraph", () => {
  describe("human gate revision producer", () => {
    const reviewGraph = () => {
      const graph = createValidGraph();
      const draft = graph.nodes[0]!;
      const gate = graph.nodes[1]!;
      gate.type = "human-gate";
      gate.producer = draft.id;
      const other: NodeDefinition = { id: "other" as NodeId, type: "action", label: "Other" };
      graph.nodes.push(other);
      return { graph, draft, gate, other, edge: graph.edges[0]! };
    };

    const expectInvalidProducer = (graph: GraphDefinition) => {
      expect(validateGraph(graph)).toMatchObject([
        { code: "INVALID_REVISION_PRODUCER", path: ["nodes", 1, "producer"] }
      ]);
    };

    it("rejects a missing producer", () => {
      const { graph, gate } = reviewGraph();
      gate.producer = "missing" as NodeId;
      expectInvalidProducer(graph);
    });

    it("rejects a tool as producer", () => {
      const { graph, draft } = reviewGraph();
      draft.type = "tool";
      expectInvalidProducer(graph);
    });

    it("rejects a producer that fans out", () => {
      const { graph, draft, gate, other } = reviewGraph();
      draft.fanOut = { parallelTo: [other.id], joinAt: gate.id };
      expectInvalidProducer(graph);
    });

    it("rejects a producer targeted by fan-out", () => {
      const { graph, draft, gate, other } = reviewGraph();
      other.fanOut = { parallelTo: [draft.id], joinAt: gate.id };
      expectInvalidProducer(graph);
    });

    it("rejects a producer without an outgoing edge", () => {
      const { graph } = reviewGraph();
      graph.edges = [];
      expectInvalidProducer(graph);
    });

    it("rejects an edge to a different node", () => {
      const { graph, edge, other } = reviewGraph();
      edge.to = other.id;
      expectInvalidProducer(graph);
    });

    it("rejects a conditional edge to the gate", () => {
      const { graph, edge } = reviewGraph();
      edge.type = "conditional";
      edge.condition = "ready";
      expectInvalidProducer(graph);
    });

    it("rejects an additional outgoing edge even if it handles errors", () => {
      const { graph, edge, other } = reviewGraph();
      graph.edges.push({ ...edge, id: "on-error" as EdgeId, type: "error", to: other.id });
      expectInvalidProducer(graph);
    });

    it.each(["action", "agent"] as const)("accepts an %s as producer", (type) => {
      const { graph, draft } = reviewGraph();
      draft.type = type;
      expect(validateGraph(graph)).toEqual([]);
    });

    it("accepts a gate without a producer", () => {
      const { graph, gate } = reviewGraph();
      delete gate.producer;
      expect(validateGraph(graph)).toEqual([]);
    });
  });

  it("returns no errors for a valid graph definition", () => {
    const graph = createValidGraph();

    const errors = validateGraph(graph);

    expect(errors).toHaveLength(0);
  });

  it("returns duplicate node id error", () => {
    const graph = createValidGraph();
    graph.nodes.push({
      id: "node-1" as GraphDefinition["nodes"][number]["id"],
      type: "agent",
      label: "Duplicate Node"
    });

    const errors = validateGraph(graph);

    expect(errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.DUPLICATE_NODE_ID)).toBe(
      true
    );
  });

  it("returns missing entry node error", () => {
    const graph = createValidGraph();
    graph.entryNodeId = "missing-entry" as GraphDefinition["entryNodeId"];

    const errors = validateGraph(graph);

    expect(errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.MISSING_ENTRY_NODE)).toBe(
      true
    );
  });

  it("returns invalid edge reference error", () => {
    const graph = createValidGraph();
    const firstEdge = graph.edges[0];
    if (firstEdge === undefined) {
      throw new Error("Expected first edge to exist.");
    }

    graph.edges[0] = {
      ...firstEdge,
      to: "missing-node" as GraphDefinition["nodes"][number]["id"]
    };

    const errors = validateGraph(graph);

    expect(
      errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE)
    ).toBe(true);
  });

  it("returns invalid condition format error", () => {
    const graph = createValidGraph();
    const firstEdge = graph.edges[0];
    if (firstEdge === undefined) {
      throw new Error("Expected first edge to exist.");
    }

    graph.edges[0] = {
      ...firstEdge,
      type: "conditional",
      condition: "   "
    };

    const errors = validateGraph(graph);

    expect(
      errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT)
    ).toBe(true);
  });

  it("does not report a channel named condition as a condition format error", () => {
    const graph = createValidGraph();
    graph.channels = { condition: { type: "", reducer: "replace" } };

    const errors = validateGraph(graph);

    expect(
      errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT)
    ).toBe(false);
  });

  it("returns error when subgraph node misses subgraphId", () => {
    const graph = createValidGraph();
    const firstNode = graph.nodes[0];
    if (firstNode === undefined) {
      throw new Error("Expected first node to exist in valid graph fixture.");
    }
    graph.nodes[0] = {
      ...firstNode,
      type: "subgraph"
    };

    const errors = validateGraph(graph);

    expect(errors.some((error) => error.path.join(".") === "nodes.0.subgraphId")).toBe(true);
  });

  it("returns cycle warning error when recursionLimit missing", () => {
    const graph = createValidGraph();
    graph.edges.push({
      id: "edge-2" as GraphDefinition["edges"][number]["id"],
      from: "node-2" as GraphDefinition["nodes"][number]["id"],
      to: "node-1" as GraphDefinition["nodes"][number]["id"],
      type: "default"
    });

    const errors = validateGraph(graph);
    expect(errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.CYCLE_DETECTED)).toBe(
      true
    );
  });

  it("accepts cycle when recursionLimit is defined", () => {
    const graph = createValidGraph();
    graph.recursionLimit = 5;
    graph.edges.push({
      id: "edge-2" as GraphDefinition["edges"][number]["id"],
      from: "node-2" as GraphDefinition["nodes"][number]["id"],
      to: "node-1" as GraphDefinition["nodes"][number]["id"],
      type: "default"
    });

    const errors = validateGraph(graph);
    expect(errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.CYCLE_DETECTED)).toBe(
      false
    );
  });

  it("accepts a single error edge per node (ADR 0076)", () => {
    const graph = createValidGraph();
    graph.edges.push({
      id: "edge-error" as GraphDefinition["edges"][number]["id"],
      from: "node-1" as GraphDefinition["nodes"][number]["id"],
      to: "node-2" as GraphDefinition["nodes"][number]["id"],
      type: "error"
    });

    const errors = validateGraph(graph);
    expect(
      errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.MULTIPLE_ERROR_EDGES)
    ).toBe(false);
  });

  it("rejects a node with two outgoing error edges (ADR 0076)", () => {
    const graph = createValidGraph();
    graph.edges.push(
      {
        id: "edge-error-1" as GraphDefinition["edges"][number]["id"],
        from: "node-1" as GraphDefinition["nodes"][number]["id"],
        to: "node-2" as GraphDefinition["nodes"][number]["id"],
        type: "error"
      },
      {
        id: "edge-error-2" as GraphDefinition["edges"][number]["id"],
        from: "node-1" as GraphDefinition["nodes"][number]["id"],
        to: "node-2" as GraphDefinition["nodes"][number]["id"],
        type: "error"
      }
    );

    const errors = validateGraph(graph);
    expect(
      errors.some((error) => error.code === GRAPH_VALIDATION_ERROR_CODES.MULTIPLE_ERROR_EDGES)
    ).toBe(true);
  });
});
