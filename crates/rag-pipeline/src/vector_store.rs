//! Vector store — the `VectorStore` seam plus the in-memory cosine store.
//!
//! Ports `vector-store/vector-store.ts` (the `VectorStore` interface) and
//! `vector-store/in-memory-vector-store.ts`.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::error::RagError;
use crate::types::{Chunk, Embedding, RetrievalResult};

/// The vector-store seam — upsert chunks (which carry embeddings) and search by
/// a query embedding.
///
/// Mirrors the TS `VectorStore` interface (`upsert`, `search`). Async +
/// `Send + Sync` so a store can be shared as `Arc<dyn VectorStore>`.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Insert or replace the given chunks (keyed by chunk id).
    async fn upsert(&self, chunks: Vec<Chunk>) -> Result<(), RagError>;

    /// Return the `top_k` chunks most similar to `embedding`, scored.
    async fn search(
        &self,
        embedding: &Embedding,
        top_k: usize,
    ) -> Result<Vec<RetrievalResult>, RagError>;
}

/// Cosine similarity between two vectors, padding the shorter with zeros.
///
/// Faithful port of the TS `cosineSimilarity`: iterate over `max(a.len, b.len)`,
/// treat missing components as `0`, and return `0` when either vector has zero
/// norm.
pub fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    let size = a.len().max(b.len());
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for i in 0..size {
        let av = a.get(i).copied().unwrap_or(0.0);
        let bv = b.get(i).copied().unwrap_or(0.0);
        dot += av * bv;
        norm_a += av * av;
        norm_b += bv * bv;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// In-memory vector store backed by an insertion-ordered chunk map.
///
/// Faithful port of the TS `InMemoryVectorStore`: chunks are keyed by id
/// (overwrite on re-upsert), and `search` scores every chunk by cosine
/// similarity, sorts by score descending, and returns the top `top_k`.
/// Insertion order is preserved (mirroring JS `Map` iteration) so ties resolve
/// deterministically.
#[derive(Default)]
pub struct InMemoryVectorStore {
    /// `(chunkId, chunk)` pairs in insertion order, like a JS `Map`.
    chunks: Mutex<Vec<(String, Chunk)>>,
}

impl InMemoryVectorStore {
    /// Create an empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    async fn upsert(&self, chunks: Vec<Chunk>) -> Result<(), RagError> {
        let mut guard = self.chunks.lock().expect("vector store mutex poisoned");
        for chunk in chunks {
            let id = chunk.id().to_string();
            if let Some(slot) = guard.iter_mut().find(|(k, _)| *k == id) {
                slot.1 = chunk;
            } else {
                guard.push((id, chunk));
            }
        }
        Ok(())
    }

    async fn search(
        &self,
        embedding: &Embedding,
        top_k: usize,
    ) -> Result<Vec<RetrievalResult>, RagError> {
        let guard = self.chunks.lock().expect("vector store mutex poisoned");
        let mut results: Vec<RetrievalResult> = guard
            .iter()
            .map(|(_, chunk)| {
                let stored = chunk.embedding().map(Vec::as_slice).unwrap_or(&[]);
                RetrievalResult {
                    chunk: chunk.clone(),
                    score: cosine_similarity(embedding, stored),
                }
            })
            .collect();
        // `.sort((l, r) => r.score - l.score)` — descending by score. A stable
        // sort preserves insertion order on ties, matching JS `Array.sort`'s
        // stability guarantee.
        results.sort_by(|l, r| {
            r.score
                .partial_cmp(&l.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(top_k);
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Document;

    fn chunk(id: &str, source: &str, index: usize, embedding: Vec<f64>) -> Chunk {
        Chunk {
            document: Document {
                id: id.to_string(),
                content: id.to_string(),
                metadata: Default::default(),
                embedding: Some(embedding),
            },
            source_id: source.to_string(),
            chunk_index: index,
        }
    }

    #[test]
    fn cosine_identical_vectors_is_one() {
        assert!((cosine_similarity(&[1.0, 0.0, 0.0], &[1.0, 0.0, 0.0]) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn cosine_zero_norm_is_zero() {
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
    }

    #[tokio::test]
    async fn search_ranks_planted_relevant_chunk_first() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("c1", "d1", 0, vec![1.0, 0.0, 0.0]),
                chunk("c2", "d1", 1, vec![0.0, 1.0, 0.0]),
            ])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0, 0.0], 1).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk.id(), "c1");
    }

    #[tokio::test]
    async fn upsert_overwrites_by_id() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![chunk("c1", "d1", 0, vec![1.0, 0.0])])
            .await
            .unwrap();
        store
            .upsert(vec![chunk("c1", "d1", 0, vec![0.0, 1.0])])
            .await
            .unwrap();
        let results = store.search(&vec![0.0, 1.0], 5).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!((results[0].score - 1.0).abs() < 1e-12);
    }

    fn ids(results: &[RetrievalResult]) -> Vec<&str> {
        results.iter().map(|r| r.chunk.id()).collect()
    }

    #[test]
    fn cosine_pads_the_shorter_vector_with_zeros() {
        let expected = 1.0 / 2.0_f64.sqrt();
        assert!((cosine_similarity(&[1.0, 0.0], &[1.0, 1.0]) - expected).abs() < 1e-12);
        assert!((cosine_similarity(&[1.0], &[1.0, 1.0]) - expected).abs() < 1e-12);
        assert!((cosine_similarity(&[1.0, 1.0], &[1.0]) - expected).abs() < 1e-12);
    }

    #[test]
    fn cosine_ignores_magnitude() {
        assert!((cosine_similarity(&[2.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-12);
        assert!((cosine_similarity(&[3.0, 3.0], &[0.0, 5.0]) - 1.0 / 2.0_f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn cosine_of_opposite_vectors_is_minus_one() {
        assert!((cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-12);
    }

    #[test]
    fn cosine_is_zero_when_either_vector_has_zero_norm() {
        assert_eq!(cosine_similarity(&[1.0, 1.0], &[0.0, 0.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
        assert_eq!(cosine_similarity(&[], &[1.0]), 0.0);
        assert_eq!(cosine_similarity(&[1.0], &[]), 0.0);
    }

    #[tokio::test]
    async fn search_scores_and_orders_chunks_by_cosine_similarity() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("far", "d", 0, vec![0.0, 1.0]),
                chunk("opposite", "d", 1, vec![-1.0, 0.0]),
                chunk("near", "d", 2, vec![1.0, 1.0]),
                chunk("exact", "d", 3, vec![2.0, 0.0]),
            ])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0], 10).await.unwrap();
        assert_eq!(ids(&results), vec!["exact", "near", "far", "opposite"]);
        assert!((results[0].score - 1.0).abs() < 1e-12);
        assert!((results[1].score - 1.0 / 2.0_f64.sqrt()).abs() < 1e-12);
        assert_eq!(results[2].score, 0.0);
        assert!((results[3].score + 1.0).abs() < 1e-12);
    }

    #[tokio::test]
    async fn search_returns_ties_in_insertion_order() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("c1", "d", 0, vec![1.0, 0.0]),
                chunk("c2", "d", 1, vec![1.0, 0.0]),
                chunk("c3", "d", 2, vec![1.0, 0.0]),
            ])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0], 2).await.unwrap();
        assert_eq!(ids(&results), vec!["c1", "c2"]);
    }

    #[tokio::test]
    async fn search_keeps_insertion_order_among_many_equal_scores() {
        // 60 chunks in three score classes: more than a small-slice insertion sort.
        let store = InMemoryVectorStore::new();
        let embeddings = [vec![1.0, 0.0], vec![1.0, 1.0], vec![0.0, 1.0]];
        let chunks = (0..60)
            .map(|i| chunk(&format!("c{i}"), "d", i, embeddings[i % 3].clone()))
            .collect();
        store.upsert(chunks).await.unwrap();
        let results = store.search(&vec![1.0, 0.0], 60).await.unwrap();
        let expected: Vec<String> = (0..3)
            .flat_map(|class| (0..60).filter(move |i| i % 3 == class))
            .map(|i| format!("c{i}"))
            .collect();
        assert_eq!(ids(&results), expected);
    }

    #[tokio::test]
    async fn upsert_replaces_a_chunk_in_place_so_ties_keep_their_order() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("c1", "d", 0, vec![1.0, 0.0]),
                chunk("c2", "d", 1, vec![1.0, 0.0]),
            ])
            .await
            .unwrap();
        store
            .upsert(vec![chunk("c1", "d", 0, vec![1.0, 0.0])])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0], 5).await.unwrap();
        assert_eq!(ids(&results), vec!["c1", "c2"]);
    }

    #[tokio::test]
    async fn upsert_keeps_chunks_of_the_same_source_apart() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("c1", "d", 0, vec![1.0, 0.0]),
                chunk("c2", "d", 1, vec![0.0, 1.0]),
            ])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0], 5).await.unwrap();
        assert_eq!(ids(&results), vec!["c1", "c2"]);
    }

    #[tokio::test]
    async fn search_scores_a_chunk_without_an_embedding_as_zero() {
        let store = InMemoryVectorStore::new();
        let mut bare = chunk("bare", "d", 1, Vec::new());
        bare.document.embedding = None;
        store
            .upsert(vec![
                chunk("opposite", "d", 0, vec![-1.0, 0.0]),
                bare,
                chunk("exact", "d", 2, vec![1.0, 0.0]),
            ])
            .await
            .unwrap();
        let results = store.search(&vec![1.0, 0.0], 5).await.unwrap();
        assert_eq!(ids(&results), vec!["exact", "bare", "opposite"]);
        assert_eq!(results[1].score, 0.0);
    }

    #[tokio::test]
    async fn search_honours_top_k_of_zero_and_beyond_the_size() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(vec![
                chunk("c1", "d", 0, vec![1.0, 0.0]),
                chunk("c2", "d", 1, vec![0.0, 1.0]),
            ])
            .await
            .unwrap();
        assert!(store.search(&vec![1.0, 0.0], 0).await.unwrap().is_empty());
        assert_eq!(store.search(&vec![1.0, 0.0], 9).await.unwrap().len(), 2);
        let empty = InMemoryVectorStore::new();
        assert!(empty.search(&vec![1.0, 0.0], 3).await.unwrap().is_empty());
    }
}
