import { load } from "js-yaml";
import { validateGraph, type GraphDefinition } from "@ailu-ai/graph-core";

import { buildGraphAST } from "../parser/build-graph-ast";
import { transformGraph } from "../transformer/transform-graph";
import { validateGraphAST } from "../validator/validate-graph-ast";
import type { Diagnostic } from "../validator/types";

// Same order as Rust `compile_graph_yaml`: DSL checks, then the structural validation; no graph
// is returned when either fails.
export const compileGraphFile = (
  content: string,
  file: string
): { result?: GraphDefinition; diagnostics: Diagnostic[] } => {
  const raw = load(content);
  const ast = buildGraphAST(raw, file);
  const diagnostics = validateGraphAST(ast);
  if (diagnostics.some((diagnostic) => diagnostic.severity === "error")) {
    return { diagnostics };
  }
  const graph = transformGraph(ast);
  const structural = validateGraph(graph).map((error): Diagnostic => ({
    code: error.code,
    message:
      error.path.length > 0 ? `${error.message} (at ${error.path.join(".")})` : error.message,
    loc: ast._loc,
    severity: "error"
  }));
  if (structural.length > 0) {
    return { diagnostics: [...diagnostics, ...structural] };
  }
  return { result: graph, diagnostics };
};
