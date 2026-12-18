import { describe, expect, it } from "vitest";

import { compileGraphFile } from "./compile-graph-file.js";

describe("compileGraphFile", () => {
  it("compiles a valid graph", () => {
    const compiled = compileGraphFile(
      `
id: graph-1
version: 1.0.0
name: Demo graph
entryNodeId: n1
channels:
  messages:
    type: messages
    reducer: append
nodes:
  - id: n1
    type: action
    label: Start
edges: []
`,
      "graph.yaml"
    );
    expect(compiled.result).toBeDefined();
    expect(compiled.diagnostics.filter((d) => d.severity === "error")).toHaveLength(0);
  });

  it("returns no graph for a cycle without recursionLimit", () => {
    const compiled = compileGraphFile(
      `
id: graph-1
version: 1.0.0
name: Cyclic graph
entryNodeId: a
channels:
  messages:
    type: messages
    reducer: append
nodes:
  - id: a
    type: action
    label: A
  - id: b
    type: action
    label: B
edges:
  - id: e1
    from: a
    to: b
    type: default
  - id: e2
    from: b
    to: a
    type: default
`,
      "graph.yaml"
    );
    expect(compiled.result).toBeUndefined();
    expect(compiled.diagnostics).toContainEqual(
      expect.objectContaining({ code: "CYCLE_DETECTED", severity: "error" })
    );
  });

  const graphWith = (header: string, nodes: string, edges: string): string => `
id: graph-1
version: 1.0.0
name: Demo graph
entryNodeId: a
${header}channels:
  messages:
    type: messages
    reducer: append
nodes:
${nodes}
edges:
${edges}
`;
  const nodesAB = `  - { id: a, type: action, label: A }
  - { id: b, type: action, label: B }`;

  it("still compiles a cycle when recursionLimit is set", () => {
    const compiled = compileGraphFile(
      graphWith(
        "recursionLimit: 5\n",
        nodesAB,
        `  - { id: e1, from: a, to: b, type: default }
  - { id: e2, from: b, to: a, type: default }`
      ),
      "graph.yaml"
    );
    expect(compiled.result).toBeDefined();
    expect(compiled.diagnostics).toEqual([]);
  });

  it("returns no graph for duplicate node ids", () => {
    const compiled = compileGraphFile(
      graphWith("", `${nodesAB}\n  - { id: a, type: action, label: A again }`, "  []"),
      "graph.yaml"
    );
    expect(compiled.result).toBeUndefined();
    expect(compiled.diagnostics).toContainEqual(
      expect.objectContaining({ code: "DUPLICATE_NODE_ID", severity: "error" })
    );
  });

  it("returns no graph for duplicate edge ids", () => {
    const compiled = compileGraphFile(
      graphWith(
        "",
        nodesAB,
        `  - { id: e1, from: a, to: b, type: default }
  - { id: e1, from: a, to: b, type: default }`
      ),
      "graph.yaml"
    );
    expect(compiled.result).toBeUndefined();
    expect(compiled.diagnostics).toContainEqual(
      expect.objectContaining({ code: "DUPLICATE_EDGE_ID", severity: "error" })
    );
  });

  it("returns no graph for a conditional edge without condition", () => {
    const compiled = compileGraphFile(
      graphWith("", nodesAB, "  - { id: e1, from: a, to: b, type: conditional }"),
      "graph.yaml"
    );
    expect(compiled.result).toBeUndefined();
    expect(compiled.diagnostics).toContainEqual(
      expect.objectContaining({ code: "INVALID_CONDITION_FORMAT", severity: "error" })
    );
  });
});
