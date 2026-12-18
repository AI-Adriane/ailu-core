import { describe, expect, it } from "vitest";

import type { ChannelAst, EdgeAst, GraphAst, Loc, NodeAst } from "../ast/types.js";
import { buildGraphAST } from "../parser/build-graph-ast.js";
import { validateGraphAST } from "./validate-graph-ast.js";

// buildGraphAST puts every element at 1:1, so these hand-built ASTs give each element its own
// line to tell the diagnostic locations apart.
const at = (line: number): Loc => ({ line, col: 3, file: "graph.yaml" });
const graphLoc = at(1);

const node = (id: string, line: number, extra: Partial<NodeAst> = {}): NodeAst => ({
  id,
  type: "action",
  label: id.toUpperCase(),
  _loc: at(line),
  ...extra
});

const edge = (
  id: string,
  from: string,
  to: string,
  line: number,
  extra: Partial<EdgeAst> = {}
): EdgeAst => ({
  id,
  from,
  to,
  type: "default",
  _loc: at(line),
  ...extra
});

const graph = (overrides: Partial<GraphAst> = {}): GraphAst => ({
  id: "g",
  version: "1.0.0",
  name: "graph",
  entryNodeId: "a",
  channels: [],
  nodes: [node("a", 10), node("b", 11)],
  edges: [],
  _loc: graphLoc,
  ...overrides
});

describe("validateGraphAST", () => {
  it("returns error with loc when edge references missing node", () => {
    const ast = buildGraphAST(
      {
        id: "g",
        version: "1.0.0",
        name: "graph",
        entryNodeId: "n1",
        channels: {},
        nodes: [{ id: "n1", type: "action", label: "N1" }],
        edges: [{ id: "e1", from: "n1", to: "missing", type: "default" }]
      },
      "graph.yaml"
    );
    expect(validateGraphAST(ast)).toEqual([
      {
        code: "EDGE_NODE_NOT_FOUND",
        message: "Edge 'e1' references unknown nodes.",
        loc: { line: 1, col: 1, file: "graph.yaml" },
        severity: "error"
      }
    ]);
  });

  it("accepts every node type and reducer when the graph is valid", () => {
    const ast = buildGraphAST(
      {
        id: "g",
        version: "1.0.0",
        name: "graph",
        entryNodeId: "a",
        channels: {
          last: { type: "string", reducer: "replace" },
          log: { type: "messages", reducer: "append" },
          ctx: { type: "object", reducer: "merge" }
        },
        nodes: [
          { id: "a", type: "action", label: "A" },
          { id: "b", type: "agent", label: "B" },
          { id: "c", type: "tool", label: "C" },
          { id: "d", type: "human-gate", label: "D" },
          { id: "e", type: "subgraph", label: "E", graph: "child@1.2.3" }
        ],
        edges: [
          { id: "e1", from: "a", to: "b", type: "conditional", condition: "approved" },
          { id: "e2", from: "b", to: "c", type: "default" }
        ]
      },
      "graph.yaml"
    );
    expect(validateGraphAST(ast)).toEqual([]);
  });

  it("reports a missing entry node as an error at the graph location", () => {
    expect(validateGraphAST(graph({ entryNodeId: "missing" }))).toEqual([
      {
        code: "ENTRY_NODE_NOT_FOUND",
        message: "Entry node 'missing' does not exist.",
        loc: graphLoc,
        severity: "error"
      }
    ]);
  });

  it("reports an edge from an unknown node at the edge location", () => {
    expect(validateGraphAST(graph({ edges: [edge("e1", "missing", "a", 20)] }))).toEqual([
      {
        code: "EDGE_NODE_NOT_FOUND",
        message: "Edge 'e1' references unknown nodes.",
        loc: at(20),
        severity: "error"
      }
    ]);
  });

  it.each([
    ["an empty", ""],
    ["a whitespace-only", "  \t "]
  ])("reports %s condition as an error at the condition location", (_label, value) => {
    const ast = graph({
      edges: [edge("e1", "a", "b", 20, { type: "conditional", condition: { value, _loc: at(21) } })]
    });
    expect(validateGraphAST(ast)).toEqual([
      {
        code: "EDGE_CONDITION_EMPTY",
        message: "Edge 'e1' has an empty condition.",
        loc: at(21),
        severity: "error"
      }
    ]);
  });

  it("requires a graph reference on a subgraph node", () => {
    const ast = graph({ nodes: [node("a", 10), node("b", 11, { type: "subgraph" })] });
    expect(validateGraphAST(ast)).toEqual([
      {
        code: "SUBGRAPH_REF_REQUIRED",
        message: "Subgraph node 'b' requires a graph reference.",
        loc: at(11),
        severity: "error"
      }
    ]);
  });

  it("rejects a subgraph reference with an invalid semver version", () => {
    const ast = graph({
      nodes: [
        node("a", 10),
        node("b", 11, { type: "subgraph", subgraph: { id: "child", version: "1.0" } })
      ]
    });
    expect(validateGraphAST(ast)).toEqual([
      {
        code: "SUBGRAPH_REF_VERSION_INVALID",
        message: "Subgraph ref version '1.0' is invalid semver.",
        loc: at(11),
        severity: "error"
      }
    ]);
  });

  it("rejects an unknown channel reducer at the channel location", () => {
    // buildGraphAST maps unknown reducers to "replace"; a hand-built AST can still carry one.
    const reducer: string = "sum";
    const channel: ChannelAst = {
      name: "total",
      type: "number",
      reducer: reducer as ChannelAst["reducer"],
      _loc: at(5)
    };
    expect(validateGraphAST(graph({ channels: [channel] }))).toEqual([
      {
        code: "CHANNEL_REDUCER_INVALID",
        message: "Channel 'total' has invalid reducer 'sum'.",
        loc: at(5),
        severity: "error"
      }
    ]);
  });

  it("does not report a cycle for a diamond", () => {
    const ast = graph({
      nodes: [node("a", 10), node("b", 11), node("c", 12), node("d", 13)],
      edges: [
        edge("e1", "a", "b", 20),
        edge("e2", "a", "c", 21),
        edge("e3", "b", "d", 22),
        edge("e4", "c", "d", 23)
      ]
    });
    expect(validateGraphAST(ast)).toEqual([]);
  });

  it("warns about a cycle that is not reachable from the entry node", () => {
    const ast = graph({
      nodes: [node("a", 10), node("b", 11), node("c", 12)],
      edges: [edge("e1", "b", "c", 20), edge("e2", "c", "b", 21)]
    });
    expect(validateGraphAST(ast)).toEqual([
      {
        code: "CYCLE_WITHOUT_RECURSION_LIMIT",
        message: "Graph contains cycles but recursionLimit is missing.",
        loc: graphLoc,
        severity: "warning"
      }
    ]);
  });
});
