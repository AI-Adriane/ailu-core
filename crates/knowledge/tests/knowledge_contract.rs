//! Public-API contract of `ailu-knowledge`: edge building, graph projection, traversal,
//! cosine ranking, namespace scoping of the in-memory store, and the wire shapes.

use std::collections::BTreeSet;

use ailu_knowledge::{
    adjacency, build_edges, build_graph, cosine_similarity, neighbors, resolve_target_id,
    InMemoryKnowledgeStore, KbDocument, KbGraph, KbGraphEdge, KbGraphNode, KbRelation, KbSearchHit,
    KnowledgeStore,
};
use ailu_okf::Relation;
use serde_json::json;

fn doc(id: &str, ns: &str, doc_type: &str, title: Option<&str>) -> KbDocument {
    KbDocument {
        id: id.to_owned(),
        namespace: ns.to_owned(),
        content: format!("content of {id}"),
        doc_type: doc_type.to_owned(),
        title: title.map(str::to_owned),
        description: None,
        resource: None,
        timestamp: None,
        path: None,
        tags: None,
        links: None,
        created_at: "0".to_owned(),
    }
}

fn edge(from: &str, to: &str, edge_type: &str) -> KbGraphEdge {
    KbGraphEdge {
        from: from.to_owned(),
        to: to.to_owned(),
        edge_type: edge_type.to_owned(),
    }
}

fn node(id: &str) -> KbGraphNode {
    KbGraphNode {
        id: id.to_owned(),
        node_type: "n".to_owned(),
        title: None,
    }
}

fn relation(relation_type: &str, target: &str) -> Relation {
    Relation {
        relation_type: relation_type.to_owned(),
        target: target.to_owned(),
    }
}

fn node_ids(graph: &KbGraph) -> Vec<&str> {
    graph.nodes.iter().map(|n| n.id.as_str()).collect()
}

fn hit_ids(hits: &[KbSearchHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.id.as_str()).collect()
}

fn assert_close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
}

// ---------------------------------------------------------------------------
// resolve_target_id / build_edges
// ---------------------------------------------------------------------------

#[test]
fn only_one_leading_slash_is_stripped_from_a_target() {
    assert_eq!(resolve_target_id("kb", "//a.md"), "kb:/a.md");
    assert_eq!(resolve_target_id("kb", "a/b.md"), "kb:a/b.md");
}

#[test]
fn a_link_and_a_relation_to_the_same_target_are_two_edges() {
    let edges = build_edges(
        "kb",
        "s",
        &["/a.md".to_owned()],
        &[relation("cites", "/a.md")],
    );
    assert_eq!(
        edges,
        vec![
            edge("s", "kb:a.md", "references"),
            edge("s", "kb:a.md", "cites")
        ]
    );
}

#[test]
fn links_to_different_targets_are_distinct_edges() {
    let edges = build_edges("kb", "s", &["/a.md".to_owned(), "/b.md".to_owned()], &[]);
    assert_eq!(
        edges,
        vec![
            edge("s", "kb:a.md", "references"),
            edge("s", "kb:b.md", "references")
        ]
    );
}

#[test]
fn a_relation_keeps_its_own_type_and_repeated_relations_collapse() {
    let edges = build_edges(
        "kb",
        "s",
        &[],
        &[
            relation("cites", "/a.md"),
            relation("cites", "a.md"),
            relation("extends", "/a.md"),
        ],
    );
    assert_eq!(
        edges,
        vec![
            edge("s", "kb:a.md", "cites"),
            edge("s", "kb:a.md", "extends")
        ]
    );
}

// ---------------------------------------------------------------------------
// build_graph
// ---------------------------------------------------------------------------

#[test]
fn build_graph_projects_id_type_and_title_and_keeps_edges_in_order() {
    let edges = vec![edge("a", "b", "r1"), edge("b", "a", "r2")];
    let graph = build_graph(
        &[
            doc("a", "kb", "note", Some("Alpha")),
            doc("b", "kb", "doc", None),
        ],
        &edges,
    );
    assert_eq!(
        graph.nodes,
        vec![
            KbGraphNode {
                id: "a".to_owned(),
                node_type: "note".to_owned(),
                title: Some("Alpha".to_owned())
            },
            KbGraphNode {
                id: "b".to_owned(),
                node_type: "doc".to_owned(),
                title: None
            },
        ]
    );
    assert_eq!(graph.edges, edges);
}

// ---------------------------------------------------------------------------
// neighbors
// ---------------------------------------------------------------------------

fn chain() -> KbGraph {
    KbGraph {
        nodes: ["z", "a", "b", "c"].into_iter().map(node).collect(),
        edges: vec![
            edge("z", "a", "r"),
            edge("a", "b", "r"),
            edge("b", "c", "r"),
        ],
    }
}

#[test]
fn depth_zero_returns_only_the_seed_and_no_edge() {
    let sub = neighbors(&chain(), "a", 0);
    assert_eq!(node_ids(&sub), ["a"]);
    assert!(sub.edges.is_empty());
}

#[test]
fn depth_one_keeps_only_edges_between_reached_nodes() {
    let sub = neighbors(&chain(), "a", 1);
    assert_eq!(node_ids(&sub), ["a", "b"]);
    // z -> a (z not reached) and b -> c (c not reached) are out.
    assert_eq!(sub.edges, vec![edge("a", "b", "r")]);
}

#[test]
fn edges_are_followed_outwards_only() {
    let sub = neighbors(&chain(), "b", 5);
    assert_eq!(node_ids(&sub), ["b", "c"]);
    assert_eq!(sub.edges, vec![edge("b", "c", "r")]);
}

#[test]
fn a_cycle_does_not_duplicate_nodes_or_edges() {
    let graph = KbGraph {
        nodes: ["a", "b"].into_iter().map(node).collect(),
        edges: vec![edge("a", "b", "r"), edge("b", "a", "r")],
    };
    let sub = neighbors(&graph, "a", 4);
    assert_eq!(node_ids(&sub), ["a", "b"]);
    assert_eq!(sub.edges, graph.edges);
}

#[test]
fn an_edge_between_two_reached_nodes_is_kept() {
    // a -> b, a -> c, b -> c: at depth 1 both b and c are reached, so b -> c stays.
    let graph = KbGraph {
        nodes: ["a", "b", "c"].into_iter().map(node).collect(),
        edges: vec![
            edge("a", "b", "r"),
            edge("a", "c", "r"),
            edge("b", "c", "r"),
        ],
    };
    assert_eq!(neighbors(&graph, "a", 1).edges, graph.edges);
}

// ---------------------------------------------------------------------------
// cosine_similarity
// ---------------------------------------------------------------------------

#[test]
fn cosine_is_scale_invariant_and_signed() {
    assert_close(cosine_similarity(&[2.0, 0.0], &[1.0, 0.0]), 1.0);
    assert_close(cosine_similarity(&[3.0, 4.0], &[3.0, 4.0]), 1.0);
    assert_close(cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]), -1.0);
    assert_close(cosine_similarity(&[1.0, 0.0], &[1.0, 1.0]), 0.5_f64.sqrt());
}

#[test]
fn orthogonal_vectors_score_zero() {
    assert_close(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
}

#[test]
fn degenerate_inputs_score_zero() {
    assert_eq!(cosine_similarity(&[], &[]), 0.0);
    assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0]), 0.0);
    assert_eq!(cosine_similarity(&[1.0], &[1.0, 0.0]), 0.0);
    assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
    assert_eq!(cosine_similarity(&[1.0, 1.0], &[0.0, 0.0]), 0.0);
}

// ---------------------------------------------------------------------------
// InMemoryKnowledgeStore: documents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_document_is_found_by_namespace_and_id_together() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("x", "a", "note", None), vec![1.0])
        .await;
    assert_eq!(
        store.get_document("a", "x").await,
        Some(doc("x", "a", "note", None))
    );
    assert_eq!(store.get_document("b", "x").await, None);
    assert_eq!(store.get_document("a", "y").await, None);
    assert_eq!(store.get_document("b", "y").await, None);
}

#[tokio::test]
async fn the_same_id_in_two_namespaces_is_two_documents() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("x", "a", "note", Some("in a")), vec![1.0])
        .await;
    store
        .put_document(doc("x", "b", "note", Some("in b")), vec![1.0])
        .await;
    store
        .put_document(doc("y", "a", "note", Some("other id")), vec![1.0])
        .await;
    assert_eq!(store.list_documents("a").await.len(), 2);
    assert_eq!(store.list_documents("b").await.len(), 1);
    let in_a = store.get_document("a", "x").await.unwrap();
    assert_eq!(in_a.title.as_deref(), Some("in a"));
    let in_b = store.get_document("b", "x").await.unwrap();
    assert_eq!(in_b.title.as_deref(), Some("in b"));
}

#[tokio::test]
async fn putting_a_document_again_replaces_it_in_place_with_its_embedding() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("first", "kb", "note", None), vec![1.0, 0.0])
        .await;
    store
        .put_document(doc("second", "kb", "note", None), vec![0.0, 1.0])
        .await;
    let mut updated = doc("first", "kb", "note", Some("updated"));
    updated.content = "new content".to_owned();
    store.put_document(updated.clone(), vec![0.0, 1.0]).await;

    let listed = store.list_documents("kb").await;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0], updated); // same slot, new value
    assert_eq!(listed[1].id, "second");
    assert_eq!(store.get_document("kb", "first").await, Some(updated));
    // The old embedding is gone: `first` now points where `second` does.
    let hits = store.search("kb", &[0.0, 1.0], 2).await;
    assert_close(hits[0].score, 1.0);
    assert_close(hits[1].score, 1.0);
}

#[tokio::test]
async fn documents_are_listed_per_namespace_in_insertion_order() {
    let store = InMemoryKnowledgeStore::new();
    for (id, ns) in [("c", "a"), ("x", "b"), ("a", "a"), ("y", "b"), ("b", "a")] {
        store
            .put_document(doc(id, ns, "note", None), vec![1.0])
            .await;
    }
    let ids = |docs: Vec<KbDocument>| docs.into_iter().map(|d| d.id).collect::<Vec<_>>();
    assert_eq!(ids(store.list_documents("a").await), ["c", "a", "b"]);
    assert_eq!(ids(store.list_documents("b").await), ["x", "y"]);
    assert!(store.list_documents("missing").await.is_empty());
}

#[tokio::test]
async fn the_graph_of_a_namespace_only_has_its_own_documents() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("p", "a", "note", None), vec![1.0])
        .await;
    store
        .put_document(doc("q", "b", "note", None), vec![1.0])
        .await;
    assert_eq!(node_ids(&store.graph("a").await), ["p"]);
    assert_eq!(node_ids(&store.graph("b").await), ["q"]);
}

// ---------------------------------------------------------------------------
// InMemoryKnowledgeStore: relations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edges_differing_only_by_type_or_target_are_both_stored() {
    let store = InMemoryKnowledgeStore::new();
    let edges = vec![
        edge("s", "t", "cites"),
        edge("s", "t", "extends"),
        edge("s", "u", "cites"),
    ];
    store.set_relations("kb", "s", edges.clone()).await;
    assert_eq!(store.list_relations("kb").await, edges);
}

#[tokio::test]
async fn two_documents_may_link_to_the_same_target_with_the_same_type() {
    let store = InMemoryKnowledgeStore::new();
    store
        .set_relations("kb", "a", vec![edge("a", "t", "references")])
        .await;
    store
        .set_relations("kb", "b", vec![edge("b", "t", "references")])
        .await;
    assert_eq!(
        store.list_relations("kb").await,
        vec![edge("a", "t", "references"), edge("b", "t", "references")]
    );
}

#[tokio::test]
async fn an_edge_already_stored_is_not_stored_twice() {
    let store = InMemoryKnowledgeStore::new();
    let shared = edge("s", "t", "references");
    store.set_relations("kb", "s", vec![shared.clone()]).await;
    // Another document's write that repeats the same edge triple adds nothing.
    store
        .set_relations("kb", "other", vec![shared.clone()])
        .await;
    assert_eq!(store.list_relations("kb").await, vec![shared]);
}

// ---------------------------------------------------------------------------
// InMemoryKnowledgeStore: search
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_search_hit_carries_the_document_fields_and_the_cosine_score() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(
            doc("refunds", "kb", "policy", Some("Refunds")),
            vec![1.0, 1.0],
        )
        .await;
    let hits = store.search("kb", &[1.0, 0.0], 5).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "refunds");
    assert_eq!(hits[0].content, "content of refunds");
    assert_eq!(hits[0].doc_type.as_deref(), Some("policy"));
    assert_eq!(hits[0].title.as_deref(), Some("Refunds"));
    assert_close(hits[0].score, 0.5_f64.sqrt());
}

#[tokio::test]
async fn a_hit_without_title_has_no_title() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("a", "kb", "note", None), vec![1.0])
        .await;
    assert_eq!(store.search("kb", &[1.0], 1).await[0].title, None);
}

#[tokio::test]
async fn search_only_sees_the_asked_namespace() {
    let store = InMemoryKnowledgeStore::new();
    store
        .put_document(doc("mine", "a", "note", None), vec![0.0, 1.0])
        .await;
    store
        .put_document(doc("theirs", "b", "note", None), vec![1.0, 0.0])
        .await;
    let hits = store.search("a", &[1.0, 0.0], 10).await;
    assert_eq!(
        hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
        ["mine"]
    );
    assert!(store.search("missing", &[1.0, 0.0], 10).await.is_empty());
}

#[tokio::test]
async fn search_returns_at_most_k_best_hits_best_first() {
    let store = InMemoryKnowledgeStore::new();
    // Inserted worst to best; angles to the query [1, 0] grow with the index.
    for (id, embedding) in [
        ("far", [0.0, 1.0]),
        ("mid", [1.0, 1.0]),
        ("near", [1.0, 0.1]),
    ] {
        store
            .put_document(doc(id, "kb", "note", None), embedding.to_vec())
            .await;
    }
    let ids = |hits: Vec<KbSearchHit>| hits.into_iter().map(|h| h.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.search("kb", &[1.0, 0.0], 3).await),
        ["near", "mid", "far"]
    );
    assert_eq!(
        ids(store.search("kb", &[1.0, 0.0], 2).await),
        ["near", "mid"]
    );
    assert_eq!(ids(store.search("kb", &[1.0, 0.0], 1).await), ["near"]);
    assert!(store.search("kb", &[1.0, 0.0], 0).await.is_empty());
    assert_eq!(store.search("kb", &[1.0, 0.0], 99).await.len(), 3);
}

#[tokio::test]
async fn search_ranks_nan_scores_last_before_limiting_hits() {
    let store = InMemoryKnowledgeStore::new();
    for (id, embedding) in [
        ("nan", [f64::NAN, 0.0]),
        ("mid", [1.0, 1.0]),
        ("high", [1.0, 0.0]),
    ] {
        store
            .put_document(doc(id, "kb", "note", None), embedding.to_vec())
            .await;
    }

    assert_eq!(hit_ids(&store.search("kb", &[1.0, 0.0], 1).await), ["high"]);
    let hits = store.search("kb", &[1.0, 0.0], 3).await;
    assert_eq!(hit_ids(&hits), ["high", "mid", "nan"]);
    assert!(hits[2].score.is_nan());
}

#[tokio::test]
async fn search_keeps_insertion_order_for_ties_among_negative_and_nan_scores() {
    let store = InMemoryKnowledgeStore::new();
    for (id, component) in [
        ("z", -1.0),
        ("nan1", f64::NAN),
        ("a", -1.0),
        ("nan2", f64::NAN),
    ] {
        store
            .put_document(doc(id, "kb", "note", None), vec![component])
            .await;
    }

    let hits = store.search("kb", &[1.0], 4).await;
    assert_eq!(hit_ids(&hits), ["z", "a", "nan1", "nan2"]);
}

#[tokio::test]
async fn equal_scores_keep_insertion_order_beyond_the_small_sort_threshold() {
    let store = InMemoryKnowledgeStore::new();
    // 100 documents, two alternating scores: a stable sort keeps insertion order within each.
    for i in 0..100 {
        let embedding = if i % 2 == 0 {
            vec![1.0, 0.0]
        } else {
            vec![1.0, 1.0]
        };
        store
            .put_document(doc(&format!("d{i:03}"), "kb", "note", None), embedding)
            .await;
    }
    let ids: Vec<String> = store
        .search("kb", &[1.0, 0.0], 100)
        .await
        .into_iter()
        .map(|h| h.id)
        .collect();
    let expected: Vec<String> = (0..100)
        .step_by(2)
        .chain((1..100).step_by(2))
        .map(|i| format!("d{i:03}"))
        .collect();
    assert_eq!(ids, expected);
}

// ---------------------------------------------------------------------------
// KbRelation / adjacency
// ---------------------------------------------------------------------------

#[test]
fn a_relation_projects_to_the_matching_edge() {
    let relation = KbRelation {
        namespace: "kb".to_owned(),
        from_id: "from".to_owned(),
        relation_type: "cites".to_owned(),
        to_id: "to".to_owned(),
    };
    assert_eq!(relation.to_edge(), edge("from", "to", "cites"));
}

#[test]
fn adjacency_groups_edges_by_source_in_order() {
    let edges = vec![
        edge("a", "b", "r"),
        edge("c", "a", "r"),
        edge("a", "c", "s"),
    ];
    let grouped = adjacency(&edges);
    assert_eq!(
        grouped.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        ["a", "c"].into()
    );
    assert_eq!(grouped["a"], vec![edge("a", "b", "r"), edge("a", "c", "s")]);
    assert_eq!(grouped["c"], vec![edge("c", "a", "r")]);
    assert!(adjacency(&[]).is_empty());
}

// ---------------------------------------------------------------------------
// Wire shapes
// ---------------------------------------------------------------------------

#[test]
fn a_full_document_is_camel_case_with_type_on_the_wire() {
    let full = KbDocument {
        id: "kb:a.md".to_owned(),
        namespace: "kb".to_owned(),
        content: "body".to_owned(),
        doc_type: "note".to_owned(),
        title: Some("Alpha".to_owned()),
        description: Some("desc".to_owned()),
        resource: Some("res".to_owned()),
        timestamp: Some("2026-01-01".to_owned()),
        path: Some("/a.md".to_owned()),
        tags: Some(vec!["t".to_owned()]),
        links: Some(vec!["/b.md".to_owned()]),
        created_at: "0".to_owned(),
    };
    let wire = json!({
        "id": "kb:a.md", "namespace": "kb", "content": "body", "type": "note",
        "title": "Alpha", "description": "desc", "resource": "res",
        "timestamp": "2026-01-01", "path": "/a.md", "tags": ["t"], "links": ["/b.md"],
        "createdAt": "0"
    });
    assert_eq!(serde_json::to_value(&full).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbDocument>(wire).unwrap(), full);
}

#[test]
fn a_minimal_document_omits_its_absent_fields_on_the_wire() {
    let minimal = doc("a", "kb", "note", None);
    let wire = json!({
        "id": "a", "namespace": "kb", "content": "content of a", "type": "note",
        "createdAt": "0"
    });
    assert_eq!(serde_json::to_value(&minimal).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbDocument>(wire).unwrap(), minimal);
}

#[test]
fn graph_shapes_use_type_on_the_wire() {
    let graph = KbGraph {
        nodes: vec![
            KbGraphNode {
                id: "a".to_owned(),
                node_type: "note".to_owned(),
                title: Some("Alpha".to_owned()),
            },
            node("b"),
        ],
        edges: vec![edge("a", "b", "cites")],
    };
    let wire = json!({
        "nodes": [
            { "id": "a", "type": "note", "title": "Alpha" },
            { "id": "b", "type": "n" }
        ],
        "edges": [{ "from": "a", "to": "b", "type": "cites" }]
    });
    assert_eq!(serde_json::to_value(&graph).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbGraph>(wire).unwrap(), graph);
}

#[test]
fn a_search_hit_uses_type_and_omits_absent_optionals() {
    let full = KbSearchHit {
        id: "a".to_owned(),
        content: "c".to_owned(),
        score: 0.5,
        doc_type: Some("note".to_owned()),
        title: Some("Alpha".to_owned()),
    };
    let wire = json!({ "id": "a", "content": "c", "score": 0.5, "type": "note", "title": "Alpha" });
    assert_eq!(serde_json::to_value(&full).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbSearchHit>(wire).unwrap(), full);

    let bare = KbSearchHit {
        doc_type: None,
        title: None,
        ..full
    };
    let wire = json!({ "id": "a", "content": "c", "score": 0.5 });
    assert_eq!(serde_json::to_value(&bare).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbSearchHit>(wire).unwrap(), bare);
}

#[test]
fn a_stored_relation_is_camel_case_with_type_on_the_wire() {
    let stored = KbRelation {
        namespace: "kb".to_owned(),
        from_id: "from".to_owned(),
        relation_type: "cites".to_owned(),
        to_id: "to".to_owned(),
    };
    let wire = json!({ "namespace": "kb", "fromId": "from", "type": "cites", "toId": "to" });
    assert_eq!(serde_json::to_value(&stored).unwrap(), wire);
    assert_eq!(serde_json::from_value::<KbRelation>(wire).unwrap(), stored);
}
