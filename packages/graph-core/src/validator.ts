import { GraphDefinitionSchema } from "./schemas";
import {
  GRAPH_VALIDATION_ERROR_CODES,
  GraphValidationError,
  type GraphValidationErrorCode
} from "./errors";
import type { GraphDefinition, NodeId } from "./types";

const isNonEmptyCondition = (value: string | undefined): value is string =>
  typeof value === "string" && value.trim().length > 0;

// Keep this rule in sync with GraphDefinition::revision_producer (ADR 0062).
const isRevisionProducer = (def: GraphDefinition, gate: NodeId, id: NodeId): boolean => {
  const producer = def.nodes.find((node) => node?.id === id);
  const outgoing = def.edges.filter((edge) => edge.from === id);
  return (
    (producer?.type === "action" || producer?.type === "agent") &&
    producer.fanOut === undefined &&
    !def.nodes.some((node) => node?.fanOut?.parallelTo.includes(id)) &&
    outgoing.length === 1 &&
    outgoing[0]?.type === "default" &&
    outgoing[0].to === gate
  );
};

const createError = (
  code: GraphValidationErrorCode,
  message: string,
  path: (string | number)[] = []
): GraphValidationError => new GraphValidationError(code, message, path);

export const validateGraph = (def: GraphDefinition): GraphValidationError[] => {
  const errors: GraphValidationError[] = [];
  const schemaResult = GraphDefinitionSchema.safeParse(def);

  if (!schemaResult.success) {
    for (const issue of schemaResult.error.issues) {
      if (issue.path.at(-1) === "condition") {
        errors.push(
          createError(
            GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT,
            issue.message,
            issue.path
          )
        );
      }
    }
  }

  const nodeIds = new Set<string>();
  for (let i = 0; i < def.nodes.length; i += 1) {
    const node = def.nodes[i];
    const nodeId = node?.id;
    if (node === undefined || nodeId === undefined) {
      continue;
    }

    if (nodeIds.has(nodeId)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.DUPLICATE_NODE_ID,
          `Duplicate node id '${nodeId}'.`,
          ["nodes", i, "id"]
        )
      );
      continue;
    }

    nodeIds.add(nodeId);

    if (
      node.type === "human-gate" &&
      node.producer !== undefined &&
      !isRevisionProducer(def, nodeId, node.producer)
    ) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_REVISION_PRODUCER,
          `Producer '${node.producer}' for gate '${nodeId}' must be an action or agent outside fan-out with a single outgoing default edge to the gate.`,
          ["nodes", i, "producer"]
        )
      );
    }

    if (node.type === "subgraph" && node.subgraphId === undefined) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
          `Subgraph node '${nodeId}' must define subgraphId.`,
          ["nodes", i, "subgraphId"]
        )
      );
    }

    const inputMapping = node.inputMapping;
    if (inputMapping !== undefined) {
      const isValidInputMapping = Object.entries(inputMapping).every(
        ([targetKey, sourceKey]) => typeof targetKey === "string" && typeof sourceKey === "string"
      );
      if (!isValidInputMapping) {
        errors.push(
          createError(
            GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT,
            `Node '${nodeId}' inputMapping must be string-to-string.`,
            ["nodes", i, "inputMapping"]
          )
        );
      }
    }

    const outputMapping = node.outputMapping;
    if (outputMapping !== undefined) {
      const isValidOutputMapping = Object.entries(outputMapping).every(
        ([targetKey, sourceKey]) => typeof targetKey === "string" && typeof sourceKey === "string"
      );
      if (!isValidOutputMapping) {
        errors.push(
          createError(
            GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT,
            `Node '${nodeId}' outputMapping must be string-to-string.`,
            ["nodes", i, "outputMapping"]
          )
        );
      }
    }
  }

  const edgeIds = new Set<string>();
  for (let i = 0; i < def.edges.length; i += 1) {
    const edge = def.edges[i];
    if (edge === undefined) {
      continue;
    }

    if (edgeIds.has(edge.id)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.DUPLICATE_EDGE_ID,
          `Duplicate edge id '${edge.id}'.`,
          ["edges", i, "id"]
        )
      );
    } else {
      edgeIds.add(edge.id);
    }

    if (!nodeIds.has(edge.from)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
          `Edge '${edge.id}' references unknown source node '${edge.from}'.`,
          ["edges", i, "from"]
        )
      );
    }

    if (!nodeIds.has(edge.to)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
          `Edge '${edge.id}' references unknown target node '${edge.to}'.`,
          ["edges", i, "to"]
        )
      );
    }

    if (edge.type === "conditional" && !isNonEmptyCondition(edge.condition)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT,
          `Conditional edge '${edge.id}' must declare a non-empty named condition.`,
          ["edges", i, "condition"]
        )
      );
    }

    if (edge.condition !== undefined && !isNonEmptyCondition(edge.condition)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_CONDITION_FORMAT,
          `Edge '${edge.id}' has an invalid condition format.`,
          ["edges", i, "condition"]
        )
      );
    }
  }

  const errorEdgeCountByNode = new Map<string, number>();
  for (const edge of def.edges) {
    if (edge.type !== "error") {
      continue;
    }
    errorEdgeCountByNode.set(edge.from, (errorEdgeCountByNode.get(edge.from) ?? 0) + 1);
  }
  for (const [nodeId, count] of errorEdgeCountByNode) {
    if (count > 1) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.MULTIPLE_ERROR_EDGES,
          `Node '${nodeId}' has ${count} outgoing error edges; at most one is allowed (ambiguous routing).`,
          ["edges"]
        )
      );
    }
  }

  if (!nodeIds.has(def.entryNodeId)) {
    errors.push(
      createError(
        GRAPH_VALIDATION_ERROR_CODES.MISSING_ENTRY_NODE,
        `Entry node '${def.entryNodeId}' does not exist in nodes.`,
        ["entryNodeId"]
      )
    );
  }

  for (let i = 0; i < def.nodes.length; i += 1) {
    const node = def.nodes[i];
    if (node?.fanOut === undefined) {
      continue;
    }
    for (const fanNodeId of node.fanOut.parallelTo) {
      if (!nodeIds.has(fanNodeId)) {
        errors.push(
          createError(
            GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
            `Fan-out node '${node.id}' references unknown parallel node '${fanNodeId}'.`,
            ["nodes", i, "fanOut", "parallelTo"]
          )
        );
      }
    }
    if (!nodeIds.has(node.fanOut.joinAt)) {
      errors.push(
        createError(
          GRAPH_VALIDATION_ERROR_CODES.INVALID_EDGE_REFERENCE,
          `Fan-out node '${node.id}' references unknown join node '${node.fanOut.joinAt}'.`,
          ["nodes", i, "fanOut", "joinAt"]
        )
      );
    }
  }

  const hasCycle = (() => {
    const adjacency = new Map<string, string[]>();
    for (const nodeId of nodeIds) {
      adjacency.set(nodeId, []);
    }
    for (const edge of def.edges) {
      const from = adjacency.get(edge.from);
      if (from !== undefined) {
        from.push(edge.to);
      }
    }
    const visiting = new Set<string>();
    const visited = new Set<string>();
    const dfs = (nodeId: string): boolean => {
      if (visiting.has(nodeId)) {
        return true;
      }
      if (visited.has(nodeId)) {
        return false;
      }
      visiting.add(nodeId);
      for (const to of adjacency.get(nodeId) ?? []) {
        if (dfs(to)) {
          return true;
        }
      }
      visiting.delete(nodeId);
      visited.add(nodeId);
      return false;
    };
    for (const nodeId of nodeIds) {
      if (dfs(nodeId)) {
        return true;
      }
    }
    return false;
  })();

  if (hasCycle && def.recursionLimit === undefined) {
    errors.push(
      createError(
        GRAPH_VALIDATION_ERROR_CODES.CYCLE_DETECTED,
        "Cycle detected and recursionLimit is missing. Set recursionLimit to acknowledge cyclic execution.",
        ["recursionLimit"]
      )
    );
  }

  return errors;
};
