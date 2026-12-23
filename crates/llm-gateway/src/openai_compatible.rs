//! OpenAI-compatible (Chat Completions) provider adapter — the Rust port of
//! `@ailu-ai/llm-gateway`'s `openai-compatible-adapter.ts`, mirroring the
//! [`crate::anthropic`] adapter's port-seam pattern.
//!
//! One adapter drives any server speaking the OpenAI `/chat/completions` shape:
//! both a local **Ollama** server (`http://localhost:11434/v1`, keyless) and
//! **Mistral cloud** (`https://api.mistral.ai/v1`, bearer key) go through this
//! same struct. Construct them with [`OpenAiCompatibleAdapter::ollama`] /
//! [`OpenAiCompatibleAdapter::mistral`].
//!
//! Request assembly mirrors the TS adapter:
//! - `req.system` folds in as the **first** `{role:"system", content}` message,
//! - string-content messages pass through verbatim, while content blocks become typed parts,
//! - tools map to `[{type:"function", function:{name, description, parameters}}]`
//!   **only when non-empty** — providers 400 on an empty `tools` array,
//! - `temperature` is optional; the output budget defaults to 16,000 (subject to known model caps),
//! - a model that doesn't look like a provider model id (Anthropic ids, agent
//!   placeholders) resolves to the default model.
//!
//! The transport is a single seam, [`OpenAiCompatiblePort`], so the request /
//! response mapping is fully covered without a network call or an API key.
//! [`HttpPort`] is the real reqwest-backed implementation behind the same trait;
//! the pure [`build_request_body`] carries the wire-shape logic and is unit-tested.

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::LlmError;
use crate::gateway::{LlmProviderAdapter, TokenSink};
use crate::http::{send_failure, NO_JSON_RESPONSE, NO_RESPONSE};
use crate::sse::SseDecoder;
use crate::types::{
    ContentBlock, LlmProvider, LlmRequest, LlmResponse, LlmToolCall, LlmUsage, ResponseFormat,
    WebSearchOutcome, WebSource,
};

/// Mistral cloud base URL.
pub const MISTRAL_BASE_URL: &str = "https://api.mistral.ai/v1";
/// Default Mistral model when the request does not name one.
pub const MISTRAL_DEFAULT_MODEL: &str = "mistral-small-latest";
/// Local Ollama OpenAI-compatible base URL.
pub const OLLAMA_BASE_URL: &str = "http://localhost:11434/v1";
/// Default Ollama model when the request does not name one.
pub const OLLAMA_DEFAULT_MODEL: &str = "mistral";
/// OpenAI cloud base URL.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// Default OpenAI model when the request does not name one.
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-4o-mini";
/// OpenRouter base URL (aggregates many providers behind one OpenAI-shaped API).
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Default OpenRouter model when the request does not name one (ids are namespaced).
pub const OPENROUTER_DEFAULT_MODEL: &str = "openai/gpt-4o-mini";
/// MiniMax cloud base URL.
pub const MINIMAX_BASE_URL: &str = "https://api.minimax.io/v1";
/// Default MiniMax model when the request does not name one.
pub const MINIMAX_DEFAULT_MODEL: &str = "MiniMax-Text-01";
/// Hugging Face inference router base URL (OpenAI-compatible).
pub const HUGGINGFACE_BASE_URL: &str = "https://router.huggingface.co/v1";
/// Default Hugging Face model when the request does not name one.
pub const HUGGINGFACE_DEFAULT_MODEL: &str = "meta-llama/Llama-3.3-70B-Instruct";
/// Local LM Studio OpenAI-compatible base URL.
pub const LMSTUDIO_BASE_URL: &str = "http://localhost:1234/v1";
/// Default LM Studio model id — LM Studio serves whatever model is loaded, so the
/// request usually pins the id and this is only a keyless fallback label.
pub const LMSTUDIO_DEFAULT_MODEL: &str = "local-model";

// ---------------------------------------------------------------------------
// Raw wire response (snake_case, matches the OpenAI chat-completions JSON)
// ---------------------------------------------------------------------------

/// One tool call inside a choice's message. `arguments` arrives as a JSON
/// **string** that the adapter parses into the structured input.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RawFunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RawToolCall {
    pub id: String,
    #[serde(default, rename = "type")]
    pub call_type: Option<String>,
    pub function: RawFunctionCall,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct RawMessage {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<RawToolCall>>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct RawChoice {
    pub message: RawMessage,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RawUsage {
    #[serde(default)]
    pub prompt_tokens: Option<u32>,
    #[serde(default)]
    pub completion_tokens: Option<u32>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u32>,
    /// Cached-prompt accounting (OpenAI-style + Gemini's OpenAI-compat endpoint return
    /// `prompt_tokens_details.cached_tokens` when a prefix was served from cache).
    #[serde(default)]
    pub prompt_tokens_details: Option<RawPromptTokensDetails>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RawPromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: Option<u32>,
    #[serde(default)]
    pub cache_write_tokens: Option<u32>,
}

/// Structural subset of the OpenAI chat-completion response the adapter reads.
/// Deserializes straight from the provider's wire JSON (snake_case).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct OpenAiChatResponse {
    #[serde(default)]
    pub choices: Vec<RawChoice>,
    #[serde(default)]
    pub usage: Option<RawUsage>,
}

/// Reassembles a streaming chat-completion from its SSE chunks (ADR 0033, phase 13).
/// Pure + offline-testable: feed each chunk's `data:` JSON to [`Self::push_event`] (which
/// returns a text delta when the chunk carried `delta.content`), then [`Self::finish`]
/// yields a [`OpenAiChatResponse`]-shaped `Value` the adapter maps via `to_response` — so
/// the assembled response is identical to the non-streaming path.
#[derive(Default)]
pub struct OpenAiStreamAccumulator {
    content: String,
    tool_calls: Vec<StreamingToolCall>,
    finish_reason: Option<String>,
    usage: Option<Value>,
}

#[derive(Default)]
struct StreamingToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl OpenAiStreamAccumulator {
    fn ensure_tool(&mut self, index: usize) {
        while self.tool_calls.len() <= index {
            self.tool_calls.push(StreamingToolCall::default());
        }
    }

    /// Process one SSE `data:` payload (`[DONE]` is a no-op). Returns the text delta when
    /// the chunk carried `choices[0].delta.content`.
    pub fn push_event(&mut self, data: &str) -> Option<String> {
        if data.trim() == "[DONE]" {
            return None;
        }
        let value: Value = serde_json::from_str(data).ok()?;
        // Usage rides a trailing chunk (with `stream_options.include_usage`) whose
        // `choices` is empty — read it before bailing on the missing choice.
        if let Some(usage) = value.get("usage") {
            if !usage.is_null() {
                self.usage = Some(usage.clone());
            }
        }
        let choice = value.get("choices")?.get(0)?;
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_owned());
        }
        let delta = choice.get("delta")?;
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                self.ensure_tool(index);
                let entry = &mut self.tool_calls[index];
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        entry.id = id.to_owned();
                    }
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        entry.name = name.to_owned();
                    }
                }
                if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
        let text = delta.get("content").and_then(Value::as_str)?;
        if text.is_empty() {
            return None;
        }
        self.content.push_str(text);
        Some(text.to_owned())
    }

    /// Emit the assembled response as a chat-completion `Value`.
    pub fn finish(self) -> Value {
        let tool_calls: Vec<Value> = self
            .tool_calls
            .into_iter()
            .filter(|call| !call.id.is_empty() || !call.name.is_empty())
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments }
                })
            })
            .collect();
        let mut message = json!({ "content": self.content });
        if !tool_calls.is_empty() {
            message["tool_calls"] = Value::Array(tool_calls);
        }
        let mut response = json!({
            "choices": [{ "message": message, "finish_reason": self.finish_reason }]
        });
        if let Some(usage) = self.usage {
            response["usage"] = usage;
        }
        response
    }
}

// ---------------------------------------------------------------------------
// Port seam
// ---------------------------------------------------------------------------

/// The only seam onto the HTTP transport. Production uses [`HttpPort`]; tests
/// supply a fake so the request / response mapping is covered without a network
/// call. The body is the already-assembled OpenAI chat-completions JSON.
#[async_trait]
pub trait OpenAiCompatiblePort: Send + Sync {
    async fn send(&self, body: Value) -> Result<Value, LlmError>;

    /// Stream the chat-completion, calling `on_delta` per text delta, returning the
    /// fully-assembled response `Value` (ADR 0033, phase 13). Default impl is chunk-once:
    /// it `send()`s and emits the assembled content as one delta — so a test port streams
    /// without real SSE. Only [`HttpPort`] overrides this with the provider's event stream.
    async fn send_stream(&self, body: Value, on_delta: &TokenSink<'_>) -> Result<Value, LlmError> {
        let raw = self.send(body).await?;
        let text = raw
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !text.is_empty() {
            on_delta(text);
        }
        Ok(raw)
    }

    /// Mistral's Conversations API (`POST {base_url}/conversations`), the only Mistral surface
    /// with the built-in `web_search` connector (ailu-core#284). Refused by default: other
    /// servers speaking the chat-completions shape have no such endpoint.
    async fn send_conversation(&self, _body: Value) -> Result<Value, LlmError> {
        Err(LlmError::WebSearchUnsupported(
            "this server has no conversations endpoint".to_owned(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// One adapter for any OpenAI `/chat/completions`-compatible server. The gateway
/// slot it registers under is carried by [`OpenAiCompatibleAdapter::provider`], so
/// several OpenAI-compatible providers (OpenAI, Mistral, OpenRouter, MiniMax,
/// Hugging Face, LM Studio, Ollama) can coexist in one gateway — each in its own slot.
pub struct OpenAiCompatibleAdapter {
    port: Box<dyn OpenAiCompatiblePort>,
    provider: LlmProvider,
    default_model: String,
}

impl OpenAiCompatibleAdapter {
    /// Build an adapter over the given port with an explicit default model,
    /// registering under the [`LlmProvider::Mistral`] slot. Kept for the existing
    /// call sites and tests; new providers use [`OpenAiCompatibleAdapter::with_provider`]
    /// or a named constructor.
    pub fn new(port: Box<dyn OpenAiCompatiblePort>, default_model: impl Into<String>) -> Self {
        Self::with_provider(port, LlmProvider::Mistral, default_model)
    }

    /// Build an adapter over the given port, naming the gateway slot it registers
    /// under. The request's `provider` must match this slot for the gateway to route
    /// to it.
    pub fn with_provider(
        port: Box<dyn OpenAiCompatiblePort>,
        provider: LlmProvider,
        default_model: impl Into<String>,
    ) -> Self {
        OpenAiCompatibleAdapter {
            port,
            provider,
            default_model: default_model.into(),
        }
    }

    /// Mistral cloud: bearer-keyed, hosted at [`MISTRAL_BASE_URL`]. `model`
    /// overrides the [`MISTRAL_DEFAULT_MODEL`] fallback. Pass `api_key: None`
    /// only for testing against a keyless stub.
    pub fn mistral(api_key: Option<String>, model: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| MISTRAL_DEFAULT_MODEL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(MISTRAL_BASE_URL, api_key)),
            provider: LlmProvider::Mistral,
            default_model,
        }
    }

    /// A local Ollama server (keyless, [`OLLAMA_BASE_URL`] by default), registered
    /// under the [`LlmProvider::Ollama`] slot. `model` overrides
    /// [`OLLAMA_DEFAULT_MODEL`]; `base_url` overrides the host.
    pub fn ollama(model: Option<String>, base_url: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| OLLAMA_DEFAULT_MODEL.to_owned());
        let base = base_url.unwrap_or_else(|| OLLAMA_BASE_URL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(base, None)),
            provider: LlmProvider::Ollama,
            default_model,
        }
    }

    /// OpenAI cloud: bearer-keyed, hosted at [`OPENAI_BASE_URL`]. `model` overrides
    /// the [`OPENAI_DEFAULT_MODEL`] fallback.
    pub fn openai(api_key: Option<String>, model: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| OPENAI_DEFAULT_MODEL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(OPENAI_BASE_URL, api_key)),
            provider: LlmProvider::Openai,
            default_model,
        }
    }

    /// A caller-supplied OpenAI-compatible endpoint (vLLM, LM Studio, a gateway, …) registered
    /// under `provider`'s slot. `api_key` is sent as the bearer token when present (keyless
    /// servers pass `None`); `model` is the default when a request names none.
    pub fn custom_endpoint(
        base_url: impl Into<String>,
        provider: LlmProvider,
        api_key: Option<String>,
        model: Option<String>,
    ) -> Self {
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(base_url, api_key)),
            provider,
            default_model: model.unwrap_or_default(),
        }
    }

    /// OpenRouter: bearer-keyed, hosted at [`OPENROUTER_BASE_URL`]. Model ids are
    /// namespaced (e.g. `openai/gpt-4o`); `model` overrides [`OPENROUTER_DEFAULT_MODEL`].
    pub fn openrouter(api_key: Option<String>, model: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| OPENROUTER_DEFAULT_MODEL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(OPENROUTER_BASE_URL, api_key)),
            provider: LlmProvider::Openrouter,
            default_model,
        }
    }

    /// MiniMax cloud: bearer-keyed, hosted at [`MINIMAX_BASE_URL`]. `model` overrides
    /// the [`MINIMAX_DEFAULT_MODEL`] fallback.
    pub fn minimax(api_key: Option<String>, model: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| MINIMAX_DEFAULT_MODEL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(MINIMAX_BASE_URL, api_key)),
            provider: LlmProvider::Minimax,
            default_model,
        }
    }

    /// Hugging Face inference router: bearer-keyed, hosted at [`HUGGINGFACE_BASE_URL`].
    /// `model` overrides the [`HUGGINGFACE_DEFAULT_MODEL`] fallback.
    pub fn huggingface(api_key: Option<String>, model: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| HUGGINGFACE_DEFAULT_MODEL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(HUGGINGFACE_BASE_URL, api_key)),
            provider: LlmProvider::Huggingface,
            default_model,
        }
    }

    /// A local LM Studio server (keyless, [`LMSTUDIO_BASE_URL`] by default),
    /// registered under the [`LlmProvider::Lmstudio`] slot. `model` overrides
    /// [`LMSTUDIO_DEFAULT_MODEL`]; `base_url` overrides the host.
    pub fn lmstudio(model: Option<String>, base_url: Option<String>) -> Self {
        let default_model = model.unwrap_or_else(|| LMSTUDIO_DEFAULT_MODEL.to_owned());
        let base = base_url.unwrap_or_else(|| LMSTUDIO_BASE_URL.to_owned());
        OpenAiCompatibleAdapter {
            port: Box::new(HttpPort::new(base, None)),
            provider: LlmProvider::Lmstudio,
            default_model,
        }
    }

    // Both transport modes must check the model actually sent, including a resolved default.
    fn chat_body(&self, request: &LlmRequest) -> Result<(Value, String), LlmError> {
        let body = build_request_body(request, &self.default_model);
        let model = body["model"].as_str().unwrap_or(&self.default_model);
        for block in request
            .messages
            .iter()
            .filter_map(|m| m.content_blocks.as_ref())
            .flatten()
        {
            let ContentBlock::Image { source } = block else {
                continue;
            };
            // Only exact documented text-only IDs. Local aliases can have different capabilities.
            if self.provider == LlmProvider::Openrouter
                && matches!(
                    model,
                    "amazon/nova-micro-v1" | "meta-llama/llama-3.3-70b-instruct"
                )
            {
                return Err(LlmError::MediaResolution(
                    "this model does not accept images".to_owned(),
                ));
            }
            if let Some(mime) = source.media_type() {
                if !["image/png", "image/jpeg", "image/webp", "image/gif"]
                    .iter()
                    .any(|allowed| mime.eq_ignore_ascii_case(allowed))
                {
                    return Err(LlmError::MediaResolution(
                        "unsupported image format".to_owned(),
                    ));
                }
            }
        }
        let model = model.to_owned();
        Ok((body, model))
    }

    /// ailu-core#284: web search is Mistral's `web_search` connector, through the
    /// Conversations API. Any other provider on this adapter refuses — never a call
    /// answered without the web it asked for.
    async fn complete_with_web_search(
        &self,
        request: &LlmRequest,
    ) -> Result<LlmResponse, LlmError> {
        if self.provider != LlmProvider::Mistral {
            return Err(LlmError::WebSearchUnsupported(format!(
                "provider {:?} has no web search",
                self.provider
            )));
        }
        check_conversation_request(request)?;
        let body = build_conversation_body(request, &self.default_model);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&self.default_model)
            .to_owned();
        let raw = self.port.send_conversation(body).await?;
        Ok(conversation_response(request, model, &raw))
    }

    fn to_response(&self, request: &LlmRequest, model: String, raw: Value) -> LlmResponse {
        // Deserialize defensively: an unexpected shape yields empty defaults
        // rather than an error, mirroring the TS adapter's optional chaining.
        let parsed: OpenAiChatResponse = serde_json::from_value(raw).unwrap_or_default();
        to_response(request, model, parsed)
    }
}

fn to_response(request: &LlmRequest, model: String, raw: OpenAiChatResponse) -> LlmResponse {
    let choice = raw.choices.into_iter().next().unwrap_or_default();
    let content = choice.message.content.unwrap_or_default();

    let tool_calls: Vec<LlmToolCall> = choice
        .message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .map(|call| LlmToolCall {
            id: call.id,
            name: call.function.name,
            input: parse_arguments(&call.function.arguments),
        })
        .collect();

    let usage = raw.usage.unwrap_or_default();

    LlmResponse {
        web_search: None,
        content,
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        stop_reason: choice.finish_reason,
        usage: LlmUsage {
            prompt_tokens: usage.prompt_tokens.unwrap_or(0),
            completion_tokens: usage.completion_tokens.unwrap_or(0),
            cache_read_tokens: usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens),
            cache_write_tokens: usage
                .prompt_tokens_details
                .and_then(|details| details.cache_write_tokens)
                .or(usage.cache_creation_input_tokens),
        },
        model,
        provider: request.provider,
        content_blocks: None,
    }
}

/// What a Conversations web-search call can carry (ailu-core#284): a plain transcript. Client
/// tools, tool results, structured output and media would need Conversations' own entry
/// types, which the gateway does not map yet — refused rather than dropped.
fn check_conversation_request(req: &LlmRequest) -> Result<(), LlmError> {
    let refuse = |what: &str| {
        Err(LlmError::WebSearchUnsupported(format!(
            "{what} in the same call"
        )))
    };
    if req.tools.as_ref().is_some_and(|tools| !tools.is_empty()) {
        return refuse("client tools");
    }
    if req.response_format.is_some() {
        return refuse("structured output");
    }
    for message in &req.messages {
        if message.role == "tool" || message.tool_calls.is_some() {
            return refuse("a tool transcript");
        }
        if message.content_blocks.is_some() {
            return refuse("media content");
        }
    }
    Ok(())
}

/// The Conversations body for a web-search call (ailu-core#284): the system prompt as
/// `instructions`, the transcript as `inputs`, the `web_search` connector, and
/// `store: false` so Mistral keeps no conversation.
pub fn build_conversation_body(req: &LlmRequest, default_model: &str) -> Value {
    let mut instructions: Vec<&str> = Vec::new();
    if let Some(system) = req.system.as_deref().filter(|s| !s.is_empty()) {
        instructions.push(system);
    }
    let mut inputs: Vec<Value> = Vec::new();
    for message in &req.messages {
        if message.role == "system" {
            instructions.push(&message.content);
        } else {
            inputs.push(json!({ "role": message.role, "content": message.content }));
        }
    }
    let mut completion_args = Map::new();
    if let Some(temperature) = req.temperature {
        completion_args.insert("temperature".to_owned(), json!(temperature));
    }
    completion_args.insert(
        "max_tokens".to_owned(),
        json!(crate::output_limit::output_limit(
            &resolve_model(&req.model, default_model),
            req.max_tokens
        )),
    );
    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        json!(resolve_model(&req.model, default_model)),
    );
    if !instructions.is_empty() {
        body.insert("instructions".to_owned(), json!(instructions.join("\n\n")));
    }
    body.insert("inputs".to_owned(), Value::Array(inputs));
    body.insert("tools".to_owned(), json!([{ "type": "web_search" }]));
    body.insert("completion_args".to_owned(), Value::Object(completion_args));
    body.insert("store".to_owned(), json!(false));
    Value::Object(body)
}

/// Map a Conversations response (ailu-core#284). Read defensively: `message.output` content is
/// a string or a list of `text` / `tool_reference` chunks (a `tool_reference` is a page the
/// answer cites); each `tool.execution` of the connector is one search, whose `arguments` carry
/// the query when the API reports it; `usage.connectors.web_search` counts searches when present.
fn conversation_response(request: &LlmRequest, model: String, raw: &Value) -> LlmResponse {
    let str_of =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut outcome = WebSearchOutcome::default();
    let mut content = String::new();
    let mut executions = 0u32;
    for entry in raw
        .get("outputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match entry.get("type").and_then(Value::as_str) {
            Some("tool.execution")
                if entry
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with("web_search")) =>
            {
                executions += 1;
                let query = entry
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
                    .and_then(|arguments| str_of(&arguments, "query"));
                if let Some(query) = query {
                    outcome.queries.push(query);
                }
            }
            Some("message.output") => match entry.get("content") {
                Some(Value::String(text)) => content.push_str(text),
                Some(Value::Array(chunks)) => {
                    for chunk in chunks {
                        match chunk.get("type").and_then(Value::as_str) {
                            Some("text") => content.push_str(
                                chunk
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            ),
                            Some("tool_reference") => {
                                if let Some(url) = str_of(chunk, "url") {
                                    outcome.add_source(WebSource {
                                        url,
                                        title: str_of(chunk, "title").unwrap_or_default(),
                                        cited_text: None,
                                        page_age: None,
                                        cited: true,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    let count = |path: &str| raw.pointer(path).and_then(Value::as_u64).map(|n| n as u32);
    outcome.requests = count("/usage/connectors/web_search")
        .or_else(|| count("/usage/connectors/web_search_premium"))
        .unwrap_or(executions);
    LlmResponse {
        content,
        tool_calls: None,
        stop_reason: Some("stop".to_owned()),
        usage: LlmUsage {
            // The connector's tokens are the search results the model read: counted as input.
            prompt_tokens: count("/usage/prompt_tokens").unwrap_or(0)
                + count("/usage/connector_tokens").unwrap_or(0),
            completion_tokens: count("/usage/completion_tokens").unwrap_or(0),
            cache_read_tokens: None,
            cache_write_tokens: None,
        },
        model,
        provider: request.provider,
        content_blocks: None,
        web_search: Some(outcome),
    }
}

#[async_trait]
impl LlmProviderAdapter for OpenAiCompatibleAdapter {
    fn provider(&self) -> LlmProvider {
        self.provider
    }

    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
        if request.web_search.is_some() {
            return self.complete_with_web_search(&request).await;
        }
        let (body, model) = self.chat_body(&request)?;
        let raw = self.port.send(body).await?;
        Ok(self.to_response(&request, model, raw))
    }

    async fn stream(
        &self,
        request: LlmRequest,
        on_delta: &TokenSink<'_>,
    ) -> Result<LlmResponse, LlmError> {
        // ailu-core#284: a web-search call runs to completion (Mistral searches server-side)
        // and its answer is emitted as one delta.
        if request.web_search.is_some() {
            let response = self.complete_with_web_search(&request).await?;
            if !response.content.is_empty() {
                on_delta(&response.content);
            }
            return Ok(response);
        }
        let (mut body, model) = self.chat_body(&request)?;
        // Ask the server to stream and to include usage on the final chunk.
        if let Value::Object(map) = &mut body {
            map.insert("stream".to_owned(), json!(true));
            map.insert(
                "stream_options".to_owned(),
                json!({ "include_usage": true }),
            );
        }
        // The assembled response is authoritative — same `to_response` mapping as `complete()`.
        let raw = self.port.send_stream(body, on_delta).await?;
        Ok(self.to_response(&request, model, raw))
    }
}

// ---------------------------------------------------------------------------
// Pure request mapping (the seam tests assert against directly)
// ---------------------------------------------------------------------------

/// Map an [`LlmRequest`] to the OpenAI chat-completions body. Pure, so tests
/// assert on it directly. `req.system` folds in as the first `system` message;
/// string-content messages pass through with their role. Tools are emitted
/// **only when non-empty** — never an empty `tools` array. The output budget defaults to
/// 16,000 (subject to known model caps); OpenAI o-series use `max_completion_tokens`.
pub fn build_request_body(req: &LlmRequest, default_model: &str) -> Value {
    let mut messages: Vec<Value> = Vec::new();

    if let Some(system) = &req.system {
        if !system.is_empty() {
            messages.push(json!({ "role": "system", "content": system }));
        }
    }

    fn openai_content_parts(blocks: &[ContentBlock]) -> Vec<Value> {
        // Each block → an OpenAI content part. Image/file via a (data-URI or URL) `url`;
        // audio via inline base64 `input_audio`. An unresolved Artifact source yields no
        // url/data and is skipped (the gateway resolves artifacts before the adapter runs).
        blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(json!({ "type": "text", "text": text })),
                ContentBlock::Image { source } => source
                    .as_url_or_data_uri()
                    .map(|url| json!({ "type": "image_url", "image_url": { "url": url } })),
                ContentBlock::Audio { source } => source.as_base64().map(|(media_type, data)| {
                    let format = media_type.rsplit('/').next().unwrap_or("mp3");
                    json!({ "type": "input_audio", "input_audio": { "data": data, "format": format } })
                }),
                ContentBlock::File { source } => source
                    .as_url_or_data_uri()
                    .map(|url| json!({ "type": "file", "file": { "file_data": url } })),
            })
            .collect()
    }

    for message in &req.messages {
        let mut m = Map::new();
        m.insert("role".to_owned(), json!(message.role));
        // ADR 0030: multimodal — when content blocks are present, content becomes an array of
        // typed parts; otherwise it stays a plain string (byte-identical to before).
        match &message.content_blocks {
            Some(blocks) => {
                m.insert(
                    "content".to_owned(),
                    Value::Array(openai_content_parts(blocks)),
                );
            }
            None => {
                m.insert("content".to_owned(), json!(message.content));
            }
        }
        // Assistant tool calls → OpenAI `tool_calls` (function `arguments` is a JSON string).
        if let Some(calls) = &message.tool_calls {
            m.insert(
                "tool_calls".to_owned(),
                Value::Array(
                    calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": { "name": c.name, "arguments": c.input.to_string() }
                            })
                        })
                        .collect(),
                ),
            );
        }
        // Tool-result message → link it back to the assistant's call id.
        if let Some(id) = &message.tool_call_id {
            m.insert("tool_call_id".to_owned(), json!(id));
        }
        messages.push(Value::Object(m));
    }

    let model = resolve_model(&req.model, default_model);
    let mut body = Map::new();
    body.insert("model".to_owned(), json!(model));
    body.insert("messages".to_owned(), Value::Array(messages));

    // Never emit an empty tools array: providers 400 on it.
    if let Some(tools) = &req.tools {
        if !tools.is_empty() {
            body.insert(
                "tools".to_owned(),
                Value::Array(
                    tools
                        .iter()
                        .map(|tool| {
                            let mut function = Map::new();
                            function.insert("name".to_owned(), json!(tool.name));
                            if let Some(description) = &tool.description {
                                function.insert("description".to_owned(), json!(description));
                            }
                            function.insert("parameters".to_owned(), tool.input_schema.clone());
                            json!({ "type": "function", "function": Value::Object(function) })
                        })
                        .collect(),
                ),
            );
        }
    }

    if let Some(temperature) = req.temperature {
        body.insert("temperature".to_owned(), json!(temperature));
    }
    let o_series = model
        .strip_prefix("openai/")
        .unwrap_or(&model)
        .split('-')
        .next()
        .and_then(|family| family.strip_prefix('o'))
        .is_some_and(|version| !version.is_empty() && version.bytes().all(|c| c.is_ascii_digit()));
    // OpenAI o-series reject max_tokens; routers and other compatible servers keep their API.
    let budget_parameter = if req.provider == LlmProvider::Openai && o_series {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    body.insert(
        budget_parameter.to_owned(),
        json!(crate::output_limit::output_limit(&model, req.max_tokens)),
    );

    // ADR 0029: native JSON-schema-constrained generation. OpenAI-compatible providers take
    // a top-level `response_format`. Aggregators / local servers that don't support it ignore
    // the field; the in-engine validation floor still enforces conformance.
    if let Some(ResponseFormat::JsonSchema {
        name,
        schema,
        strict,
    }) = &req.response_format
    {
        body.insert(
            "response_format".to_owned(),
            json!({
                "type": "json_schema",
                "json_schema": { "name": name, "schema": schema, "strict": strict }
            }),
        );
    }

    Value::Object(body)
}

/// Keep an explicit model id; otherwise fall back to the provider default.
fn resolve_model(model: &str, default_model: &str) -> String {
    if looks_like_model_id(model) {
        model.to_owned()
    } else {
        default_model.to_owned()
    }
}

/// Heuristic for "is this a real model id for this provider" vs an agent
/// placeholder (e.g. `claude-opus-4-8`, `react-agent`). Anthropic ids and the
/// agent's default Claude model don't belong here, so route them onto the
/// provider default instead.
fn looks_like_model_id(model: &str) -> bool {
    if model.is_empty() {
        return false;
    }
    // Namespaced ids (OpenRouter, Hugging Face) like `openai/gpt-4o` or
    // `anthropic/claude-3.5-sonnet` are always explicit provider model ids.
    if model.contains('/') {
        return true;
    }
    if model.starts_with("claude-") {
        return false;
    }
    if model == "react-agent" || model == "mock" || model == "mock-model" {
        return false;
    }
    true
}

/// Tool-call arguments arrive as a JSON string; parse defensively, default to `{}`.
fn parse_arguments(raw: &str) -> Value {
    if raw.is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::Object(Map::new()))
}

// ---------------------------------------------------------------------------
// HTTP port (the only code that touches the network)
// ---------------------------------------------------------------------------

/// Real [`OpenAiCompatiblePort`] over `POST {base_url}/chat/completions`. Sends
/// `Authorization: Bearer <key>` when a key is present + `content-type:
/// application/json`. A non-2xx response surfaces as [`LlmError::Provider`] with
/// the status only.
pub struct HttpPort {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
}

impl HttpPort {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        HttpPort {
            client: crate::http::http_client(),
            base_url: base_url.into(),
            api_key,
        }
    }
}

#[async_trait]
impl OpenAiCompatiblePort for HttpPort {
    /// `POST {base_url}/conversations` (ailu-core#284) — Mistral cloud only; the adapter never
    /// calls it for another provider. Same auth and error mapping as `send()`.
    async fn send_conversation(&self, body: Value) -> Result<Value, LlmError> {
        let url = format!("{}/conversations", self.base_url.trim_end_matches('/'));
        let mut builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(api_key) = &self.api_key {
            if !api_key.is_empty() {
                builder = builder.header("authorization", format!("Bearer {api_key}"));
            }
        }
        let response = builder.json(&body).send().await.map_err(|err| {
            LlmError::Provider(format!(
                "mistral conversations request failed: {}",
                send_failure(&err)
            ))
        })?;
        let status = response.status();
        if !status.is_success() {
            // The status only: the body may echo the key or the prompt.
            return Err(LlmError::Provider(format!(
                "mistral conversations returned {status}"
            )));
        }
        response.json::<Value>().await.map_err(|_| {
            LlmError::Provider(format!(
                "mistral conversations response decode failed: {NO_JSON_RESPONSE}"
            ))
        })
    }

    async fn send(&self, body: Value) -> Result<Value, LlmError> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(api_key) = &self.api_key {
            if !api_key.is_empty() {
                builder = builder.header("authorization", format!("Bearer {api_key}"));
            }
        }

        let response = builder.json(&body).send().await.map_err(|err| {
            LlmError::Provider(format!(
                "openai-compatible request failed: {}",
                send_failure(&err)
            ))
        })?;

        let status = response.status();
        if !status.is_success() {
            // The status only: the body may echo the key or the prompt.
            return Err(LlmError::Provider(format!(
                "openai-compatible returned {status}"
            )));
        }

        response.json::<Value>().await.map_err(|_| {
            LlmError::Provider(format!(
                "openai-compatible response decode failed: {NO_JSON_RESPONSE}"
            ))
        })
    }

    /// Real SSE over `POST {base_url}/chat/completions` with `"stream": true`. Frames the
    /// byte stream and folds the chunks through [`OpenAiStreamAccumulator`], emitting each
    /// text delta live. Transport verified on a live key (probe), not in CI — like `send()`;
    /// the chunk reassembly is unit-tested offline through the accumulator.
    async fn send_stream(&self, body: Value, on_delta: &TokenSink<'_>) -> Result<Value, LlmError> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(api_key) = &self.api_key {
            if !api_key.is_empty() {
                builder = builder.header("authorization", format!("Bearer {api_key}"));
            }
        }

        let response = builder.json(&body).send().await.map_err(|err| {
            LlmError::Provider(format!(
                "openai-compatible stream request failed: {}",
                send_failure(&err)
            ))
        })?;

        let status = response.status();
        if !status.is_success() {
            // The status only: the body may echo the key or the prompt.
            return Err(LlmError::Provider(format!(
                "openai-compatible returned {status}"
            )));
        }

        let mut decoder = SseDecoder::default();
        let mut accumulator = OpenAiStreamAccumulator::default();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|_| {
                LlmError::Provider(format!(
                    "openai-compatible stream read failed: {NO_RESPONSE}"
                ))
            })?;
            for payload in decoder.push_bytes(&bytes) {
                if let Some(delta) = accumulator.push_event(&payload) {
                    on_delta(&delta);
                }
            }
        }
        if let Some(payload) = decoder.finish() {
            if let Some(delta) = accumulator.push_event(&payload) {
                on_delta(&delta);
            }
        }
        Ok(accumulator.finish())
    }
}

// ---------------------------------------------------------------------------
// Tests (mirror the TS suite — no network, fake recording port)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::gateway::{DefaultLlmGateway, LlmGateway};
    use crate::types::{LlmMessage, LlmToolDef, MediaSource, ResponseFormat};

    /// Captures each body the adapter sends and returns a canned response.
    struct RecordingPort {
        bodies: Arc<Mutex<Vec<Value>>>,
        response: Value,
    }

    #[async_trait]
    impl OpenAiCompatiblePort for RecordingPort {
        async fn send(&self, body: Value) -> Result<Value, LlmError> {
            self.bodies.lock().unwrap().push(body);
            Ok(self.response.clone())
        }
    }

    fn recording_port(response: Value) -> (Box<dyn OpenAiCompatiblePort>, Arc<Mutex<Vec<Value>>>) {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let port = RecordingPort {
            bodies: Arc::clone(&bodies),
            response,
        };
        (Box::new(port), bodies)
    }

    /// A port that always errors — to cover the non-2xx surfacing through `complete`.
    struct FailingPort;

    #[async_trait]
    impl OpenAiCompatiblePort for FailingPort {
        async fn send(&self, _body: Value) -> Result<Value, LlmError> {
            Err(LlmError::Provider(
                "openai-compatible returned 400 Bad Request: bad".to_owned(),
            ))
        }
    }

    fn text_response() -> Value {
        json!({
            "choices": [
                { "message": { "content": "hello" }, "finish_reason": "stop" }
            ],
            "usage": { "prompt_tokens": 12, "completion_tokens": 8 }
        })
    }

    fn base_request() -> LlmRequest {
        LlmRequest {
            web_search: None,
            provider: LlmProvider::Mistral,
            model: "mistral-small-latest".to_owned(),
            messages: vec![LlmMessage::text("user", "Hi")],
            system: None,
            tools: None,
            max_tokens: None,
            temperature: None,
            run_id: None,
            response_format: None,
        }
    }

    async fn assert_reasoning_output_parameter(max_tokens: Option<u32>, expected: u32) {
        for model in ["o1", "o3", "o3-mini", "o4-mini", "openai/o3", "react-agent"] {
            let (port, bodies) = recording_port(text_response());
            let adapter = OpenAiCompatibleAdapter::with_provider(port, LlmProvider::Openai, "o3");
            let request = LlmRequest {
                provider: LlmProvider::Openai,
                model: model.to_owned(),
                max_tokens,
                ..base_request()
            };
            adapter.complete(request.clone()).await.unwrap();
            adapter.stream(request, &|_| {}).await.unwrap();
            for body in bodies.lock().unwrap().iter() {
                assert_eq!(body["max_completion_tokens"], json!(expected), "{model}");
                assert!(body.get("max_tokens").is_none(), "{model}");
            }
        }
    }

    #[tokio::test]
    async fn reasoning_models_use_completion_parameter_for_default_budget() {
        assert_reasoning_output_parameter(None, 16000).await;
    }

    #[tokio::test]
    async fn reasoning_models_use_completion_parameter_for_explicit_budget() {
        assert_reasoning_output_parameter(Some(20000), 20000).await;
    }

    #[test]
    fn other_providers_keep_their_max_tokens_parameter() {
        for provider in [
            LlmProvider::Openrouter,
            LlmProvider::Mistral,
            LlmProvider::Ollama,
        ] {
            for max_tokens in [None, Some(20000)] {
                let body = build_request_body(
                    &LlmRequest {
                        provider,
                        model: "openai/o3".to_owned(),
                        max_tokens,
                        ..base_request()
                    },
                    "o3",
                );
                assert_eq!(body["max_tokens"], json!(max_tokens.unwrap_or(16000)));
                assert!(body.get("max_completion_tokens").is_none());
            }
        }
    }

    #[tokio::test]
    async fn output_limit_respects_lower_model_caps_and_explicit_overrides() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, "gpt-4");
        for (model, max_tokens) in [
            ("gpt-4", None),
            ("gpt-4", Some(20000)),
            ("custom-model", Some(20000)),
        ] {
            adapter
                .complete(LlmRequest {
                    model: model.to_owned(),
                    max_tokens,
                    ..base_request()
                })
                .await
                .unwrap();
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0]["max_tokens"], json!(8192));
        assert_eq!(bodies[1]["max_tokens"], json!(8192));
        assert_eq!(bodies[2]["max_tokens"], json!(20000));
    }

    #[test]
    fn caps_legacy_and_routed_models_without_guessing_unknown_models() {
        for (model, expected) in [
            ("gpt-4-turbo", 4096),
            ("gpt-3.5-turbo", 4096),
            ("openai/gpt-4", 8192),
            ("constructor", 16000),
        ] {
            let req = LlmRequest {
                model: model.to_owned(),
                ..base_request()
            };
            assert_eq!(
                build_request_body(&req, MISTRAL_DEFAULT_MODEL)["max_tokens"],
                json!(expected)
            );
        }
    }

    #[tokio::test]
    async fn exposes_provider_cache_write_usage_without_inventing_it() {
        for (usage, read, write) in [
            (
                json!({"prompt_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 12}}),
                Some(50),
                Some(12),
            ),
            (json!({"cache_creation_input_tokens": 19}), None, Some(19)),
            (
                json!({"prompt_tokens_details": {"cache_write_tokens": 0}}),
                None,
                Some(0),
            ),
            (json!({"prompt_tokens": 100}), None, None),
        ] {
            let mut raw = text_response();
            raw["usage"] = usage;
            let (port, _) = recording_port(raw);
            let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);
            let result = adapter.complete(base_request()).await.unwrap();
            assert_eq!(result.usage.cache_read_tokens, read);
            assert_eq!(result.usage.cache_write_tokens, write);
            let wire = serde_json::to_value(result).unwrap();
            assert_eq!(
                wire["usage"]
                    .get("cacheWriteTokens")
                    .and_then(Value::as_u64),
                write.map(u64::from)
            );
        }
    }

    #[tokio::test]
    async fn folds_system_first_and_maps_tools_with_input_schema_as_parameters() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let request = LlmRequest {
            system: Some("You are a helpful agent.".to_owned()),
            tools: Some(vec![LlmToolDef {
                name: "search".to_owned(),
                description: Some("Search things".to_owned()),
                input_schema: json!({ "type": "object", "properties": { "query": { "type": "string" } } }),
            }]),
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        let bodies = bodies.lock().unwrap();
        let body = &bodies[0];

        // req.system folds in as the FIRST message.
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], json!("system"));
        assert_eq!(messages[0]["content"], json!("You are a helpful agent."));
        assert_eq!(messages[1]["role"], json!("user"));
        assert_eq!(messages[1]["content"], json!("Hi"));

        // Tools map to function shape; parameters == input_schema verbatim.
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], json!("function"));
        assert_eq!(tools[0]["function"]["name"], json!("search"));
        assert_eq!(tools[0]["function"]["description"], json!("Search things"));
        assert_eq!(
            tools[0]["function"]["parameters"],
            json!({ "type": "object", "properties": { "query": { "type": "string" } } })
        );
    }

    #[tokio::test]
    async fn response_format_maps_to_top_level_json_schema() {
        // ADR 0029: an OpenAI-compatible request carries a top-level `response_format`.
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let request = LlmRequest {
            response_format: Some(ResponseFormat::JsonSchema {
                name: "Verdict".to_owned(),
                schema: json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } }),
                strict: true,
            }),
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        let bodies = bodies.lock().unwrap();
        let rf = &bodies[0]["response_format"];
        assert_eq!(rf["type"], json!("json_schema"));
        assert_eq!(rf["json_schema"]["name"], json!("Verdict"));
        assert_eq!(rf["json_schema"]["strict"], json!(true));
        assert_eq!(
            rf["json_schema"]["schema"],
            json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } })
        );
    }

    #[tokio::test]
    async fn vision_guard_checks_standalone_media_before_dispatch() {
        let mut gateway = DefaultLlmGateway::new();
        let (port, bodies) = recording_port(text_response());
        gateway.register_adapter(Box::new(OpenAiCompatibleAdapter::new(
            port,
            MISTRAL_DEFAULT_MODEL,
        )));
        let inline = |size| MediaSource::Base64 {
            media_type: "image/png".to_owned(),
            data: "A".repeat(size),
        };
        let image = |source| LlmRequest {
            messages: vec![LlmMessage::with_blocks(
                "user",
                vec![ContentBlock::Image { source }],
            )],
            ..base_request()
        };
        for (cause, source) in [
            (
                "artifact",
                MediaSource::Artifact {
                    artifact_id: "missing".to_owned(),
                    media_type: "image/png".to_owned(),
                    version: None,
                },
            ),
            ("cap", inline(crate::MAX_INLINE_MEDIA_BASE64_LEN + 4)),
            (
                "image format",
                MediaSource::Base64 {
                    media_type: "image/x-unknown".to_owned(),
                    data: "AAAA".to_owned(),
                },
            ),
        ] {
            let request = image(source);
            for result in [
                gateway.complete(request.clone()).await,
                gateway.stream(request, &|_| {}).await,
            ] {
                assert!(
                    matches!(result, Err(LlmError::MediaResolution(reason)) if reason.contains(cause))
                );
            }
        }
        assert!(bodies.lock().unwrap().is_empty());
        gateway
            .complete(image(inline(crate::MAX_INLINE_MEDIA_BASE64_LEN)))
            .await
            .unwrap();
        let bodies = bodies.lock().unwrap();
        let url = &bodies[0]["messages"][0]["content"][0]["image_url"]["url"];
        assert!(url.as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn vision_guard_rejects_known_text_only_models_but_still_sends_text() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::with_provider(
            port,
            LlmProvider::Openrouter,
            "amazon/nova-micro-v1",
        );
        // The agent placeholder resolves to the adapter's default, also text-only.
        for model in [
            "react-agent",
            "amazon/nova-micro-v1",
            "meta-llama/llama-3.3-70b-instruct",
        ] {
            let mut request = LlmRequest {
                provider: LlmProvider::Openrouter,
                model: model.to_owned(),
                ..base_request()
            };
            adapter.complete(request.clone()).await.unwrap();
            request.messages.push(LlmMessage::with_blocks(
                "user",
                vec![ContentBlock::Image {
                    source: MediaSource::Url {
                        url: "https://example.invalid/pixel.png".to_owned(),
                        media_type: None,
                    },
                }],
            ));
            for result in [
                adapter.complete(request.clone()).await,
                adapter.stream(request, &|_| {}).await,
            ] {
                assert!(
                    matches!(result, Err(LlmError::MediaResolution(reason)) if reason.contains("does not accept images"))
                );
            }
        }
        assert_eq!(bodies.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn image_content_block_maps_to_an_image_url_part() {
        // ADR 0030: a message with content blocks → an OpenAI content ARRAY of typed parts.
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let request = LlmRequest {
            messages: vec![LlmMessage::with_blocks(
                "user",
                vec![
                    ContentBlock::Text {
                        text: "what is this?".to_owned(),
                    },
                    ContentBlock::Image {
                        source: MediaSource::Base64 {
                            media_type: "image/png".to_owned(),
                            data: "AAAA".to_owned(),
                        },
                    },
                ],
            )],
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        let bodies = bodies.lock().unwrap();
        let msgs = bodies[0]["messages"].as_array().unwrap();
        let user = msgs.iter().find(|m| m["content"].is_array()).unwrap();
        let parts = user["content"].as_array().unwrap();
        assert_eq!(parts[0], json!({ "type": "text", "text": "what is this?" }));
        assert_eq!(parts[1]["type"], json!("image_url"));
        assert_eq!(
            parts[1]["image_url"]["url"],
            json!("data:image/png;base64,AAAA")
        );
    }

    #[tokio::test]
    async fn url_image_maps_to_the_url_verbatim() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);
        let request = LlmRequest {
            messages: vec![LlmMessage::with_blocks(
                "user",
                vec![ContentBlock::Image {
                    source: MediaSource::Url {
                        url: "https://cdn/x.png".to_owned(),
                        media_type: None,
                    },
                }],
            )],
            ..base_request()
        };
        adapter.complete(request).await.unwrap();
        let bodies = bodies.lock().unwrap();
        let msgs = bodies[0]["messages"].as_array().unwrap();
        let user = msgs.iter().find(|m| m["content"].is_array()).unwrap();
        assert_eq!(
            user["content"][0]["image_url"]["url"],
            json!("https://cdn/x.png")
        );
    }

    #[tokio::test]
    async fn never_emits_a_tools_key_when_there_are_no_tools() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        // No tools at all, and an explicitly empty list — both must omit `tools`.
        adapter.complete(base_request()).await.unwrap();
        let request = LlmRequest {
            tools: Some(vec![]),
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        let bodies = bodies.lock().unwrap();
        assert!(bodies[0].get("tools").is_none());
        assert!(bodies[1].get("tools").is_none());
    }

    #[tokio::test]
    async fn maps_text_only_completion_and_usage() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let request = LlmRequest {
            temperature: Some(0.5),
            response_format: None,
            max_tokens: Some(256),
            ..base_request()
        };
        let result = adapter.complete(request).await.unwrap();

        assert_eq!(result.content, "hello");
        assert_eq!(result.tool_calls, None);
        assert_eq!(result.stop_reason.as_deref(), Some("stop"));
        assert_eq!(result.usage.prompt_tokens, 12);
        assert_eq!(result.usage.completion_tokens, 8);
        assert_eq!(result.provider, LlmProvider::Mistral);

        // temperature / max_tokens are emitted only when present.
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0]["temperature"], json!(0.5));
        assert_eq!(bodies[0]["max_tokens"], json!(256));
    }

    #[tokio::test]
    async fn defaults_output_limit_and_omits_temperature_when_absent() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        adapter.complete(base_request()).await.unwrap();

        let bodies = bodies.lock().unwrap();
        assert!(bodies[0].get("temperature").is_none());
        assert_eq!(bodies[0]["max_tokens"], json!(16000));
    }

    #[tokio::test]
    async fn parses_tool_calls_with_json_string_arguments() {
        let response = json!({
            "choices": [{
                "message": {
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "search", "arguments": "{\"query\":\"ailu\"}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let (port, _bodies) = recording_port(response);
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let result = adapter.complete(base_request()).await.unwrap();

        assert_eq!(result.content, "");
        assert_eq!(result.stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            result.tool_calls,
            Some(vec![LlmToolCall {
                id: "call_1".to_owned(),
                name: "search".to_owned(),
                input: json!({ "query": "ailu" }),
            }])
        );
    }

    #[tokio::test]
    async fn surfaces_a_non_2xx_as_a_provider_error() {
        let adapter = OpenAiCompatibleAdapter::new(Box::new(FailingPort), MISTRAL_DEFAULT_MODEL);

        let error = adapter.complete(base_request()).await.unwrap_err();

        match error {
            LlmError::Provider(message) => {
                assert!(message.contains("400"));
                assert!(message.contains("bad"));
            }
            other => panic!("expected a provider error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn routes_through_the_default_gateway_on_mistral() {
        let (port, _bodies) = recording_port(text_response());
        let mut gateway = DefaultLlmGateway::new();
        gateway.register_adapter(Box::new(OpenAiCompatibleAdapter::new(
            port,
            MISTRAL_DEFAULT_MODEL,
        )));

        let result = gateway.complete(base_request()).await.unwrap();

        assert_eq!(result.content, "hello");
        assert_eq!(result.provider, LlmProvider::Mistral);
    }

    #[tokio::test]
    async fn falls_back_to_the_default_model_for_placeholder_ids() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        // `claude-opus-4-8` is the agent placeholder, not a Mistral model id.
        let request = LlmRequest {
            model: "claude-opus-4-8".to_owned(),
            ..base_request()
        };
        let result = adapter.complete(request).await.unwrap();

        assert_eq!(
            bodies.lock().unwrap()[0]["model"],
            json!("mistral-small-latest")
        );
        assert_eq!(result.model, "mistral-small-latest");
    }

    #[tokio::test]
    async fn keeps_an_explicit_provider_model_id() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);

        let request = LlmRequest {
            model: "mistral-large-latest".to_owned(),
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        assert_eq!(
            bodies.lock().unwrap()[0]["model"],
            json!("mistral-large-latest")
        );
    }

    #[test]
    fn mistral_constructor_uses_the_hosted_defaults() {
        let adapter = OpenAiCompatibleAdapter::mistral(Some("sk-test".to_owned()), None);
        assert_eq!(adapter.provider(), LlmProvider::Mistral);
        assert_eq!(adapter.default_model, MISTRAL_DEFAULT_MODEL);

        let custom =
            OpenAiCompatibleAdapter::mistral(None, Some("mistral-large-latest".to_owned()));
        assert_eq!(custom.default_model, "mistral-large-latest");
    }

    #[test]
    fn ollama_constructor_uses_the_local_defaults() {
        let adapter = OpenAiCompatibleAdapter::ollama(None, None);
        assert_eq!(adapter.provider(), LlmProvider::Ollama);
        assert_eq!(adapter.default_model, OLLAMA_DEFAULT_MODEL);

        let custom = OpenAiCompatibleAdapter::ollama(
            Some("llama3".to_owned()),
            Some("http://example.test/v1".to_owned()),
        );
        assert_eq!(custom.default_model, "llama3");
    }

    #[test]
    fn named_constructors_register_under_their_own_provider_slot() {
        // Each hosted provider lands in its own gateway slot with its own default model.
        let openai = OpenAiCompatibleAdapter::openai(Some("sk".to_owned()), None);
        assert_eq!(openai.provider(), LlmProvider::Openai);
        assert_eq!(openai.default_model, OPENAI_DEFAULT_MODEL);

        let openrouter = OpenAiCompatibleAdapter::openrouter(Some("sk".to_owned()), None);
        assert_eq!(openrouter.provider(), LlmProvider::Openrouter);
        assert_eq!(openrouter.default_model, OPENROUTER_DEFAULT_MODEL);

        let minimax = OpenAiCompatibleAdapter::minimax(Some("sk".to_owned()), None);
        assert_eq!(minimax.provider(), LlmProvider::Minimax);
        assert_eq!(minimax.default_model, MINIMAX_DEFAULT_MODEL);

        let hf = OpenAiCompatibleAdapter::huggingface(Some("hf".to_owned()), None);
        assert_eq!(hf.provider(), LlmProvider::Huggingface);
        assert_eq!(hf.default_model, HUGGINGFACE_DEFAULT_MODEL);

        let lmstudio = OpenAiCompatibleAdapter::lmstudio(None, None);
        assert_eq!(lmstudio.provider(), LlmProvider::Lmstudio);
        assert_eq!(lmstudio.default_model, LMSTUDIO_DEFAULT_MODEL);
    }

    #[tokio::test]
    async fn two_openai_compatible_providers_coexist_in_one_gateway() {
        // The whole point of the configurable provider slot: register OpenAI and
        // OpenRouter side by side and route each request to its own adapter.
        let (openai_port, _o) = recording_port(json!({
            "choices": [{ "message": { "content": "from-openai" }, "finish_reason": "stop" }]
        }));
        let (router_port, _r) = recording_port(json!({
            "choices": [{ "message": { "content": "from-openrouter" }, "finish_reason": "stop" }]
        }));

        let mut gateway = DefaultLlmGateway::new();
        gateway.register_adapter(Box::new(OpenAiCompatibleAdapter::with_provider(
            openai_port,
            LlmProvider::Openai,
            OPENAI_DEFAULT_MODEL,
        )));
        gateway.register_adapter(Box::new(OpenAiCompatibleAdapter::with_provider(
            router_port,
            LlmProvider::Openrouter,
            OPENROUTER_DEFAULT_MODEL,
        )));

        let openai = gateway
            .complete(LlmRequest {
                provider: LlmProvider::Openai,
                ..base_request()
            })
            .await
            .unwrap();
        let router = gateway
            .complete(LlmRequest {
                provider: LlmProvider::Openrouter,
                ..base_request()
            })
            .await
            .unwrap();

        assert_eq!(openai.content, "from-openai");
        assert_eq!(openai.provider, LlmProvider::Openai);
        assert_eq!(router.content, "from-openrouter");
        assert_eq!(router.provider, LlmProvider::Openrouter);
    }

    #[tokio::test]
    async fn keeps_a_namespaced_model_id_verbatim() {
        let (port, bodies) = recording_port(text_response());
        let adapter = OpenAiCompatibleAdapter::with_provider(
            port,
            LlmProvider::Openrouter,
            OPENROUTER_DEFAULT_MODEL,
        );

        let request = LlmRequest {
            provider: LlmProvider::Openrouter,
            model: "anthropic/claude-3.5-sonnet".to_owned(),
            ..base_request()
        };
        adapter.complete(request).await.unwrap();

        // A `/`-namespaced id is explicit and must not be rewritten to the default,
        // even though it contains `claude-`.
        assert_eq!(
            bodies.lock().unwrap()[0]["model"],
            json!("anthropic/claude-3.5-sonnet")
        );
    }

    #[test]
    fn empty_tool_call_arguments_default_to_an_empty_object() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments("not json"), json!({}));
        assert_eq!(parse_arguments("{\"a\":1}"), json!({ "a": 1 }));
    }

    #[test]
    fn deserializes_the_real_wire_response_shape() {
        let raw: OpenAiChatResponse = serde_json::from_str(
            r#"{
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": "mistral-small-latest",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Hi there.",
                        "tool_calls": [{
                            "id": "call_01",
                            "type": "function",
                            "function": { "name": "search", "arguments": "{\"q\":\"x\"}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14 }
            }"#,
        )
        .unwrap();

        let choice = &raw.choices[0];
        assert_eq!(choice.message.content.as_deref(), Some("Hi there."));
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        let tool_calls = choice.message.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].function.name, "search");
        assert_eq!(raw.usage.as_ref().unwrap().prompt_tokens, Some(10));
    }

    /// ADR 0033 phase 13: the SSE accumulator reassembles a streamed chat-completion —
    /// content deltas in order, usage from the trailing chunk, mapped to the same response.
    #[test]
    fn stream_accumulator_reassembles_a_text_completion() {
        let mut acc = OpenAiStreamAccumulator::default();
        let deltas: Vec<String> = [
            r#"{"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"Hel"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":5,"cache_write_tokens":17}}}"#,
            "[DONE]",
        ]
        .iter()
        .filter_map(|e| acc.push_event(e))
        .collect();
        assert_eq!(deltas, vec!["Hel".to_owned(), "lo".to_owned()]);

        let raw = acc.finish();
        let request = LlmRequest {
            web_search: None,
            provider: LlmProvider::Openai,
            model: "gpt-x".to_owned(),
            messages: vec![],
            system: None,
            tools: None,
            max_tokens: None,
            temperature: None,
            response_format: None,
            run_id: None,
        };
        let response = to_response(
            &request,
            "gpt-x".to_owned(),
            serde_json::from_value(raw).unwrap(),
        );
        assert_eq!(response.content, "Hello");
        assert_eq!(response.stop_reason.as_deref(), Some("stop"));
        assert_eq!(response.usage.prompt_tokens, 9);
        assert_eq!(response.usage.completion_tokens, 2);
        assert_eq!(response.usage.cache_read_tokens, Some(5));
        assert_eq!(response.usage.cache_write_tokens, Some(17));
    }

    /// Streamed `tool_calls` arrive as fragments (id+name on the first, `arguments` split
    /// across chunks); the accumulator concatenates them into one structured call.
    #[test]
    fn stream_accumulator_reassembles_streamed_tool_calls() {
        let mut acc = OpenAiStreamAccumulator::default();
        for event in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"search","arguments":""}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"q\":"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"rust\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ] {
            assert_eq!(acc.push_event(event), None);
        }
        let raw = acc.finish();
        let request = LlmRequest {
            web_search: None,
            provider: LlmProvider::Openai,
            model: "gpt-x".to_owned(),
            messages: vec![],
            system: None,
            tools: None,
            max_tokens: None,
            temperature: None,
            response_format: None,
            run_id: None,
        };
        let response = to_response(
            &request,
            "gpt-x".to_owned(),
            serde_json::from_value(raw).unwrap(),
        );
        let calls = response.tool_calls.expect("tool calls assembled");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "search");
        assert_eq!(calls[0].input, json!({ "q": "rust" }));
    }

    // --- ailu-core#284: Mistral web search through the Conversations API ----------------

    /// Records conversation bodies; `send()` must never be reached on the web-search path.
    struct ConversationPort {
        bodies: Arc<Mutex<Vec<Value>>>,
        response: Value,
    }

    #[async_trait]
    impl OpenAiCompatiblePort for ConversationPort {
        async fn send(&self, _body: Value) -> Result<Value, LlmError> {
            panic!("a web-search call must not use chat/completions");
        }
        async fn send_conversation(&self, body: Value) -> Result<Value, LlmError> {
            self.bodies.lock().unwrap().push(body);
            Ok(self.response.clone())
        }
    }

    fn conversation_port(
        response: Value,
    ) -> (Box<dyn OpenAiCompatiblePort>, Arc<Mutex<Vec<Value>>>) {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let port = ConversationPort {
            bodies: Arc::clone(&bodies),
            response,
        };
        (Box::new(port), bodies)
    }

    fn web_request() -> LlmRequest {
        LlmRequest {
            web_search: Some(crate::types::WebSearchConfig {
                max_uses: 3,
                allowed_domains: None,
                blocked_domains: None,
            }),
            system: Some("Answer in French.".to_owned()),
            temperature: Some(0.2),
            messages: vec![
                LlmMessage::text("user", "Où en est Cohere en Europe ?"),
                LlmMessage::text("assistant", "Je regarde."),
                LlmMessage::text("user", "Et ses tarifs ?"),
            ],
            ..base_request()
        }
    }

    /// The Conversations response shape (outputs + usage) for a `web_search` call.
    fn searched_conversation() -> Value {
        json!({
            "conversation_id": "conv_0",
            "object": "conversation.response",
            "outputs": [
                { "type": "tool.execution", "object": "entry", "name": "web_search", "id": "tool_exec_0",
                  "arguments": "{\"query\": \"cohere tarifs europe\"}" },
                { "type": "message.output", "object": "entry", "role": "assistant", "id": "msg_0",
                  "content": [
                      { "type": "text", "text": "Cohere héberge en Europe " },
                      { "type": "tool_reference", "tool": "web_search", "title": "Cohere EU",
                        "url": "https://cohere.com/eu", "source": "brave" },
                      { "type": "text", "text": "; les prix sont sur devis." },
                      { "type": "tool_reference", "tool": "web_search", "title": "Cohere EU",
                        "url": "https://cohere.com/eu", "source": "brave" }
                  ] }
            ],
            "usage": { "prompt_tokens": 188, "completion_tokens": 55, "total_tokens": 7355,
                       "connector_tokens": 7112, "connectors": { "web_search": 1 } }
        })
    }

    #[tokio::test]
    async fn mistral_web_search_goes_through_conversations_and_keeps_nothing() {
        let (port, bodies) = conversation_port(searched_conversation());
        let adapter = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL);
        let response = adapter.complete(web_request()).await.unwrap();

        let body = bodies.lock().unwrap()[0].clone();
        assert_eq!(
            body,
            json!({
                "model": "mistral-small-latest",
                "instructions": "Answer in French.",
                "inputs": [
                    { "role": "user", "content": "Où en est Cohere en Europe ?" },
                    { "role": "assistant", "content": "Je regarde." },
                    { "role": "user", "content": "Et ses tarifs ?" }
                ],
                "tools": [{ "type": "web_search" }],
                "completion_args": { "temperature": 0.2, "max_tokens": 16000 },
                "store": false
            })
        );

        assert_eq!(
            response.content,
            "Cohere héberge en Europe ; les prix sont sur devis."
        );
        // The connector's tokens (search results read by the model) count as input.
        assert_eq!(response.usage.prompt_tokens, 188 + 7112);
        assert_eq!(response.usage.completion_tokens, 55);
        let outcome = response.web_search.expect("a web search outcome");
        assert_eq!(outcome.requests, 1);
        assert_eq!(outcome.queries, vec!["cohere tarifs europe".to_owned()]);
        // Two references to the same page: one source, cited.
        assert_eq!(
            outcome.sources,
            vec![WebSource {
                url: "https://cohere.com/eu".to_owned(),
                title: "Cohere EU".to_owned(),
                cited_text: None,
                page_age: None,
                cited: true,
            }]
        );
    }

    #[tokio::test]
    async fn mistral_counts_searches_from_executions_when_usage_does_not() {
        let mut raw = searched_conversation();
        raw["usage"].as_object_mut().unwrap().remove("connectors");
        let (port, _) = conversation_port(raw);
        let response = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL)
            .complete(web_request())
            .await
            .unwrap();
        assert_eq!(response.web_search.unwrap().requests, 1);
    }

    #[tokio::test]
    async fn web_search_is_refused_where_it_cannot_run() {
        // Another provider on this adapter: no web search, never a call without it.
        let (port, bodies) = conversation_port(searched_conversation());
        let openai = OpenAiCompatibleAdapter::with_provider(port, LlmProvider::Openai, "gpt-4o");
        let error = openai
            .complete(LlmRequest {
                provider: LlmProvider::Openai,
                ..web_request()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::WebSearchUnsupported(_)),
            "{error:?}"
        );
        assert!(bodies.lock().unwrap().is_empty());

        // Mistral, but with client tools or a tool transcript in the call.
        for request in [
            LlmRequest {
                tools: Some(vec![LlmToolDef {
                    name: "search_kb".to_owned(),
                    description: None,
                    input_schema: json!({ "type": "object" }),
                }]),
                ..web_request()
            },
            LlmRequest {
                messages: vec![LlmMessage {
                    role: "tool".to_owned(),
                    content: "{}".to_owned(),
                    tool_calls: None,
                    tool_call_id: Some("call_0".to_owned()),
                    tool_name: Some("search_kb".to_owned()),
                    content_blocks: None,
                }],
                ..web_request()
            },
        ] {
            let (port, bodies) = conversation_port(searched_conversation());
            let error = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL)
                .complete(request)
                .await
                .unwrap_err();
            assert!(
                matches!(error, LlmError::WebSearchUnsupported(_)),
                "{error:?}"
            );
            assert!(bodies.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_server_without_conversations_refuses_web_search() {
        // The default port method: an OpenAI-compatible server that is not Mistral cloud.
        let (port, _) = recording_port(text_response());
        let error = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL)
            .complete(web_request())
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::WebSearchUnsupported(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_web_search_stream_emits_the_answer_once() {
        let (port, _) = conversation_port(searched_conversation());
        let deltas = Mutex::new(Vec::new());
        let sink = |delta: &str| deltas.lock().unwrap().push(delta.to_owned());
        let response = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL)
            .stream(web_request(), &sink)
            .await
            .unwrap();
        assert_eq!(*deltas.lock().unwrap(), vec![response.content.clone()]);
    }

    /// Mistral's own documented response for a `web_search` conversation, verbatim
    /// (docs.mistral.ai, agent-tools/websearch, "output" tab) — the parser is anchored on it.
    #[tokio::test]
    async fn mistral_documented_web_search_response_parses() {
        let documented = json!({
          "conversation_id": "conv_06835b734f2776bb80008fa7a309bf5a",
          "outputs": [
            {
              "type": "tool.execution",
              "name": "web_search",
              "object": "entry",
              "created_at": "2025-05-27T12:59:33.171501Z",
              "completed_at": "2025-05-27T12:59:34.828228Z",
              "id": "tool_exec_06835b7352be74d38000b3523a0cce2e"
            },
            {
              "type": "message.output",
              "content": [
                {
                  "type": "text",
                  "text": "The last winner of the European Football Cup was Spain, who won the UEFA Euro 2024 by defeating England 2-1 in the final"
                },
                {
                  "type": "tool_reference",
                  "tool": "web_search",
                  "title": "UEFA Euro Winners List from 1960 to today - MARCA in English",
                  "url": "https://www.marca.com/en/football/uefa-euro/winners.html",
                  "source": "brave"
                },
                {
                  "type": "tool_reference",
                  "tool": "web_search",
                  "title": "UEFA Euro winners: Know the champions - full list",
                  "url": "https://www.olympics.com/en/news/uefa-european-championships-euro-winners-list-champions",
                  "source": "brave"
                },
                {
                  "type": "tool_reference",
                  "tool": "web_search",
                  "title": "Full list of UEFA European Championship winners",
                  "url": "https://www.givemesport.com/football-european-championship-winners/",
                  "source": "brave"
                },
                { "type": "text", "text": "." }
              ],
              "object": "entry",
              "created_at": "2025-05-27T12:59:35.457474Z",
              "completed_at": "2025-05-27T12:59:36.156233Z",
              "id": "msg_06835b7377517a3680009b05207112ce",
              "agent_id": "ag_06835b734cc47dec8000b5f8f860b672",
              "model": "mistral-medium-latest",
              "role": "assistant"
            }
          ],
          "usage": {
            "prompt_tokens": 188,
            "completion_tokens": 55,
            "total_tokens": 7355,
            "connector_tokens": 7112,
            "connectors": { "web_search": 1 }
          },
          "object": "conversation.response"
        });
        let (port, _) = conversation_port(documented);
        let response = OpenAiCompatibleAdapter::new(port, MISTRAL_DEFAULT_MODEL)
            .complete(web_request())
            .await
            .unwrap();

        assert_eq!(
            response.content,
            "The last winner of the European Football Cup was Spain, who won the UEFA Euro 2024 by defeating England 2-1 in the final."
        );
        assert_eq!(response.usage.prompt_tokens, 188 + 7112);
        assert_eq!(response.usage.completion_tokens, 55);
        let outcome = response.web_search.unwrap();
        assert_eq!(outcome.requests, 1);
        // The documented execution entry carries no arguments: no query to show.
        assert!(outcome.queries.is_empty());
        assert_eq!(outcome.sources.len(), 3);
        assert!(outcome.sources.iter().all(|source| source.cited));
        assert_eq!(
            outcome.sources[0].url,
            "https://www.marca.com/en/football/uefa-euro/winners.html"
        );
        assert_eq!(
            outcome.sources[0].title,
            "UEFA Euro Winners List from 1960 to today - MARCA in English"
        );
    }

    #[tokio::test]
    async fn a_non_2xx_error_holds_the_status_and_not_the_response_body() {
        use crate::http::{serve_once, ECHOED_KEY_BODY};

        // A server error or a redirect (never followed) is refused like a client error.
        for status in ["401 Unauthorized", "500 Internal Server Error", "302 Found"] {
            for call in ["send", "send_stream", "send_conversation"] {
                let (base_url, server) = serve_once(status, ECHOED_KEY_BODY);
                let port = HttpPort::new(base_url, Some("sk-fake-echoed".to_owned()));
                let result = match call {
                    "send" => port.send(json!({})).await,
                    "send_stream" => port.send_stream(json!({}), &|_| {}).await,
                    _ => port.send_conversation(json!({})).await,
                };
                server.join().expect("server");
                let expected = if call == "send_conversation" {
                    format!("provider error: mistral conversations returned {status}")
                } else {
                    format!("provider error: openai-compatible returned {status}")
                };
                assert_eq!(result.unwrap_err().to_string(), expected, "{call}");
            }
        }
    }

    #[tokio::test]
    async fn a_failed_transport_reports_a_fixed_message_without_the_url() {
        use crate::http::{assert_fixed_error, refused_base_url, serve_cut_short};

        let refused = HttpPort::new(refused_base_url(), Some("sk-test".to_owned()));
        let error = refused.send(json!({})).await.unwrap_err();
        assert_fixed_error(&error, "provider error: openai-compatible request failed: no complete response (network error or timeout)");
        let error = refused.send_stream(json!({}), &|_| {}).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: openai-compatible stream request failed: no complete response (network error or timeout)",
        );
        let error = refused.send_conversation(json!({})).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: mistral conversations request failed: no complete response (network error or timeout)",
        );

        let (base_url, server) = serve_cut_short(3);
        let cut = HttpPort::new(base_url, Some("sk-test".to_owned()));
        let error = cut.send(json!({})).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: openai-compatible response decode failed: no complete JSON response",
        );
        let error = cut.send_stream(json!({}), &|_| {}).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: openai-compatible stream read failed: no complete response (network error or timeout)",
        );
        let error = cut.send_conversation(json!({})).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: mistral conversations response decode failed: no complete JSON response",
        );
        server.join().expect("server");
    }

    #[tokio::test]
    async fn an_invalid_request_reports_a_fixed_message_without_the_url() {
        use crate::http::{assert_fixed_error, URL_MARKER};

        let port = HttpPort::new(URL_MARKER, Some("sk-test".to_owned()));
        let error = port.send(json!({})).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: openai-compatible request failed: invalid request (URL or header)",
        );
        let error = port.send_stream(json!({}), &|_| {}).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: openai-compatible stream request failed: invalid request (URL or header)",
        );
        let error = port.send_conversation(json!({})).await.unwrap_err();
        assert_fixed_error(
            &error,
            "provider error: mistral conversations request failed: invalid request (URL or header)",
        );
    }
}
