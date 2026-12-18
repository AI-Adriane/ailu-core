//! Public-API contract of the DSL compiler: parser defaults, validator diagnostics and
//! the `compile_graph_yaml` error surface.

use ailu_graph_ailu::{
    build_graph_ast, compile_graph_yaml, is_valid_semver, parse_versioned_ref, validate_graph_ast,
    DiagnosticCode, DslError, GraphAst, Severity, VersionedRef,
};
use ailu_graph_core::{ChannelReducer, EdgeType, NodeType};
use serde_json::{json, Value};

fn ast_of(raw: Value) -> GraphAst {
    build_graph_ast(&raw, "graph.yaml")
}

fn graph_with(nodes: Value, edges: Value) -> Value {
    json!({
        "id": "g", "version": "1.0.0", "name": "graph", "entryNodeId": "a",
        "channels": {}, "nodes": nodes, "edges": edges
    })
}

fn action(id: &str) -> Value {
    json!({ "id": id, "type": "action", "label": id })
}

fn edge(id: &str, from: &str, to: &str) -> Value {
    json!({ "id": id, "from": from, "to": to, "type": "default" })
}

fn codes(ast: &GraphAst) -> Vec<DiagnosticCode> {
    validate_graph_ast(ast).iter().map(|d| d.code).collect()
}

// --- parser -------------------------------------------------------------------------

#[test]
fn a_version_is_three_non_empty_runs_of_ascii_digits() {
    assert!(is_valid_semver("1.2.3"));
    assert!(is_valid_semver("10.20.30"));
    for bad in [
        "1..0",
        "1.0.",
        ".1.0",
        "1.0",
        "1.0.0.0",
        "1.0.0a",
        "1.0.0-beta",
        "+1.0.0",
        "a.b.c",
        "",
    ] {
        assert!(!is_valid_semver(bad), "{bad:?} must be rejected");
    }
    assert_eq!(parse_versioned_ref("a@1..0"), None);
    assert_eq!(
        parse_versioned_ref("risk@1.0.0"),
        Some(VersionedRef {
            id: "risk".into(),
            version: "1.0.0".into()
        })
    );
}

#[test]
fn every_node_type_name_maps_to_its_type_and_anything_else_to_action() {
    let ast = ast_of(json!({
        "nodes": [
            { "id": "1", "type": "action" },
            { "id": "2", "type": "agent" },
            { "id": "3", "type": "tool" },
            { "id": "4", "type": "human-gate" },
            { "id": "5", "type": "subgraph" },
            { "id": "6", "type": "wizard" },
            { "id": "7", "type": 3 },
            { "id": "8" },
        ]
    }));
    let types: Vec<NodeType> = ast.nodes.iter().map(|n| n.node_type).collect();
    assert_eq!(
        types,
        [
            NodeType::Action,
            NodeType::Agent,
            NodeType::Tool,
            NodeType::HumanGate,
            NodeType::Subgraph,
            NodeType::Action,
            NodeType::Action,
            NodeType::Action,
        ]
    );
}

#[test]
fn a_subgraph_reference_that_is_not_a_versioned_ref_is_dropped() {
    let ast = ast_of(json!({
        "nodes": [
            { "id": "s", "type": "subgraph", "graph": "risk@1.0" },
            { "id": "t", "type": "subgraph", "graph": 7 },
        ]
    }));
    assert!(ast.nodes.iter().all(|n| n.subgraph.is_none()));
}

#[test]
fn channels_default_to_unknown_type_replace_reducer_and_no_default() {
    let ast = ast_of(json!({
        "channels": {
            "bare": {},
            "typed": { "type": "messages", "reducer": "append" },
            "merged": { "type": "object", "reducer": "merge", "default": {} },
            "odd": { "type": 4, "reducer": "sum" },
            "nulled": { "default": null },
            "scalar": 5,
        }
    }));
    let channel = |name: &str| ast.channels.iter().find(|c| c.name == name).unwrap();

    let bare = channel("bare");
    assert_eq!(bare.channel_type, "unknown");
    assert_eq!(bare.reducer, ChannelReducer::Replace);
    assert_eq!(bare.default, None);

    assert_eq!(channel("typed").channel_type, "messages");
    assert_eq!(channel("typed").reducer, ChannelReducer::Append);
    assert_eq!(channel("merged").reducer, ChannelReducer::Merge);
    assert_eq!(channel("merged").default, Some(json!({})));

    assert_eq!(channel("odd").channel_type, "unknown");
    assert_eq!(channel("odd").reducer, ChannelReducer::Replace);
    // A present-but-null `default` is kept, like in the TS parser.
    assert_eq!(channel("nulled").default, Some(Value::Null));

    assert_eq!(channel("scalar").channel_type, "unknown");
    assert_eq!(channel("scalar").default, None);
}

#[test]
fn recursion_limit_keeps_a_u32_and_ignores_other_types() {
    let limit = |value: Value| ast_of(json!({ "recursionLimit": value })).recursion_limit;
    assert_eq!(limit(json!(1)), Some(1));
    assert_eq!(limit(json!(7)), Some(7));
    assert_eq!(limit(json!(u32::MAX)), Some(u32::MAX));
    assert_eq!(limit(json!("5")), None);
    assert_eq!(limit(Value::Null), None);
}

#[test]
fn an_empty_condition_string_is_kept_and_a_non_string_condition_is_dropped() {
    let ast = ast_of(json!({
        "edges": [
            { "id": "e1", "condition": "" },
            { "id": "e2", "condition": 1 },
            { "id": "e3" },
            { "id": "e4", "type": "conditional", "condition": "ok" },
            { "id": "e5", "type": "retry" },
        ]
    }));
    let values: Vec<Option<&str>> = ast
        .edges
        .iter()
        .map(|e| e.condition.as_ref().map(|c| c.value.as_str()))
        .collect();
    assert_eq!(values, [Some(""), None, None, Some("ok"), None]);
    assert_eq!(ast.edges[3].edge_type, EdgeType::Conditional);
    assert_eq!(ast.edges[4].edge_type, EdgeType::Default);
}

#[test]
fn a_document_that_is_not_a_mapping_yields_the_empty_graph() {
    for raw in [json!([1, 2]), json!("text"), Value::Null] {
        let ast = ast_of(raw);
        assert_eq!(ast.id, "");
        assert_eq!(ast.entry_node_id, "");
        assert!(ast.nodes.is_empty() && ast.edges.is_empty() && ast.channels.is_empty());
    }
}

// --- validator ----------------------------------------------------------------------

#[test]
fn a_blank_condition_is_an_error_but_a_padded_one_is_fine() {
    for blank in ["", "   ", "\t\n"] {
        let ast = ast_of(graph_with(
            json!([action("a"), action("b")]),
            json!([{ "id": "e1", "from": "a", "to": "b", "type": "conditional", "condition": blank }]),
        ));
        let diagnostics = validate_graph_ast(&ast);
        assert_eq!(diagnostics.len(), 1, "{blank:?}");
        assert_eq!(diagnostics[0].code, DiagnosticCode::EdgeConditionEmpty);
        assert_eq!(diagnostics[0].severity, Severity::Error);
        assert_eq!(diagnostics[0].message, "Edge 'e1' has an empty condition.");
        assert_eq!(diagnostics[0].loc.to_string(), "graph.yaml:1:1");
    }
    let padded = ast_of(graph_with(
        json!([action("a"), action("b")]),
        json!([{ "id": "e1", "from": "a", "to": "b", "type": "conditional", "condition": " ok " }]),
    ));
    assert!(validate_graph_ast(&padded).is_empty());
}

#[test]
fn an_edge_is_flagged_when_either_endpoint_is_unknown() {
    let from_unknown = ast_of(graph_with(
        json!([action("a")]),
        json!([edge("e1", "ghost", "a")]),
    ));
    let to_unknown = ast_of(graph_with(
        json!([action("a")]),
        json!([edge("e1", "a", "ghost")]),
    ));
    let both_known = ast_of(graph_with(
        json!([action("a"), action("b")]),
        json!([edge("e1", "a", "b")]),
    ));
    assert_eq!(codes(&from_unknown), [DiagnosticCode::EdgeNodeNotFound]);
    assert_eq!(codes(&to_unknown), [DiagnosticCode::EdgeNodeNotFound]);
    assert!(codes(&both_known).is_empty());
}

#[test]
fn a_hand_built_subgraph_ref_with_a_bad_version_is_reported() {
    let mut ast = ast_of(graph_with(
        json!([{ "id": "a", "type": "subgraph", "graph": "risk@1.0.0" }]),
        json!([]),
    ));
    assert!(validate_graph_ast(&ast).is_empty());

    ast.nodes[0].subgraph.as_mut().unwrap().version = "1.0".into();
    let diagnostics = validate_graph_ast(&ast);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code,
        DiagnosticCode::SubgraphRefVersionInvalid
    );
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(
        diagnostics[0].message,
        "Subgraph ref version '1.0' is invalid semver."
    );
}

#[test]
fn a_subgraph_node_without_a_reference_names_the_node() {
    let ast = ast_of(graph_with(
        json!([{ "id": "a", "type": "subgraph" }]),
        json!([]),
    ));
    let diagnostics = validate_graph_ast(&ast);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, DiagnosticCode::SubgraphRefRequired);
    assert_eq!(
        diagnostics[0].message,
        "Subgraph node 'a' requires a graph reference."
    );
}

#[test]
fn a_diamond_is_not_a_cycle_but_a_loop_behind_the_first_node_is() {
    let diamond = ast_of(graph_with(
        json!([action("a"), action("b"), action("c"), action("d")]),
        json!([
            edge("e1", "a", "b"),
            edge("e2", "a", "c"),
            edge("e3", "b", "d"),
            edge("e4", "c", "d")
        ]),
    ));
    assert!(validate_graph_ast(&diamond).is_empty());

    // The loop sits behind the first node; scanning from `a` alone would miss it.
    let late = ast_of(graph_with(
        json!([action("a"), action("b"), action("c")]),
        json!([edge("e1", "b", "c"), edge("e2", "c", "b")]),
    ));
    assert_eq!(codes(&late), [DiagnosticCode::CycleWithoutRecursionLimit]);
}

#[test]
fn a_cycle_without_a_limit_is_a_warning_with_a_fixed_message() {
    let ast = ast_of(graph_with(
        json!([action("a")]),
        json!([edge("e1", "a", "a")]),
    ));
    let diagnostics = validate_graph_ast(&ast);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert_eq!(
        diagnostics[0].message,
        "Graph contains cycles but recursionLimit is missing."
    );
    assert_eq!(diagnostics[0].loc.to_string(), "graph.yaml:1:1");
}

#[test]
fn findings_come_in_rule_order_with_every_edge_finding_before_node_findings() {
    let ast = ast_of(json!({
        "id": "g", "version": "1.0.0", "name": "n", "entryNodeId": "ghost",
        "nodes": [{ "id": "a", "type": "subgraph" }],
        "edges": [
            { "id": "e1", "from": "a", "to": "nowhere", "type": "conditional", "condition": " " },
            { "id": "e2", "from": "a", "to": "a" },
        ]
    }));
    let diagnostics = validate_graph_ast(&ast);
    assert_eq!(
        diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
        [
            DiagnosticCode::EntryNodeNotFound,
            DiagnosticCode::EdgeNodeNotFound,
            DiagnosticCode::EdgeConditionEmpty,
            DiagnosticCode::SubgraphRefRequired,
            DiagnosticCode::CycleWithoutRecursionLimit,
        ]
    );
    assert_eq!(diagnostics[0].message, "Entry node 'ghost' does not exist.");
}

// --- compiler -----------------------------------------------------------------------

const MISSING_ENTRY_AND_BLANK_CONDITION: &str = r#"
id: g
version: 1.0.0
name: Demo
entryNodeId: ghost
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
    type: conditional
    condition: "  "
"#;

#[test]
fn dsl_errors_carry_the_graph_yaml_location_and_render_one_line_each() {
    let error = compile_graph_yaml(MISSING_ENTRY_AND_BLANK_CONDITION).unwrap_err();
    let DslError::DslValidation(diagnostics) = &error else {
        panic!("expected a DSL validation error, got {error:?}");
    };
    assert_eq!(diagnostics.len(), 2);
    assert!(diagnostics.iter().all(|d| d.loc.file == "graph.yaml"));
    assert_eq!(
        error.to_string(),
        "graph DSL validation failed: Entry node 'ghost' does not exist. (graph.yaml:1:1); \
         Edge 'e1' has an empty condition. (graph.yaml:1:1)"
    );
}

#[test]
fn a_warning_is_not_collected_into_the_dsl_error() {
    let yaml = MISSING_ENTRY_AND_BLANK_CONDITION.replace("to: b", "to: a");
    let Err(DslError::DslValidation(diagnostics)) = compile_graph_yaml(&yaml) else {
        panic!("expected a DSL validation error");
    };
    // `a -> a` is a cycle warning; only the two errors are reported.
    assert!(diagnostics.iter().all(|d| d.severity == Severity::Error));
    assert_eq!(diagnostics.len(), 2);
}

#[test]
fn structural_errors_render_every_message_joined_by_semicolons() {
    let yaml = r#"
id: g
version: 1.0.0
name: Demo
entryNodeId: n1
nodes:
  - { id: n1, type: action, label: A }
  - { id: n1, type: action, label: B }
  - { id: n2, type: action, label: C }
  - { id: n2, type: action, label: D }
"#;
    let error = compile_graph_yaml(yaml).unwrap_err();
    let DslError::StructuralValidation(errors) = &error else {
        panic!("expected a structural validation error, got {error:?}");
    };
    assert_eq!(errors.len(), 2, "{errors:?}");
    // Only the parts common to the TS compiler are pinned: every message appears, in order,
    // separated by "; ". The TS compiler also appends " (at <path>)" to each message.
    let rendered = error.to_string();
    let rest = rendered
        .strip_prefix("graph structural validation failed: ")
        .expect("prefix");
    let (first, second) = rest.split_once("; ").expect("two messages joined by '; '");
    assert!(first.starts_with(&errors[0].message), "{rendered}");
    assert!(second.starts_with(&errors[1].message), "{rendered}");
}

#[test]
fn a_yaml_syntax_error_keeps_the_parser_detail() {
    let error = compile_graph_yaml("id: graph-1\nnodes: [ {id: n1").unwrap_err();
    let DslError::Parse(detail) = &error else {
        panic!("expected a parse error, got {error:?}");
    };
    assert!(!detail.is_empty());
    assert_eq!(
        error.to_string(),
        format!("failed to parse graph YAML: {detail}")
    );
}
