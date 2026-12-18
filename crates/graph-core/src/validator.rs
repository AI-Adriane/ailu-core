//! Structural validation of a [`GraphDefinition`]. Mirrors the TS `validateGraph`:
//! returns every problem found rather than failing on the first.

use std::collections::{HashMap, HashSet};

use crate::error::{ValidationError, ValidationErrorCode};
use crate::types::{EdgeType, GraphDefinition, NodeType};

fn is_blank_condition(condition: &str) -> bool {
    // JavaScript's String.trim includes the BOM and excludes NEXT LINE.
    condition
        .chars()
        .all(|c| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

// Kahn's algorithm visits each node and edge at most once without using the call stack.
fn has_cycle(def: &GraphDefinition, indices: &HashMap<&str, usize>) -> bool {
    let mut incoming = vec![0usize; def.nodes.len()];
    let mut outgoing = vec![Vec::new(); def.nodes.len()];
    for edge in &def.edges {
        if let (Some(&from), Some(&to)) = (
            indices.get(edge.from.as_str()),
            indices.get(edge.to.as_str()),
        ) {
            outgoing[from].push(to);
            incoming[to] += 1;
        }
    }

    let mut ready: Vec<_> = (0..incoming.len()).filter(|&i| incoming[i] == 0).collect();
    while let Some(node) = ready.pop() {
        for &target in &outgoing[node] {
            incoming[target] -= 1;
            if incoming[target] == 0 {
                ready.push(target);
            }
        }
    }
    incoming.iter().any(|&count| count > 0)
}

/// Validate a graph definition. An empty vec means the graph is structurally sound.
pub fn validate_graph(def: &GraphDefinition) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    // TypeScript reports all schema issues before the structural diagnostics.
    for edge in &def.edges {
        let message = match edge.condition.as_deref() {
            None if edge.edge_type == EdgeType::Conditional => {
                "Conditional edges require a named condition string."
            }
            Some(condition) if is_blank_condition(condition) => {
                "Condition must be a non-empty named string."
            }
            _ => continue,
        };
        errors.push(ValidationError::new(
            ValidationErrorCode::InvalidConditionFormat,
            message,
            vec![edge.id.0.clone()],
        ));
    }

    let mut node_indices = HashMap::new();
    for (index, node) in def.nodes.iter().enumerate() {
        if node_indices.insert(node.id.as_str(), index).is_some() {
            errors.push(ValidationError::new(
                ValidationErrorCode::DuplicateNodeId,
                format!("Duplicate node id '{}'.", node.id),
                vec![node.id.0.clone()],
            ));
            continue;
        }

        if node.node_type == NodeType::Subgraph && node.subgraph_id.is_none() {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!("Subgraph node '{}' must define subgraphId.", node.id),
                vec![node.id.0.clone()],
            ));
        }

        let Some(producer) = &node.producer else {
            continue;
        };
        if node.node_type == NodeType::HumanGate && def.revision_producer(&node.id).is_none() {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidRevisionProducer,
                format!(
                    "Producer '{producer}' for gate '{}' must be an action or agent outside fan-out \
                     with a single outgoing default edge to the gate.",
                    node.id
                ),
                vec![node.id.0.clone()],
            ));
        }
    }

    let mut edge_ids: HashSet<&str> = HashSet::new();
    let mut error_edge_counts = HashMap::new();
    let mut error_sources = Vec::new();
    for edge in &def.edges {
        if !edge_ids.insert(edge.id.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::DuplicateEdgeId,
                format!("Duplicate edge id '{}'.", edge.id),
                vec![edge.id.0.clone()],
            ));
        }
        if !node_indices.contains_key(edge.from.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!(
                    "Edge '{}' references unknown source node '{}'.",
                    edge.id, edge.from
                ),
                vec![edge.id.0.clone()],
            ));
        }
        if !node_indices.contains_key(edge.to.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!(
                    "Edge '{}' references unknown target node '{}'.",
                    edge.id, edge.to
                ),
                vec![edge.id.0.clone()],
            ));
        }
        let blank = edge.condition.as_deref().is_some_and(is_blank_condition);
        if edge.edge_type == EdgeType::Conditional && (edge.condition.is_none() || blank) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidConditionFormat,
                format!(
                    "Conditional edge '{}' must declare a non-empty named condition.",
                    edge.id
                ),
                vec![edge.id.0.clone()],
            ));
        }
        if blank {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidConditionFormat,
                format!("Edge '{}' has an invalid condition format.", edge.id),
                vec![edge.id.0.clone()],
            ));
        }
        if edge.edge_type == EdgeType::Error {
            let source = edge.from.as_str();
            *error_edge_counts.entry(source).or_insert_with(|| {
                error_sources.push(source);
                0usize
            }) += 1;
        }
    }

    // ADR 0076: at most one outgoing "error" edge per node (ambiguous routing otherwise).
    for node_id in error_sources {
        let count = error_edge_counts[node_id];
        if count > 1 {
            errors.push(ValidationError::new(
                ValidationErrorCode::MultipleErrorEdges,
                format!(
                    "Node '{node_id}' has {count} outgoing error edges; at most one is allowed (ambiguous routing)."
                ),
                vec![node_id.to_owned()],
            ));
        }
    }

    if !node_indices.contains_key(def.entry_node_id.as_str()) {
        errors.push(ValidationError::new(
            ValidationErrorCode::MissingEntryNode,
            format!(
                "Entry node '{}' does not exist in nodes.",
                def.entry_node_id
            ),
            vec![def.entry_node_id.0.clone()],
        ));
    }

    for node in &def.nodes {
        let Some(fan) = &node.fan_out else {
            continue;
        };
        for target in &fan.parallel_to {
            if !node_indices.contains_key(target.as_str()) {
                errors.push(ValidationError::new(
                    ValidationErrorCode::InvalidEdgeReference,
                    format!(
                        "Fan-out node '{}' references unknown parallel node '{target}'.",
                        node.id
                    ),
                    vec![node.id.0.clone()],
                ));
            }
        }
        if !node_indices.contains_key(fan.join_at.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!(
                    "Fan-out node '{}' references unknown join node '{}'.",
                    node.id, fan.join_at
                ),
                vec![node.id.0.clone()],
            ));
        }
    }

    if def.recursion_limit.is_none() && has_cycle(def, &node_indices) {
        errors.push(ValidationError::new(
            ValidationErrorCode::CycleDetected,
            "Cycle detected and recursionLimit is missing. Set recursionLimit to acknowledge cyclic execution.",
            vec![def.id.0.clone()],
        ));
    }

    errors
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::ids::{EdgeId, GraphId, NodeId};
    use crate::types::{
        ChannelDefinition, ChannelReducer, EdgeDefinition, EdgeType, FanOut, GraphDefinition,
        NodeDefinition, NodeType,
    };

    use super::*;

    fn node(id: &str, node_type: NodeType) -> NodeDefinition {
        NodeDefinition {
            id: NodeId::from(id),
            node_type,
            label: id.to_owned(),
            producer: None,
            subgraph_id: None,
            input_mapping: None,
            output_mapping: None,
            fan_out: None,
            map_subgraph: None,
            retry_policy: None,
            metadata: None,
        }
    }

    fn edge(
        id: &str,
        from: &str,
        to: &str,
        edge_type: EdgeType,
        condition: Option<&str>,
    ) -> EdgeDefinition {
        EdgeDefinition {
            id: EdgeId::from(id),
            from: NodeId::from(from),
            to: NodeId::from(to),
            edge_type,
            condition: condition.map(|c| c.to_owned()),
        }
    }

    fn graph(
        nodes: Vec<NodeDefinition>,
        edges: Vec<EdgeDefinition>,
        entry: &str,
    ) -> GraphDefinition {
        let mut channels = BTreeMap::new();
        channels.insert(
            "count".to_owned(),
            ChannelDefinition {
                channel_type: "number".to_owned(),
                reducer: ChannelReducer::Replace,
                default: None,
                no_log: false,
            },
        );
        GraphDefinition {
            id: GraphId::from("g"),
            version: "0.0.0".to_owned(),
            name: "g".to_owned(),
            recursion_limit: None,
            channels,
            nodes,
            edges,
            entry_node_id: NodeId::from(entry),
            metadata: None,
        }
    }

    #[test]
    fn accepts_a_well_formed_graph() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("e1", "a", "b", EdgeType::Default, None)],
            "a",
        );
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn cycles_require_a_recursion_limit_even_outside_the_entry_component() {
        let mut def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("loop", "b", "b", EdgeType::Default, None)],
            "a",
        );
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::CycleDetected);
        def.recursion_limit = Some(3);
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn detects_a_back_edge_in_a_deep_graph_without_recursing() {
        // A recursive DFS needs one stack frame per node: 100,000 of them overflow this
        // 256 KiB stack and abort the test binary.
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let nodes = (0..100_000)
                    .map(|i| node(&i.to_string(), NodeType::Action))
                    .collect();
                let edges = (1..100_000)
                    .map(|i| {
                        let id = i.to_string();
                        edge(&id, &(i - 1).to_string(), &id, EdgeType::Default, None)
                    })
                    .collect();
                let mut def = graph(nodes, edges, "0");
                assert!(validate_graph(&def).is_empty());
                def.edges
                    .push(edge("back", "99999", "1", EdgeType::Error, None));
                let errors = validate_graph(&def);
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].code, ValidationErrorCode::CycleDetected);
            })
            .expect("spawn the validation thread")
            .join()
            .expect("validation on a small stack");
    }

    #[test]
    fn requires_a_subgraph_id() {
        let mut def = graph(vec![node("child", NodeType::Subgraph)], vec![], "child");
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::InvalidEdgeReference);
        assert_eq!(errors[0].path, ["child"]);
        def.nodes[0].subgraph_id = Some("nested".into());
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn reports_each_missing_fan_out_target_and_accepts_forward_references() {
        let mut start = node("start", NodeType::Action);
        start.fan_out = Some(FanOut {
            parallel_to: vec!["a".into(), "b".into()],
            join_at: "end".into(),
        });
        let mut def = graph(vec![start, node("a", NodeType::Action)], vec![], "start");
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 2, "{errors:?}");
        for error in errors {
            assert_eq!(error.code, ValidationErrorCode::InvalidEdgeReference);
            assert_eq!(error.path, ["start"]);
        }
        def.nodes.push(node("b", NodeType::Action));
        def.nodes.push(node("end", NodeType::Action));
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn rejects_blank_conditions_on_every_edge_type() {
        for (kind, count) in [
            (EdgeType::Default, 2),
            (EdgeType::Error, 2),
            (EdgeType::Conditional, 3),
        ] {
            let def = graph(
                vec![node("a", NodeType::Action), node("b", NodeType::Action)],
                vec![edge("e1", "a", "b", kind, Some(" \t"))],
                "a",
            );
            let errors = validate_graph(&def);
            assert_eq!(errors.len(), count, "{errors:?}");
            for error in errors {
                assert_eq!(error.code, ValidationErrorCode::InvalidConditionFormat);
                assert_eq!(error.path, ["e1"]);
            }
        }
    }

    fn review_graph() -> GraphDefinition {
        let mut gate = node("review", NodeType::HumanGate);
        gate.producer = Some("draft".into());
        graph(
            vec![
                node("draft", NodeType::Action),
                gate,
                node("other", NodeType::Action),
            ],
            vec![edge("e1", "draft", "review", EdgeType::Default, None)],
            "draft",
        )
    }

    fn assert_invalid_producer(def: &GraphDefinition) {
        let errors = validate_graph(def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            serde_json::to_value(errors[0].code).unwrap(),
            "INVALID_REVISION_PRODUCER"
        );
        assert_eq!(errors[0].path, ["review"]);
    }

    #[test]
    fn rejects_a_missing_revision_producer() {
        let mut def = review_graph();
        def.nodes[1].producer = Some("missing".into());
        assert_invalid_producer(&def);
    }

    #[test]
    fn rejects_a_tool_as_revision_producer() {
        let mut def = review_graph();
        def.nodes[0].node_type = NodeType::Tool;
        assert_invalid_producer(&def);
    }

    #[test]
    fn rejects_a_revision_producer_that_fans_out() {
        let mut def = review_graph();
        def.nodes[0].fan_out = Some(FanOut {
            parallel_to: vec!["other".into()],
            join_at: "review".into(),
        });
        assert_invalid_producer(&def);
    }

    #[test]
    fn rejects_a_revision_producer_targeted_by_fan_out() {
        let mut def = review_graph();
        def.nodes[2].fan_out = Some(FanOut {
            parallel_to: vec!["draft".into()],
            join_at: "review".into(),
        });
        assert_invalid_producer(&def);
    }

    #[test]
    fn requires_a_single_default_edge_from_the_producer_to_the_gate() {
        let mut def = review_graph();
        for edges in [
            vec![],
            vec![edge("e1", "draft", "other", EdgeType::Default, None)],
            vec![edge(
                "e1",
                "draft",
                "review",
                EdgeType::Conditional,
                Some("ready"),
            )],
            vec![
                edge("e1", "draft", "review", EdgeType::Default, None),
                edge("e2", "draft", "other", EdgeType::Error, None),
            ],
        ] {
            def.edges = edges;
            assert_invalid_producer(&def);
        }
    }

    #[test]
    fn accepts_action_and_agent_revision_producers() {
        let mut def = review_graph();
        for kind in [NodeType::Action, NodeType::Agent] {
            def.nodes[0].node_type = kind;
            assert!(validate_graph(&def).is_empty());
        }
    }

    #[test]
    fn accepts_a_gate_without_a_revision_producer() {
        let mut def = review_graph();
        def.nodes[1].producer = None;
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn flags_a_dangling_edge_reference() {
        let def = graph(
            vec![node("a", NodeType::Action)],
            vec![edge("e1", "a", "ghost", EdgeType::Default, None)],
            "a",
        );
        let errors = validate_graph(&def);
        assert!(errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::InvalidEdgeReference));
    }

    #[test]
    fn flags_a_missing_entry_node() {
        let def = graph(vec![node("a", NodeType::Action)], vec![], "nope");
        let errors = validate_graph(&def);
        assert!(errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::MissingEntryNode));
    }

    #[test]
    fn flags_a_conditional_edge_without_a_condition() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("e1", "a", "b", EdgeType::Conditional, None)],
            "a",
        );
        let errors = validate_graph(&def);
        assert!(errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::InvalidConditionFormat));
    }

    #[test]
    fn flags_duplicate_node_ids() {
        let def = graph(
            vec![node("a", NodeType::Action), node("a", NodeType::Agent)],
            vec![],
            "a",
        );
        let errors = validate_graph(&def);
        assert!(errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::DuplicateNodeId));
    }

    #[test]
    fn accepts_a_single_error_edge_per_node() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("e1", "a", "b", EdgeType::Error, None)],
            "a",
        );
        let errors = validate_graph(&def);
        assert!(!errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::MultipleErrorEdges));
    }

    #[test]
    fn flags_a_node_with_two_outgoing_error_edges() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![
                edge("e1", "a", "b", EdgeType::Error, None),
                edge("e2", "a", "b", EdgeType::Error, None),
            ],
            "a",
        );
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::MultipleErrorEdges);
        assert_eq!(errors[0].path, ["a"]);
    }

    #[test]
    fn counts_only_error_edges_toward_the_error_edge_limit() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![
                edge("e1", "a", "b", EdgeType::Error, None),
                edge("e2", "a", "b", EdgeType::Conditional, Some("ready")),
            ],
            "a",
        );
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn blank_conditions_match_javascript_trim() {
        // String.trim strips the BOM and keeps NEXT LINE; an empty string is blank.
        for (condition, blank) in [("", true), ("\u{feff}", true), ("\u{85}", false)] {
            let def = graph(
                vec![node("a", NodeType::Action), node("b", NodeType::Action)],
                vec![edge("e1", "a", "b", EdgeType::Default, Some(condition))],
                "a",
            );
            let errors = validate_graph(&def);
            assert_eq!(errors.len(), if blank { 2 } else { 0 }, "{condition:?}");
        }
    }

    #[test]
    fn a_conditional_edge_without_a_condition_gets_the_schema_and_structural_errors() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![edge("e1", "a", "b", EdgeType::Conditional, None)],
            "a",
        );
        let messages: Vec<_> = validate_graph(&def)
            .into_iter()
            .map(|e| {
                assert_eq!(e.code, ValidationErrorCode::InvalidConditionFormat);
                assert_eq!(e.path, ["e1"]);
                e.message
            })
            .collect();
        assert_eq!(
            messages,
            [
                "Conditional edges require a named condition string.",
                "Conditional edge 'e1' must declare a non-empty named condition.",
            ]
        );
    }

    #[test]
    fn a_duplicate_node_reports_only_the_duplicate() {
        let mut first = node("child", NodeType::Subgraph);
        first.subgraph_id = Some("nested".into());
        let def = graph(
            vec![first, node("child", NodeType::Subgraph)],
            vec![],
            "child",
        );
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::DuplicateNodeId);
        assert_eq!(errors[0].path, ["child"]);
    }

    #[test]
    fn ignores_a_producer_on_a_node_that_is_not_a_gate() {
        let mut def = review_graph();
        def.nodes[2].producer = Some("draft".into());
        assert!(validate_graph(&def).is_empty());
    }

    #[test]
    fn flags_a_duplicate_edge_id() {
        let def = graph(
            vec![node("a", NodeType::Action), node("b", NodeType::Action)],
            vec![
                edge("e1", "a", "b", EdgeType::Default, None),
                edge("e1", "a", "b", EdgeType::Error, None),
            ],
            "a",
        );
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::DuplicateEdgeId);
        assert_eq!(errors[0].path, ["e1"]);
    }

    #[test]
    fn flags_an_edge_from_an_unknown_source() {
        let def = graph(
            vec![node("a", NodeType::Action)],
            vec![edge("e1", "ghost", "a", EdgeType::Default, None)],
            "a",
        );
        let errors = validate_graph(&def);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ValidationErrorCode::InvalidEdgeReference);
        assert_eq!(errors[0].path, ["e1"]);
    }
}
