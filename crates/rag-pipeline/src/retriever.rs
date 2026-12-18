//! Retriever — ties an [`Embedder`] and a [`VectorStore`] together.
//!
//! Ports `retriever/retriever.ts`. The TS `Retriever` implements
//! `Runnable<string, RetrievalResult[]>`; this port implements the Rust
//! [`Runnable`] trait from `ailu-runnable`, so it composes with the rest of
//! the runnable machinery (`then`, `batch`, …) exactly like the TS class
//! composes via `pipe` / `batch`.

use std::sync::Arc;

use ailu_runnable::{Runnable, RunnableError};
use async_trait::async_trait;

use crate::embeddings::Embedder;
use crate::types::RetrievalResult;
use crate::vector_store::VectorStore;

/// Default `topK` when none is supplied, matching the TS `topK = 5`.
pub const DEFAULT_TOP_K: usize = 5;

/// Retrieves chunks relevant to a query string.
///
/// Faithful port of the TS `Retriever`: on `invoke`, embed the query, take the
/// first embedding, and `search` the vector store for the top `top_k`. If the
/// embedder returns no vector for the query, the result is empty.
pub struct Retriever {
    vector_store: Arc<dyn VectorStore>,
    embeddings: Arc<dyn Embedder>,
    top_k: usize,
}

impl Retriever {
    /// Create a retriever over a vector store and embedder with an explicit
    /// `top_k`.
    pub fn new(
        vector_store: Arc<dyn VectorStore>,
        embeddings: Arc<dyn Embedder>,
        top_k: usize,
    ) -> Self {
        Self {
            vector_store,
            embeddings,
            top_k,
        }
    }

    /// Create a retriever with the default `top_k` ([`DEFAULT_TOP_K`]), matching
    /// the TS constructor default.
    pub fn with_default_top_k(
        vector_store: Arc<dyn VectorStore>,
        embeddings: Arc<dyn Embedder>,
    ) -> Self {
        Self::new(vector_store, embeddings, DEFAULT_TOP_K)
    }
}

#[async_trait]
impl Runnable<String, Vec<RetrievalResult>> for Retriever {
    async fn invoke(&self, input: String) -> Result<Vec<RetrievalResult>, RunnableError> {
        let embeddings = self
            .embeddings
            .embed(&[input])
            .await
            .map_err(|e| RunnableError::step(e.to_string()))?;
        // `const [embedding] = await ...; if (embedding === undefined) return [];`
        let Some(embedding) = embeddings.into_iter().next() else {
            return Ok(Vec::new());
        };
        self.vector_store
            .search(&embedding, self.top_k)
            .await
            .map_err(|e| RunnableError::step(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::MockEmbedder;
    use crate::error::RagError;
    use crate::types::{Chunk, Document, Embedding};
    use crate::vector_store::InMemoryVectorStore;
    use std::sync::Mutex;

    fn chunk(id: &str, content: &str, index: usize) -> Chunk {
        Chunk {
            document: Document::new(id, content),
            source_id: "d1".to_string(),
            chunk_index: index,
        }
    }

    #[tokio::test]
    async fn end_to_end_returns_results() {
        let adapter = Arc::new(MockEmbedder::new());
        let store = Arc::new(InMemoryVectorStore::new());

        let mut c1 = chunk("c1", "critical risk", 0);
        let mut c2 = chunk("c2", "general update", 1);
        let vectors = adapter
            .embed(&[c1.content().to_string(), c2.content().to_string()])
            .await
            .unwrap();
        c1.document.embedding = Some(vectors[0].clone());
        c2.document.embedding = Some(vectors[1].clone());
        store.upsert(vec![c1, c2]).await.unwrap();

        let retriever = Retriever::new(store, adapter, 2);
        let results = retriever.invoke("critical".to_string()).await.unwrap();
        assert!(!results.is_empty());
    }

    /// An embedder that always answers with the same vectors, whatever the input,
    /// and records the texts it was asked to embed.
    struct FixedEmbedder {
        vectors: Vec<Embedding>,
        seen: Mutex<Vec<Vec<String>>>,
    }

    impl FixedEmbedder {
        fn new(vectors: Vec<Embedding>) -> Self {
            Self {
                vectors,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Embedder for FixedEmbedder {
        async fn embed(&self, texts: &[String]) -> Result<Vec<Embedding>, RagError> {
            self.seen.lock().unwrap().push(texts.to_vec());
            Ok(self.vectors.clone())
        }
    }

    struct FailingEmbedder;

    #[async_trait]
    impl Embedder for FailingEmbedder {
        async fn embed(&self, _texts: &[String]) -> Result<Vec<Embedding>, RagError> {
            Err(RagError::Embedding("embedder down".to_string()))
        }
    }

    struct FailingStore;

    #[async_trait]
    impl VectorStore for FailingStore {
        async fn upsert(&self, _chunks: Vec<Chunk>) -> Result<(), RagError> {
            Ok(())
        }

        async fn search(
            &self,
            _embedding: &Embedding,
            _top_k: usize,
        ) -> Result<Vec<RetrievalResult>, RagError> {
            Err(RagError::VectorStore("store down".to_string()))
        }
    }

    /// A store holding `n` chunks `c0..c{n-1}`; `c{i}` is closer to the query
    /// `[1.0, 0.0]` the lower its index, so the expected order is `c0, c1, ...`.
    async fn ranked_store(n: usize) -> Arc<InMemoryVectorStore> {
        let store = Arc::new(InMemoryVectorStore::new());
        let chunks = (0..n)
            .map(|i| {
                let mut c = chunk(&format!("c{i}"), "text", i);
                c.document.embedding = Some(vec![1.0, i as f64]);
                c
            })
            .collect();
        store.upsert(chunks).await.unwrap();
        store
    }

    fn ids(results: &[RetrievalResult]) -> Vec<&str> {
        results.iter().map(|r| r.chunk.id()).collect()
    }

    fn fixed_query() -> Arc<FixedEmbedder> {
        Arc::new(FixedEmbedder::new(vec![vec![1.0, 0.0]]))
    }

    #[tokio::test]
    async fn returns_exactly_top_k_best_results_in_score_order() {
        let store = ranked_store(4).await;
        let retriever = Retriever::new(store, fixed_query(), 2);
        let results = retriever.invoke("q".to_string()).await.unwrap();
        assert_eq!(ids(&results), vec!["c0", "c1"]);
        assert!(results[0].score > results[1].score);
    }

    #[tokio::test]
    async fn top_k_of_one_returns_a_single_result() {
        let store = ranked_store(3).await;
        let retriever = Retriever::new(store, fixed_query(), 1);
        let results = retriever.invoke("q".to_string()).await.unwrap();
        assert_eq!(ids(&results), vec!["c0"]);
    }

    #[tokio::test]
    async fn with_default_top_k_returns_five_of_seven() {
        let store = ranked_store(7).await;
        let retriever = Retriever::with_default_top_k(store, fixed_query());
        let results = retriever.invoke("q".to_string()).await.unwrap();
        assert_eq!(ids(&results), vec!["c0", "c1", "c2", "c3", "c4"]);
    }

    #[tokio::test]
    async fn embeds_the_query_it_is_given_as_a_single_text() {
        let embedder = fixed_query();
        let retriever = Retriever::new(ranked_store(1).await, embedder.clone(), 1);
        retriever
            .invoke("what is the risk?".to_string())
            .await
            .unwrap();
        let seen = embedder.seen.lock().unwrap();
        assert_eq!(*seen, vec![vec!["what is the risk?".to_string()]]);
    }

    #[tokio::test]
    async fn returns_nothing_when_the_embedder_yields_no_vector() {
        // A store with content: an empty query vector must not be searched.
        let store = ranked_store(3).await;
        let retriever = Retriever::new(store, Arc::new(FixedEmbedder::new(Vec::new())), 3);
        let results = retriever.invoke("q".to_string()).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn searches_with_the_first_vector_the_embedder_returns() {
        let store = ranked_store(3).await;
        // Closest to c0 first; the second vector is orthogonal to the first.
        let embedder = Arc::new(FixedEmbedder::new(vec![vec![1.0, 0.0], vec![0.0, 1.0]]));
        let retriever = Retriever::new(store, embedder, 1);
        let results = retriever.invoke("q".to_string()).await.unwrap();
        assert_eq!(ids(&results), vec!["c0"]);
    }

    #[tokio::test]
    async fn surfaces_an_embedder_failure_with_its_message() {
        let retriever = Retriever::new(ranked_store(1).await, Arc::new(FailingEmbedder), 1);
        let err = retriever.invoke("q".to_string()).await.unwrap_err();
        assert!(matches!(&err, RunnableError::Step(m) if m == "embedding error: embedder down"));
    }

    #[tokio::test]
    async fn surfaces_a_vector_store_failure_with_its_message() {
        let retriever = Retriever::new(Arc::new(FailingStore), fixed_query(), 1);
        let err = retriever.invoke("q".to_string()).await.unwrap_err();
        assert!(matches!(&err, RunnableError::Step(m) if m == "vector store error: store down"));
    }
}
