import { describe, expect, it } from "vitest";

import { GRAPH_VALIDATION_ERROR_CODES } from "./errors.js";
import { validateGraph } from "./validator.js";
import type { EdgeDefinition, EdgeId, GraphDefinition, NodeDefinition, NodeId } from "./types.js";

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

    expect(errors).toMatchObject([
      {
        code: GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
        path: ["nodes", 0, "subgraphId"]
      }
    ]);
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

  it("counts only error edges toward the error edge limit", () => {
    const graph = createValidGraph();
    graph.edges.push(
      { ...graph.edges[0]!, id: "edge-error" as EdgeId, type: "error" },
      { ...graph.edges[0]!, id: "edge-cond" as EdgeId, type: "conditional", condition: "ready" }
    );

    expect(validateGraph(graph)).toEqual([]);
  });

  const schemaBlank = "Condition must be a non-empty named string.";
  const conditionalBlank = "Conditional edge 'edge-1' must declare a non-empty named condition.";
  const invalidFormat = "Edge 'edge-1' has an invalid condition format.";
  it.each<[string, Partial<EdgeDefinition>, string[]]>([
    [
      "a blank conditional",
      { type: "conditional", condition: "   " },
      [schemaBlank, conditionalBlank, invalidFormat]
    ],
    [
      "a missing conditional",
      { type: "conditional" },
      ["Conditional edges require a named condition string.", conditionalBlank]
    ],
    ["a blank default", { type: "default", condition: "   " }, [schemaBlank, invalidFormat]]
  ])("reports %s condition once per check", (_, override, messages) => {
    const graph = createValidGraph();
    graph.edges[0] = { ...graph.edges[0]!, ...override };

    expect(validateGraph(graph).map((error) => error.message)).toEqual(messages);
  });

  it("reports only the duplicate for a repeated node id", () => {
    const graph = createValidGraph();
    graph.nodes.push({ id: "node-1" as NodeId, type: "subgraph", label: "Duplicate" });

    expect(validateGraph(graph)).toMatchObject([
      { code: GRAPH_VALIDATION_ERROR_CODES.DUPLICATE_NODE_ID, path: ["nodes", 2, "id"] }
    ]);
  });

  it("ignores a producer on a node that is not a human gate", () => {
    const graph = createValidGraph();
    graph.nodes[0]!.producer = "missing" as NodeId;

    expect(validateGraph(graph)).toEqual([]);
  });

  it.each(["inputMapping", "outputMapping"] as const)("rejects a non-string %s value", (key) => {
    const graph = createValidGraph();
    Object.assign(graph.nodes[0]!, { [key]: { result: 42 } });

    expect(validateGraph(graph)).toMatchObject([
      { code: GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT, path: ["nodes", 0, key] }
    ]);
  });

  it("returns duplicate edge id error", () => {
    const graph = createValidGraph();
    graph.edges.push({ ...graph.edges[0]! });

    expect(validateGraph(graph)).toMatchObject([
      { code: GRAPH_VALIDATION_ERROR_CODES.DUPLICATE_EDGE_ID, path: ["edges", 1, "id"] }
    ]);
  });

  it("returns invalid edge reference error for an unknown source", () => {
    const graph = createValidGraph();
    graph.edges[0]!.from = "missing-node" as NodeId;

    expect(validateGraph(graph)).toMatchObject([
      { code: GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE, path: ["edges", 0, "from"] }
    ]);
  });

  it.each([
    { field: "parallelTo", parallelTo: "missing", joinAt: "node-2" },
    { field: "joinAt", parallelTo: "node-2", joinAt: "missing" }
  ])("rejects a fan-out with an unknown $field node", ({ field, parallelTo, joinAt }) => {
    const graph = createValidGraph();
    graph.nodes[0]!.fanOut = { parallelTo: [parallelTo as NodeId], joinAt: joinAt as NodeId };

    expect(validateGraph(graph)).toMatchObject([
      {
        code: GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
        path: ["nodes", 0, "fanOut", field]
      }
    ]);
  });
});
