//! Reranker — the `Reranker` seam plus the LLM-backed implementation.
//!
//! Ports `reranker/reranker.ts` (the `Reranker` interface) and
//! `reranker/llm-reranker.ts`. The deterministic glue — building the scoring
//! prompt, parsing the model's reply, falling back to the prior score on a
//! non-numeric reply, and sorting/truncating — is faithful to the TS; the model
//! call itself routes through the `ailu-llm-gateway` seam (the only crate
//! allowed to reach a provider).

use std::sync::Arc;

use ailu_llm_gateway::{LlmGateway, LlmMessage, LlmProvider, LlmRequest};
use async_trait::async_trait;

use crate::error::RagError;
use crate::types::RetrievalResult;

/// The reranker seam — re-score and reorder retrieval results for a query.
///
/// Mirrors the TS `Reranker` interface
/// (`rerank(query, results, topK): Promise<RetrievalResult[]>`).
#[async_trait]
pub trait Reranker: Send + Sync {
    /// Re-score `results` against `query` and return the top `top_k`.
    async fn rerank(
        &self,
        query: &str,
        results: Vec<RetrievalResult>,
        top_k: usize,
    ) -> Result<Vec<RetrievalResult>, RagError>;
}

/// LLM-backed reranker: ask the gateway to score each chunk's relevance to the
/// query, parse the numeric reply, and reorder.
///
/// Faithful port of the TS `LLMReranker`: for each result it sends a
/// `provider: "openai", model: "mock-reranker"` request whose user message is
/// `"Score relevance from 0 to 1.\nQuery: {query}\nText: {content}"`, parses the
/// reply with JavaScript `Number.parseFloat` semantics, falls back to the prior
/// score when the reply is not a finite number, then sorts descending and takes
/// the top `top_k`.
pub struct LlmReranker {
    gateway: Arc<dyn LlmGateway>,
}

impl LlmReranker {
    /// Create a reranker over an LLM gateway.
    pub fn new(gateway: Arc<dyn LlmGateway>) -> Self {
        Self { gateway }
    }
}

/// Parse a leading floating-point number from `s`, mirroring JavaScript
/// `Number.parseFloat`: skip leading whitespace, consume an optional sign, the
/// longest valid numeric prefix (digits, a single decimal point, and an optional
/// exponent), and ignore any trailing characters. Returns `None` when no number
/// is present (the JS `NaN` case).
fn parse_leading_f64(s: &str) -> Option<f64> {
    let bytes = s.trim_start().as_bytes();
    let mut end = 0;
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut seen_exp = false;

    // Optional leading sign.
    if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
        end += 1;
    }
    while end < bytes.len() {
        match bytes[end] {
            b'0'..=b'9' => {
                seen_digit = true;
                end += 1;
            }
            b'.' if !seen_dot && !seen_exp => {
                seen_dot = true;
                end += 1;
            }
            b'e' | b'E' if seen_digit && !seen_exp => {
                seen_exp = true;
                end += 1;
                // Optional sign immediately after the exponent marker.
                if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
                    end += 1;
                }
            }
            _ => break,
        }
    }

    if !seen_digit {
        return None;
    }
    let candidate = &s.trim_start()[..end];
    candidate.parse::<f64>().ok().filter(|v| v.is_finite())
}

#[async_trait]
impl Reranker for LlmReranker {
    async fn rerank(
        &self,
        query: &str,
        results: Vec<RetrievalResult>,
        top_k: usize,
    ) -> Result<Vec<RetrievalResult>, RagError> {
        // `if (results.length === 0) return [];`
        if results.is_empty() {
            return Ok(Vec::new());
        }

        let mut scored: Vec<RetrievalResult> = Vec::with_capacity(results.len());
        for result in results {
            let request = LlmRequest {
                web_search: None,
                provider: LlmProvider::Openai,
                model: "mock-reranker".to_string(),
                messages: vec![LlmMessage::text(
                    "user",
                    format!(
                        "Score relevance from 0 to 1.\nQuery: {}\nText: {}",
                        query,
                        result.chunk.content()
                    ),
                )],
                system: None,
                tools: None,
                max_tokens: None,
                temperature: None,
                response_format: None,
                run_id: None,
            };
            let response = self
                .gateway
                .complete(request)
                .await
                .map_err(|e| RagError::Reranker(e.to_string()))?;
            // `Number.isFinite(parsed) ? parsed : result.score`
            let score = parse_leading_f64(&response.content).unwrap_or(result.score);
            scored.push(RetrievalResult {
                chunk: result.chunk,
                score,
            });
        }

        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(top_k);
        Ok(scored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Chunk, Document};
    use ailu_llm_gateway::{LlmError, LlmResponse, LlmUsage};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A gateway that returns a canned reply keyed by the chunk text embedded in
    /// the prompt's last line.
    struct ScriptedGateway {
        replies: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
            let prompt = &request.messages[0].content;
            let replies = self.replies.lock().unwrap();
            let content = replies
                .iter()
                .find(|(text, _)| prompt.contains(text.as_str()))
                .map(|(_, reply)| reply.clone())
                .unwrap_or_default();
            Ok(LlmResponse {
                web_search: None,
                content,
                tool_calls: None,
                stop_reason: Some("end_turn".to_string()),
                usage: LlmUsage::default(),
                model: request.model,
                provider: request.provider,
                content_blocks: None,
            })
        }
    }

    fn result(id: &str, content: &str, score: f64) -> RetrievalResult {
        RetrievalResult {
            chunk: Chunk {
                document: Document::new(id, content),
                source_id: "d1".to_string(),
                chunk_index: 0,
            },
            score,
        }
    }

    #[test]
    fn parse_leading_f64_matches_js() {
        assert_eq!(parse_leading_f64("0.8"), Some(0.8));
        assert_eq!(parse_leading_f64("  0.42 is the score"), Some(0.42));
        assert_eq!(parse_leading_f64("not a number"), None);
        assert_eq!(parse_leading_f64(""), None);
        assert_eq!(parse_leading_f64("1e2x"), Some(100.0));
    }

    #[tokio::test]
    async fn reranks_by_model_score_with_fallback() {
        let mut replies = HashMap::new();
        replies.insert("low relevance".to_string(), "0.1".to_string());
        replies.insert("high relevance".to_string(), "0.9".to_string());
        // "no score" -> non-numeric reply -> falls back to its prior score (0.5).
        replies.insert("no score".to_string(), "n/a".to_string());
        let gateway = Arc::new(ScriptedGateway {
            replies: Mutex::new(replies),
        });
        let reranker = LlmReranker::new(gateway);

        let results = vec![
            result("c1", "low relevance", 0.0),
            result("c2", "high relevance", 0.0),
            result("c3", "no score", 0.5),
        ];
        let ranked = reranker.rerank("q", results, 3).await.unwrap();
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].chunk.id(), "c2"); // 0.9
        assert_eq!(ranked[1].chunk.id(), "c3"); // 0.5 (fallback)
        assert_eq!(ranked[2].chunk.id(), "c1"); // 0.1
    }

    #[tokio::test]
    async fn empty_results_short_circuit() {
        let gateway = Arc::new(ScriptedGateway {
            replies: Mutex::new(HashMap::new()),
        });
        let reranker = LlmReranker::new(gateway);
        let ranked = reranker.rerank("q", Vec::new(), 5).await.unwrap();
        assert!(ranked.is_empty());
    }

    /// Records every request and answers with the next scripted reply.
    struct RecordingGateway {
        requests: Mutex<Vec<LlmRequest>>,
        replies: Mutex<Vec<Result<String, LlmError>>>,
    }

    impl RecordingGateway {
        fn replying(replies: Vec<Result<&str, LlmError>>) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .rev()
                        .map(|r| r.map(str::to_string))
                        .collect(),
                ),
            })
        }
    }

    #[async_trait]
    impl LlmGateway for RecordingGateway {
        async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
            let model = request.model.clone();
            let provider = request.provider;
            self.requests.lock().unwrap().push(request);
            let content = self
                .replies
                .lock()
                .unwrap()
                .pop()
                .expect("scripted reply")?;
            Ok(LlmResponse {
                web_search: None,
                content,
                tool_calls: None,
                stop_reason: Some("end_turn".to_string()),
                usage: LlmUsage::default(),
                model,
                provider,
                content_blocks: None,
            })
        }
    }

    fn ids(results: &[RetrievalResult]) -> Vec<&str> {
        results.iter().map(|r| r.chunk.id()).collect()
    }

    #[test]
    fn parse_leading_f64_reads_signs_and_exponents() {
        assert_eq!(parse_leading_f64("-0.5"), Some(-0.5));
        assert_eq!(parse_leading_f64("+0.5"), Some(0.5));
        assert_eq!(parse_leading_f64(".5"), Some(0.5));
        assert_eq!(parse_leading_f64("1e-2"), Some(0.01));
        assert_eq!(parse_leading_f64("1E2"), Some(100.0));
        assert_eq!(parse_leading_f64("1e+2"), Some(100.0));
    }

    #[test]
    fn parse_leading_f64_stops_at_the_second_dot_or_exponent() {
        assert_eq!(parse_leading_f64("1.2.3"), Some(1.2));
        assert_eq!(parse_leading_f64("1e5.5"), Some(100000.0));
        assert_eq!(parse_leading_f64("1e5e3"), Some(100000.0));
    }

    #[test]
    fn parse_leading_f64_rejects_replies_without_a_leading_number() {
        assert_eq!(parse_leading_f64("e5"), None);
        assert_eq!(parse_leading_f64("-"), None);
        assert_eq!(parse_leading_f64("."), None);
        assert_eq!(parse_leading_f64("score: 0.9"), None);
    }

    #[test]
    fn parse_leading_f64_rejects_values_that_overflow_to_infinity() {
        assert_eq!(parse_leading_f64("1e999"), None);
        assert_eq!(parse_leading_f64("-1e999"), None);
    }

    #[tokio::test]
    async fn sends_one_scoring_request_per_result_in_input_order() {
        let gateway = RecordingGateway::replying(vec![Ok("0.1"), Ok("0.2")]);
        let reranker = LlmReranker::new(gateway.clone());
        let results = vec![
            result("c1", "first text", 0.0),
            result("c2", "second text", 0.0),
        ];
        reranker.rerank("my query", results, 2).await.unwrap();

        let requests = gateway.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.provider, LlmProvider::Openai);
            assert_eq!(request.model, "mock-reranker");
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.messages[0].role, "user");
        }
        assert_eq!(
            requests[0].messages[0].content,
            "Score relevance from 0 to 1.\nQuery: my query\nText: first text"
        );
        assert_eq!(
            requests[1].messages[0].content,
            "Score relevance from 0 to 1.\nQuery: my query\nText: second text"
        );
    }

    #[tokio::test]
    async fn returns_the_model_scores_on_the_original_chunks() {
        let gateway = RecordingGateway::replying(vec![Ok("0.25"), Ok("0.75")]);
        let reranker = LlmReranker::new(gateway);
        let results = vec![result("c1", "a", 0.9), result("c2", "b", 0.1)];
        let ranked = reranker.rerank("q", results, 2).await.unwrap();
        assert_eq!(ids(&ranked), vec!["c2", "c1"]);
        assert_eq!(ranked[0].score, 0.75);
        assert_eq!(ranked[1].score, 0.25);
        assert_eq!(ranked[0].chunk.content(), "b");
    }

    #[tokio::test]
    async fn keeps_only_the_top_k_best_scored_results() {
        let replies = || RecordingGateway::replying(vec![Ok("0.2"), Ok("0.9"), Ok("0.5")]);
        let results = || {
            vec![
                result("c1", "a", 0.0),
                result("c2", "b", 0.0),
                result("c3", "c", 0.0),
            ]
        };
        let two = LlmReranker::new(replies())
            .rerank("q", results(), 2)
            .await
            .unwrap();
        assert_eq!(ids(&two), vec!["c2", "c3"]);
        let one = LlmReranker::new(replies())
            .rerank("q", results(), 1)
            .await
            .unwrap();
        assert_eq!(ids(&one), vec!["c2"]);
        let none = LlmReranker::new(replies())
            .rerank("q", results(), 0)
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn equal_scores_keep_their_input_order() {
        // 60 results in three score classes. Rust's sort switches away from
        // insertion sort above 20 elements, so a non-stable sort would reorder these.
        let replies = (0..60)
            .map(|i| Ok(["0.9", "0.5", "0.1"][i % 3]))
            .collect::<Vec<_>>();
        let gateway = RecordingGateway::replying(replies);
        let results = (0..60)
            .map(|i| result(&format!("c{i}"), "text", 0.0))
            .collect();
        let ranked = LlmReranker::new(gateway)
            .rerank("q", results, 60)
            .await
            .unwrap();
        let expected: Vec<String> = (0..3)
            .flat_map(|class| (0..60).filter(move |i| i % 3 == class))
            .map(|i| format!("c{i}"))
            .collect();
        assert_eq!(ids(&ranked), expected);
    }
    #[tokio::test]
    async fn a_reply_that_overflows_to_infinity_falls_back_to_the_prior_score() {
        let gateway = RecordingGateway::replying(vec![Ok("1e999"), Ok("0.25")]);
        let results = vec![result("c1", "a", 0.2), result("c2", "b", 0.0)];
        let ranked = LlmReranker::new(gateway)
            .rerank("q", results, 2)
            .await
            .unwrap();
        assert_eq!(ids(&ranked), vec!["c2", "c1"]);
        assert_eq!(ranked[1].score, 0.2);
    }

    #[tokio::test]
    async fn a_gateway_failure_becomes_a_reranker_error_with_its_message() {
        let gateway = RecordingGateway::replying(vec![Err(LlmError::Provider("down".to_string()))]);
        let err = LlmReranker::new(gateway)
            .rerank("q", vec![result("c1", "a", 0.0)], 1)
            .await
            .unwrap_err();
        assert!(matches!(&err, RagError::Reranker(m) if m == "provider error: down"));
    }
}
