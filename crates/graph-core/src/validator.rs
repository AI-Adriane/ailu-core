//! Structural validation of a [`GraphDefinition`]. Mirrors the TS `validateGraph`:
//! returns every problem found rather than failing on the first.

use std::collections::{HashMap, HashSet};

use crate::error::{ValidationError, ValidationErrorCode};
use crate::types::{EdgeType, GraphDefinition, NodeType};

/// Validate a graph definition. An empty vec means the graph is structurally sound.
pub fn validate_graph(def: &GraphDefinition) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    let mut node_ids: HashSet<&str> = HashSet::new();
    for node in &def.nodes {
        if !node_ids.insert(node.id.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::DuplicateNodeId,
                format!("Duplicate node id '{}'.", node.id),
                vec![node.id.0.clone()],
            ));
            continue;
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
    for edge in &def.edges {
        if !edge_ids.insert(edge.id.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::DuplicateEdgeId,
                format!("Duplicate edge id '{}'.", edge.id),
                vec![edge.id.0.clone()],
            ));
        }
        if !node_ids.contains(edge.from.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!(
                    "Edge '{}' references unknown node '{}'.",
                    edge.id, edge.from
                ),
                vec![edge.id.0.clone()],
            ));
        }
        if !node_ids.contains(edge.to.as_str()) {
            errors.push(ValidationError::new(
                ValidationErrorCode::InvalidEdgeReference,
                format!("Edge '{}' references unknown node '{}'.", edge.id, edge.to),
                vec![edge.id.0.clone()],
            ));
        }
        if edge.edge_type == EdgeType::Conditional {
            let valid = edge
                .condition
                .as_ref()
                .map(|condition| !condition.trim().is_empty())
                .unwrap_or(false);
            if !valid {
                errors.push(ValidationError::new(
                    ValidationErrorCode::InvalidConditionFormat,
                    format!(
                        "Conditional edge '{}' requires a non-empty named condition.",
                        edge.id
                    ),
                    vec![edge.id.0.clone()],
                ));
            }
        }
    }

    // ADR 0076: at most one outgoing "error" edge per node (ambiguous routing otherwise).
    let mut error_edge_count_by_node: HashMap<&str, u32> = HashMap::new();
    for edge in &def.edges {
        if edge.edge_type == EdgeType::Error {
            *error_edge_count_by_node
                .entry(edge.from.as_str())
                .or_insert(0) += 1;
        }
    }
    for (node_id, count) in &error_edge_count_by_node {
        if *count > 1 {
            errors.push(ValidationError::new(
                ValidationErrorCode::MultipleErrorEdges,
                format!(
                    "Node '{}' has {} outgoing error edges; at most one is allowed.",
                    node_id, count
                ),
                vec![(*node_id).to_owned()],
            ));
        }
    }

    if !node_ids.contains(def.entry_node_id.as_str()) {
        errors.push(ValidationError::new(
            ValidationErrorCode::MissingEntryNode,
            format!(
                "Entry node '{}' is not declared in the graph.",
                def.entry_node_id
            ),
            vec![def.entry_node_id.0.clone()],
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
        assert!(errors
            .iter()
            .any(|e| e.code == ValidationErrorCode::MultipleErrorEdges));
    }
}
