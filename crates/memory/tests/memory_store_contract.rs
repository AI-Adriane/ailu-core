//! Public-API contract of the in-memory store and the wire types of `ailu-memory`.

use ailu_memory::{
    InMemoryMemoryStore, MemoryEdge, MemoryEntity, MemoryError, MemoryItem, MemoryProvenance,
    MemoryStore, RecallMode, RetrievalPolicy,
};
use serde_json::json;

fn item(ns: &str, key: &str, embedding: Vec<f64>) -> MemoryItem {
    MemoryItem {
        namespace: ns.to_owned(),
        key: key.to_owned(),
        text: key.to_owned(),
        embedding: Some(embedding),
        provenance: MemoryProvenance::default(),
    }
}

fn entity(ns: &str, id: &str, name: &str) -> MemoryEntity {
    MemoryEntity {
        id: id.to_owned(),
        namespace: ns.to_owned(),
        entity_type: "project".to_owned(),
        name: name.to_owned(),
        attributes: serde_json::Map::new(),
        provenance: MemoryProvenance::default(),
    }
}

fn edge(ns: &str, from: &str, to: &str) -> MemoryEdge {
    MemoryEdge {
        namespace: ns.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
        edge_type: "relates-to".to_owned(),
        provenance: MemoryProvenance::default(),
    }
}

async fn neighbor_ids(
    store: &InMemoryMemoryStore,
    ns: &str,
    seed: &str,
    depth: usize,
) -> Vec<String> {
    store
        .neighbors(ns, seed, depth)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect()
}

#[tokio::test]
async fn equal_scores_keep_insertion_order_beyond_the_small_sort_threshold() {
    let store = InMemoryMemoryStore::new();
    // 100 items alternating between two scores: an unstable sort scrambles the ties.
    for n in 0..100 {
        let embedding = if n % 2 == 0 {
            vec![1.0, 0.0]
        } else {
            vec![1.0, 1.0]
        };
        store
            .put_item(item("ns", &format!("k{n:03}"), embedding))
            .await
            .unwrap();
    }
    let keys: Vec<String> = store
        .recall_by_vector("ns", &[1.0, 0.0], 100)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.key)
        .collect();
    let expected: Vec<String> = (0..100)
        .step_by(2)
        .chain((1..100).step_by(2))
        .map(|n| format!("k{n:03}"))
        .collect();
    assert_eq!(keys, expected);
}

#[tokio::test]
async fn vector_recall_ranks_nan_last_before_applying_top_k() {
    let store = InMemoryMemoryStore::new();
    for (key, embedding) in [
        ("nan", vec![f64::NAN, 0.0]),
        ("mid", vec![1.0, 1.0]),
        ("high", vec![1.0, 0.0]),
    ] {
        store.put_item(item("ns", key, embedding)).await.unwrap();
    }

    let keys = |hits: Vec<MemoryItem>| hits.into_iter().map(|i| i.key).collect::<Vec<_>>();
    let all = store.recall_by_vector("ns", &[1.0, 0.0], 3).await.unwrap();
    let best = store.recall_by_vector("ns", &[1.0, 0.0], 1).await.unwrap();
    assert_eq!(keys(best), ["high"]);
    assert_eq!(keys(all), ["high", "mid", "nan"]);
}

#[tokio::test]
async fn vector_recall_preserves_ties_among_negative_scores_and_nans() {
    let store = InMemoryMemoryStore::new();
    for (key, x) in [
        ("z", -1.0),
        ("nan1", -f64::NAN),
        ("a", -1.0),
        ("nan2", f64::NAN),
    ] {
        store.put_item(item("ns", key, vec![x])).await.unwrap();
    }

    let hits = store.recall_by_vector("ns", &[1.0], 4).await.unwrap();
    let keys: Vec<_> = hits.into_iter().map(|i| i.key).collect();
    assert_eq!(keys, ["z", "a", "nan1", "nan2"]);
}

#[tokio::test]
async fn vector_recall_returns_at_most_top_k_and_nothing_for_zero() {
    let store = InMemoryMemoryStore::new();
    for key in ["a", "b", "c"] {
        store.put_item(item("ns", key, vec![1.0])).await.unwrap();
    }
    assert_eq!(
        store.recall_by_vector("ns", &[1.0], 3).await.unwrap().len(),
        3
    );
    assert_eq!(
        store.recall_by_vector("ns", &[1.0], 4).await.unwrap().len(),
        3
    );
    assert_eq!(
        store.recall_by_vector("ns", &[1.0], 1).await.unwrap().len(),
        1
    );
    assert!(store
        .recall_by_vector("ns", &[1.0], 0)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn an_item_is_keyed_by_namespace_and_key_together() {
    let store = InMemoryMemoryStore::new();
    store.put_item(item("one", "k", vec![1.0])).await.unwrap();
    store.put_item(item("two", "k", vec![1.0])).await.unwrap();
    store
        .put_item(item("one", "other", vec![1.0]))
        .await
        .unwrap();
    assert_eq!(
        store
            .recall_by_vector("one", &[1.0], 5)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .recall_by_vector("two", &[1.0], 5)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn an_entity_is_keyed_by_namespace_and_id_together() {
    let store = InMemoryMemoryStore::new();
    store.put_entity(entity("one", "b", "one-b")).await.unwrap();
    // Same id in another namespace: it must not overwrite the entity of `one`.
    store.put_entity(entity("two", "b", "two-b")).await.unwrap();
    store.put_edge(edge("one", "a", "b")).await.unwrap();
    store.put_edge(edge("two", "a", "b")).await.unwrap();
    let names = |found: Vec<MemoryEntity>| found.into_iter().map(|e| e.name).collect::<Vec<_>>();
    assert_eq!(
        names(store.neighbors("one", "a", 1).await.unwrap()),
        vec!["one-b"]
    );
    assert_eq!(
        names(store.neighbors("two", "a", 1).await.unwrap()),
        vec!["two-b"]
    );
}

#[tokio::test]
async fn an_upserted_entity_replaces_the_stored_one() {
    let store = InMemoryMemoryStore::new();
    store.put_entity(entity("ns", "a", "a")).await.unwrap();
    store.put_entity(entity("ns", "b", "old")).await.unwrap();
    store.put_entity(entity("ns", "b", "new")).await.unwrap();
    store.put_edge(edge("ns", "a", "b")).await.unwrap();
    let found = store.neighbors("ns", "a", 1).await.unwrap();
    assert_eq!(
        found.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec!["new"]
    );
}

#[tokio::test]
async fn neighbors_at_depth_zero_is_empty() {
    let store = InMemoryMemoryStore::new();
    store.put_entity(entity("ns", "a", "a")).await.unwrap();
    store.put_entity(entity("ns", "b", "b")).await.unwrap();
    store.put_edge(edge("ns", "a", "b")).await.unwrap();
    assert!(neighbor_ids(&store, "ns", "a", 0).await.is_empty());
}

#[tokio::test]
async fn edges_are_followed_in_both_directions() {
    let store = InMemoryMemoryStore::new();
    for id in ["a", "b", "c"] {
        store.put_entity(entity("ns", id, id)).await.unwrap();
    }
    store.put_edge(edge("ns", "b", "a")).await.unwrap(); // points at the seed
    store.put_edge(edge("ns", "c", "b")).await.unwrap();
    assert_eq!(neighbor_ids(&store, "ns", "a", 2).await, vec!["b", "c"]);
}

#[tokio::test]
async fn a_node_reached_twice_in_one_hop_is_listed_once() {
    let store = InMemoryMemoryStore::new();
    for id in ["a", "b", "c", "d"] {
        store.put_entity(entity("ns", id, id)).await.unwrap();
    }
    // Diamond: `d` is reachable through both `b` and `c`.
    for (from, to) in [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")] {
        store.put_edge(edge("ns", from, to)).await.unwrap();
    }
    assert_eq!(
        neighbor_ids(&store, "ns", "a", 2).await,
        vec!["b", "c", "d"]
    );
}

#[tokio::test]
async fn a_cycle_back_to_the_seed_does_not_list_the_seed() {
    let store = InMemoryMemoryStore::new();
    for id in ["a", "b", "c"] {
        store.put_entity(entity("ns", id, id)).await.unwrap();
    }
    for (from, to) in [("a", "b"), ("b", "c"), ("c", "a")] {
        store.put_edge(edge("ns", from, to)).await.unwrap();
    }
    assert_eq!(neighbor_ids(&store, "ns", "a", 5).await, vec!["b", "c"]);
}

#[tokio::test]
async fn edges_of_another_namespace_are_not_traversed() {
    let store = InMemoryMemoryStore::new();
    for ns in ["mine", "theirs"] {
        for id in ["a", "b"] {
            store.put_entity(entity(ns, id, id)).await.unwrap();
        }
    }
    store.put_edge(edge("theirs", "a", "b")).await.unwrap();
    assert!(neighbor_ids(&store, "mine", "a", 3).await.is_empty());
    assert_eq!(neighbor_ids(&store, "theirs", "a", 3).await, vec!["b"]);
}

#[tokio::test]
async fn a_discovered_id_resolves_to_the_entity_of_the_asked_namespace() {
    let store = InMemoryMemoryStore::new();
    // The other namespace's `b` is stored first: an unscoped lookup would return it.
    store
        .put_entity(entity("theirs", "b", "theirs-b"))
        .await
        .unwrap();
    store
        .put_entity(entity("mine", "a", "mine-a"))
        .await
        .unwrap();
    store
        .put_entity(entity("mine", "b", "mine-b"))
        .await
        .unwrap();
    store.put_edge(edge("mine", "a", "b")).await.unwrap();
    let found = store.neighbors("mine", "a", 1).await.unwrap();
    assert_eq!(
        found.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec!["mine-b"]
    );
}

#[tokio::test]
async fn an_id_without_an_entity_is_skipped_but_still_traversed() {
    let store = InMemoryMemoryStore::new();
    // `doc` is only an edge endpoint (a doc <-> entity `mentions` link), never stored as an entity.
    store.put_entity(entity("ns", "a", "a")).await.unwrap();
    store.put_entity(entity("ns", "c", "c")).await.unwrap();
    store.put_edge(edge("ns", "a", "doc")).await.unwrap();
    store.put_edge(edge("ns", "doc", "c")).await.unwrap();
    assert_eq!(
        neighbor_ids(&store, "ns", "a", 1).await,
        Vec::<String>::new()
    );
    assert_eq!(neighbor_ids(&store, "ns", "a", 2).await, vec!["c"]);
}

#[test]
fn the_default_policy_recalls_five_from_both_modalities() {
    let policy = RetrievalPolicy::default();
    assert_eq!(policy.top_k, 5);
    assert_eq!(policy.mode, RecallMode::Both);
    assert_eq!(RecallMode::default(), RecallMode::Both);
}

#[test]
fn a_policy_is_camel_case_on_the_wire_and_the_mode_defaults_to_both() {
    let parsed: RetrievalPolicy = serde_json::from_value(json!({ "topK": 3 })).unwrap();
    assert_eq!(
        parsed,
        RetrievalPolicy {
            top_k: 3,
            mode: RecallMode::Both
        }
    );
    assert!(serde_json::from_value::<RetrievalPolicy>(json!({ "top_k": 3 })).is_err());
    let wire = serde_json::to_value(RetrievalPolicy {
        top_k: 2,
        mode: RecallMode::Vector,
    })
    .unwrap();
    assert_eq!(wire, json!({ "topK": 2, "mode": "vector" }));
}

#[test]
fn recall_modes_are_lowercase_on_the_wire() {
    for (mode, name) in [
        (RecallMode::Vector, "vector"),
        (RecallMode::Graph, "graph"),
        (RecallMode::Both, "both"),
    ] {
        assert_eq!(serde_json::to_value(mode).unwrap(), json!(name));
        assert_eq!(
            serde_json::from_value::<RecallMode>(json!(name)).unwrap(),
            mode
        );
    }
}

#[test]
fn a_full_provenance_is_camel_case_on_the_wire() {
    let provenance = MemoryProvenance {
        run_id: Some("run-1".to_owned()),
        node_id: Some("node-1".to_owned()),
        principal: Some("agent:a".to_owned()),
        source_doc_id: Some("doc-1".to_owned()),
        attestation_id: Some("att-1".to_owned()),
        extracted_at: "2026-06-24T00:00:00Z".to_owned(),
        confidence: Some(0.5),
        status: Some("verified".to_owned()),
    };
    let wire = serde_json::to_value(&provenance).unwrap();
    assert_eq!(
        wire,
        json!({
            "runId": "run-1",
            "nodeId": "node-1",
            "principal": "agent:a",
            "sourceDocId": "doc-1",
            "attestationId": "att-1",
            "extractedAt": "2026-06-24T00:00:00Z",
            "confidence": 0.5,
            "status": "verified"
        })
    );
    assert_eq!(
        serde_json::from_value::<MemoryProvenance>(wire).unwrap(),
        provenance
    );
}

#[test]
fn an_item_without_embedding_or_provenance_round_trips_on_the_wire() {
    let bare = json!({ "namespace": "ns", "key": "k", "text": "t" });
    let parsed: MemoryItem = serde_json::from_value(bare.clone()).unwrap();
    assert_eq!(parsed.embedding, None);
    assert_eq!(parsed.provenance, MemoryProvenance::default());
    // `embedding` and an empty provenance field set stay off the wire; provenance itself is kept.
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        json!({ "namespace": "ns", "key": "k", "text": "t", "provenance": {} })
    );
}

#[test]
fn an_entity_uses_type_and_defaults_attributes_and_provenance() {
    let parsed: MemoryEntity = serde_json::from_value(json!({
        "id": "person:jane",
        "namespace": "ns",
        "type": "person",
        "name": "Jane"
    }))
    .unwrap();
    assert_eq!(parsed.entity_type, "person");
    assert!(parsed.attributes.is_empty());
    assert_eq!(parsed.provenance, MemoryProvenance::default());
    let wire = serde_json::to_value(&parsed).unwrap();
    assert_eq!(wire["type"], json!("person"));
    assert!(wire.get("entityType").is_none());
}

#[test]
fn an_edge_uses_type_and_defaults_provenance() {
    let parsed: MemoryEdge = serde_json::from_value(json!({
        "namespace": "ns",
        "from": "a",
        "to": "b",
        "type": "mentions"
    }))
    .unwrap();
    assert_eq!(parsed.edge_type, "mentions");
    assert_eq!(parsed.provenance, MemoryProvenance::default());
    let wire = serde_json::to_value(&parsed).unwrap();
    assert_eq!(wire["type"], json!("mentions"));
    assert!(wire.get("edgeType").is_none());
}

#[test]
fn a_store_error_displays_its_message() {
    assert_eq!(
        MemoryError::Store("disk gone".to_owned()).to_string(),
        "memory store error: disk gone"
    );
}
