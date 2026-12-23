//! Public-API contract of the agent loop: the context budget, the plan-execute agent, the ReAct
//! loop and the middleware stack. Every model is a scripted fake; nothing here calls a provider.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ailu_agents_core::{
    agent_node_handler, map_node_handler, sync_tool, trim_seed, AgentMiddleware, AgentResult,
    ApprovalCondition, BudgetTrim, CompressMiddleware, ContextBudgetMiddleware, Flow,
    InMemoryToolRegistry, MemoryWrite, MiddlewareStack, PlanExecuteAgent, PlanStep, ReActAgent,
    ReflectionMiddleware, RunCtx, StructuredOutputMiddleware, ToolCallCtx, ToolControl,
    ToolDefinition, DEFAULT_MAX_ITERATIONS, REMEMBER_MEMORY_TOOL,
};
use ailu_graph_runtime::RESUME_KEY;
use ailu_llm_gateway::{
    LlmError, LlmGateway, LlmMessage, LlmProvider, LlmRequest, LlmResponse, LlmUsage,
    PromptCompressor,
};
use async_trait::async_trait;
use serde_json::{json, Value};

// ── fakes ────────────────────────────────────────────────────────────────────────────────────

/// Replays `responses` in order (the last one repeats) and keeps every request it receives.
struct Scripted {
    responses: Vec<LlmResponse>,
    seen: Mutex<Vec<LlmRequest>>,
}

impl Scripted {
    fn new(responses: Vec<LlmResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.seen.lock().expect("lock").clone()
    }
}

#[async_trait]
impl LlmGateway for Scripted {
    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
        let mut seen = self.seen.lock().expect("lock");
        let index = seen.len().min(self.responses.len() - 1);
        seen.push(request);
        Ok(self.responses[index].clone())
    }
}

fn reply(content: &str) -> LlmResponse {
    LlmResponse {
        web_search: None,
        content: content.to_owned(),
        tool_calls: None,
        stop_reason: Some("end_turn".to_owned()),
        usage: LlmUsage::default(),
        model: "scripted".to_owned(),
        provider: LlmProvider::Anthropic,
        content_blocks: None,
    }
}

fn tool(name: &str, schema: Option<Value>) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: format!("The {name} tool."),
        requires_approval: false,
        input_schema: schema,
        content_scoped: false,
        approval_conditions: Vec::new(),
    }
}

/// A registry holding `echo`, which counts its calls and records its inputs.
fn echo_registry(schema: Option<Value>) -> (Arc<InMemoryToolRegistry>, Arc<Mutex<Vec<Value>>>) {
    let inputs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&inputs);
    let mut registry = InMemoryToolRegistry::new();
    registry.register(
        tool("echo", schema),
        sync_tool(move |input| {
            record.lock().expect("lock").push(input.clone());
            Ok(input)
        }),
    );
    (Arc::new(registry), inputs)
}

async fn run(agent: &ReActAgent) -> AgentResult {
    agent
        .run(&json!({}), &BTreeMap::new(), &HashSet::new(), None)
        .await
        .expect("the scripted run succeeds")
}

fn empty_result(reasoning: &str) -> AgentResult {
    AgentResult {
        reasoning: reasoning.to_owned(),
        approval_requests: Vec::new(),
        requires_human_review: false,
        todos: None,
        usage: None,
        structured_output: None,
        memory_writes: None,
        web_search: None,
    }
}

fn bare_request(system: Option<&str>, messages: Vec<LlmMessage>) -> LlmRequest {
    LlmRequest {
        web_search: None,
        provider: LlmProvider::Anthropic,
        model: "m".to_owned(),
        messages,
        system: system.map(str::to_owned),
        tools: None,
        max_tokens: None,
        temperature: None,
        response_format: None,
        run_id: None,
    }
}

/// Run `body` with a `RunCtx` over empty state.
macro_rules! with_ctx {
    ($ctx:ident, $body:block) => {{
        let approved = HashSet::new();
        let channels = BTreeMap::new();
        let $ctx = RunCtx {
            iteration: 0,
            approved_tool_names: &approved,
            channels: &channels,
            run_id: None,
        };
        $body
    }};
}

// ── context budget ───────────────────────────────────────────────────────────────────────────

fn seed(input: &Value, channels: &Value) -> String {
    format!("Input: {input}\nState: {channels}")
}

fn len(text: &str) -> usize {
    text.chars().count()
}

#[test]
fn a_request_that_exactly_fits_the_budget_drops_its_context_without_a_cut_mark() {
    let core = seed(&json!("q"), &json!({ "input": "r" }));
    let text = format!("Skills block that is not needed\n\n{core}");
    assert_eq!(
        trim_seed(&text, len(&core), BudgetTrim::KeepRequest),
        Some(core)
    );
}

#[test]
fn a_state_entry_that_fills_the_budget_exactly_is_kept_whole() {
    let text = seed(&Value::Null, &json!({ "a": "11", "b": "22", "input": "i" }));
    let kept = "Input: null\nState: {\"a\":\"11\",\"input\":\"i\"}…";
    assert_eq!(
        trim_seed(&text, len(kept), BudgetTrim::KeepRequest).as_deref(),
        Some(kept)
    );
}

#[test]
fn a_cut_state_entry_must_show_part_of_its_value_or_go() {
    let text = seed(&Value::Null, &json!({ "a": "x".repeat(50), "input": "i" }));
    // Four characters of room is exactly the key `"a":`: nothing of the value would show.
    assert_eq!(
        trim_seed(&text, 39, BudgetTrim::KeepRequest).as_deref(),
        Some("Input: null\nState: {\"input\":\"i\"}…")
    );
    // One more character shows the opening quote of the value.
    assert_eq!(
        trim_seed(&text, 40, BudgetTrim::KeepRequest).as_deref(),
        Some("Input: null\nState: {\"a\":\"…,\"input\":\"i\"}…")
    );
}

/// ADR 0053 D1: an agent does not read its continuation yet, and its seed copies every channel.
#[tokio::test]
async fn a_continuation_is_no_part_of_the_seed() {
    let gateway = Scripted::new(vec![reply("FINAL: done")]);
    let agent = Arc::new(ReActAgent::new("worker", "an agent", gateway.clone()));
    let out = || "report".to_owned();
    let single = agent_node_handler(agent.clone(), out(), true, None);
    let mapped = map_node_handler(agent, "work".into(), "items".into(), out(), true, None);
    for handler in [single, mapped] {
        let state = json!({
            "runId": "run", "graphId": "g", "currentNodeId": "work", "status": "running",
            "channels": { "items": ["x"], RESUME_KEY: "kept-loop" },
            "version": 1, "createdAt": "0", "updatedAt": "0"
        });
        handler(serde_json::from_value(state).unwrap()).await;
    }
    let requests = gateway.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let sent = json!(request).to_string();
        assert!(sent.contains("items"), "{sent}");
        assert!(
            !sent.contains(RESUME_KEY) && !sent.contains("kept-loop"),
            "{sent}"
        );
    }
}

#[tokio::test]
async fn the_budget_trims_the_seed_and_leaves_later_messages_alone() {
    let later = "t".repeat(40);
    let mut conversation = vec![
        LlmMessage::text("user", "0123456789ABCDEF"),
        LlmMessage::text("assistant", later.clone()),
    ];
    with_ctx!(ctx, {
        let flow = ContextBudgetMiddleware::new(10)
            .before_run(&mut conversation, &ctx)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);
    });
    assert_eq!(conversation[0].content, "0123456789…");
    assert_eq!(conversation[1].content, later);
}

// ── plan-execute ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_planner_call_asks_for_the_objective_from_the_planner_model() {
    let gateway = Scripted::new(vec![reply("one step")]);
    let agent = PlanExecuteAgent::new(gateway.clone());
    agent.plan("ship v2").await.unwrap();

    let requests = gateway.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "planner");
    assert_eq!(
        requests[0].messages,
        vec![LlmMessage::text("user", "Plan objective: ship v2")]
    );
    assert!(requests[0].system.is_none() && requests[0].tools.is_none());
}

#[tokio::test]
async fn a_chosen_provider_and_model_reach_the_planner_call() {
    let gateway = Scripted::new(vec![reply("one step")]);
    PlanExecuteAgent::new(gateway.clone())
        .with_provider(LlmProvider::Mistral)
        .with_model("planner-large")
        .plan("ship v2")
        .await
        .unwrap();

    let requests = gateway.requests();
    assert_eq!(requests[0].provider, LlmProvider::Mistral);
    assert_eq!(requests[0].model, "planner-large");
}

#[tokio::test]
async fn a_failing_step_ends_the_run_and_later_steps_never_start() {
    let agent = PlanExecuteAgent::new(Scripted::new(vec![reply("first\nsecond\nthird")]));
    let started: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&started);
    let outcome = agent
        .run("objective", move |step: &PlanStep| {
            log.lock().expect("lock").push(step.id.clone());
            let result = if step.id == "step-2" {
                Err(LlmError::Provider("step failed".to_owned()))
            } else {
                Ok(format!("done {}", step.text))
            };
            std::future::ready(result)
        })
        .await;

    assert!(matches!(outcome, Err(LlmError::Provider(message)) if message == "step failed"));
    assert_eq!(
        *started.lock().expect("lock"),
        vec!["step-1".to_owned(), "step-2".to_owned()]
    );
}

// ── ReAct loop ───────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_loop_that_keeps_calling_tools_stops_at_the_default_budget() {
    assert_eq!(DEFAULT_MAX_ITERATIONS, 6);
    let gateway = Scripted::new(vec![reply("ACTION: echo {}")]);
    let (registry, inputs) = echo_registry(None);
    // `echo` is called on every turn, so only the iteration budget ends the run.
    run(&ReActAgent::new("a", "loops", gateway.clone()).with_tools(registry)).await;
    assert_eq!(gateway.requests().len(), 6);
    assert_eq!(inputs.lock().expect("lock").len(), 6);
}

#[tokio::test]
async fn the_configured_iteration_budget_bounds_the_model_calls() {
    let gateway = Scripted::new(vec![reply("ACTION: echo {}")]);
    let (registry, inputs) = echo_registry(None);
    let agent = ReActAgent::new("a", "loops", gateway.clone())
        .with_tools(registry)
        .with_max_iterations(2);
    run(&agent).await;
    assert_eq!(gateway.requests().len(), 2);
    assert_eq!(inputs.lock().expect("lock").len(), 2);
}

#[tokio::test]
async fn cache_tokens_are_summed_across_the_loop() {
    let usage = |read, write| LlmUsage {
        prompt_tokens: 10,
        completion_tokens: 1,
        cache_read_tokens: Some(read),
        cache_write_tokens: Some(write),
    };
    let with_usage = |content, usage| LlmResponse {
        usage,
        ..reply(content)
    };
    let gateway = Scripted::new(vec![
        with_usage("ACTION: echo {}", usage(5, 2)),
        with_usage("FINAL: done", usage(7, 3)),
    ]);
    let (registry, _) = echo_registry(None);
    let result = run(&ReActAgent::new("a", "t", gateway).with_tools(registry)).await;
    assert_eq!(
        result.usage,
        Some(LlmUsage {
            prompt_tokens: 20,
            completion_tokens: 2,
            cache_read_tokens: Some(12),
            cache_write_tokens: Some(5),
        })
    );
}

/// Refuses every tool call, the way the fs policy does.
struct Deny;

#[async_trait]
impl AgentMiddleware for Deny {
    async fn before_tool(
        &self,
        _call: &ToolCallCtx<'_>,
        _ctx: &RunCtx<'_>,
    ) -> Result<ToolControl, LlmError> {
        Ok(ToolControl::Deny {
            reason: "policy says no".to_owned(),
        })
    }
}

#[tokio::test]
async fn a_denied_call_never_runs_and_the_model_reads_the_denial() {
    let gateway = Scripted::new(vec![reply("ACTION: echo {}"), reply("FINAL: adapted")]);
    let (registry, inputs) = echo_registry(None);
    let mut stack = MiddlewareStack::new();
    stack.push_governed(Arc::new(Deny));
    let agent = ReActAgent::new("a", "t", gateway.clone())
        .with_tools(registry)
        .with_middleware(stack);
    let result = run(&agent).await;

    assert!(inputs.lock().expect("lock").is_empty());
    assert!(result
        .reasoning
        .contains("observation:tool_error:denied:policy says no"));
    let second = &gateway.requests()[1];
    assert_eq!(
        second.messages.last().expect("a message").content,
        "observation:tool_error:denied:policy says no"
    );
}

#[tokio::test]
async fn only_tools_with_a_schema_are_advertised_to_the_model() {
    let (schemaless, _) = echo_registry(None);
    let gateway = Scripted::new(vec![reply("FINAL: done")]);
    run(&ReActAgent::new("a", "t", gateway.clone()).with_tools(schemaless)).await;
    assert!(gateway.requests()[0].tools.is_none());

    let (schemed, _) = echo_registry(Some(json!({ "type": "object" })));
    let gateway = Scripted::new(vec![reply("FINAL: done")]);
    run(&ReActAgent::new("a", "t", gateway.clone()).with_tools(schemed)).await;
    let tools = gateway.requests()[0].tools.clone().expect("advertised");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].description.as_deref(), Some("The echo tool."));
}

/// Stops the run before the first model call.
struct StopBeforeRun(&'static str);

#[async_trait]
impl AgentMiddleware for StopBeforeRun {
    async fn before_run(
        &self,
        _conversation: &mut Vec<LlmMessage>,
        _ctx: &RunCtx<'_>,
    ) -> Result<Flow, LlmError> {
        Ok(Flow::Stop {
            reason: self.0.to_owned(),
        })
    }
}

#[tokio::test]
async fn a_middleware_that_stops_before_the_run_ends_it_without_a_model_call() {
    let gateway = Scripted::new(vec![reply("FINAL: never reached")]);
    let mut stack = MiddlewareStack::new();
    stack.push_efficiency(Arc::new(StopBeforeRun("over budget")));
    let result = run(&ReActAgent::new("a", "t", gateway.clone()).with_middleware(stack)).await;

    assert!(gateway.requests().is_empty());
    assert_eq!(result.reasoning, "stopped:over budget");
    assert_eq!(result.usage, Some(LlmUsage::default()));
    assert!(!result.requires_human_review);
}

#[tokio::test]
async fn a_remembered_text_becomes_a_durable_write_intent() {
    let mut registry = InMemoryToolRegistry::new();
    registry.register(
        tool(REMEMBER_MEMORY_TOOL, None),
        sync_tool(|_input| Ok(json!({ "key": "k-1" }))),
    );
    let gateway = Scripted::new(vec![
        reply(&format!(
            "ACTION: {REMEMBER_MEMORY_TOOL} {{\"text\":\"likes tea\"}}"
        )),
        reply("FINAL: noted"),
    ]);
    let result = run(&ReActAgent::new("a", "t", gateway).with_tools(Arc::new(registry))).await;
    assert_eq!(
        result.memory_writes,
        Some(vec![MemoryWrite {
            op: "remember".to_owned(),
            key: "k-1".to_owned(),
            text: "likes tea".to_owned(),
        }])
    );
}

#[tokio::test]
async fn whitespace_around_an_action_is_not_part_of_the_tool_name_or_payload() {
    // Two spaces after `ACTION:`, then a form feed before the payload: `\s` in the TS protocol.
    let gateway = Scripted::new(vec![
        reply("ACTION:  echo \u{000C}{\"x\":1}"),
        reply("FINAL: ok"),
    ]);
    let (registry, inputs) = echo_registry(None);
    run(&ReActAgent::new("a", "t", gateway).with_tools(registry)).await;
    assert_eq!(*inputs.lock().expect("lock"), vec![json!({ "x": 1 })]);
}

// ── middleware stack ─────────────────────────────────────────────────────────────────────────

#[test]
fn a_stack_is_empty_only_when_both_layers_are() {
    let mut stack = MiddlewareStack::new();
    assert!(stack.is_empty());
    stack.push_efficiency(Arc::new(Deny));
    assert!(!stack.is_empty());

    let mut governed = MiddlewareStack::new();
    governed.push_governed(Arc::new(Deny));
    assert!(!governed.is_empty());
}

async fn gate_refund(conditions: &[ApprovalCondition]) -> ToolControl {
    let input = json!({ "amount": 600 });
    let call = ToolCallCtx {
        name: "refund",
        input: &input,
        requires_approval: true,
        content_scoped: false,
        approval_conditions: conditions,
    };
    with_ctx!(ctx, {
        MiddlewareStack::new()
            .before_tool(&call, &ctx)
            .await
            .unwrap()
    })
}

#[tokio::test]
async fn the_gate_reason_names_the_condition_that_crossed() {
    let ToolControl::Gate(conditioned) =
        gate_refund(&[ApprovalCondition::above("amount", 500.0)]).await
    else {
        panic!("a crossed condition gates the call");
    };
    assert_eq!(
        conditioned.reason,
        "Tool 'refund' requires human approval before execution: amount 600 > 500."
    );
    let ToolControl::Gate(plain) = gate_refund(&[]).await else {
        panic!("a gated tool without conditions gates by name");
    };
    assert_eq!(
        plain.reason,
        "Tool 'refund' requires human approval before execution."
    );
}

/// Appends its tag to every observation, to the reasoning, and counts the hooks it sees.
struct Tag {
    tag: &'static str,
    hooks: Arc<AtomicUsize>,
    stop: Option<&'static str>,
}

impl Tag {
    fn new(tag: &'static str) -> Self {
        Self {
            tag,
            hooks: Arc::new(AtomicUsize::new(0)),
            stop: None,
        }
    }

    fn stopping(tag: &'static str, reason: &'static str) -> Self {
        Self {
            stop: Some(reason),
            ..Self::new(tag)
        }
    }
}

#[async_trait]
impl AgentMiddleware for Tag {
    async fn before_run(
        &self,
        _conversation: &mut Vec<LlmMessage>,
        _ctx: &RunCtx<'_>,
    ) -> Result<Flow, LlmError> {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        Ok(self.stop.map_or(Flow::Continue, |reason| Flow::Stop {
            reason: reason.to_owned(),
        }))
    }

    async fn after_tool(
        &self,
        _name: &str,
        _input: &Value,
        output: Value,
        _ctx: &RunCtx<'_>,
    ) -> Result<Value, LlmError> {
        Ok(json!(format!(
            "{}{}",
            output.as_str().unwrap_or(""),
            self.tag
        )))
    }

    fn on_iteration(&self, _index: usize, _content: &str, _ctx: &RunCtx<'_>) -> Flow {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        self.stop.map_or(Flow::Continue, |reason| Flow::Stop {
            reason: reason.to_owned(),
        })
    }

    async fn after_run(&self, result: &mut AgentResult, _ctx: &RunCtx<'_>) -> Result<(), LlmError> {
        result.reasoning.push_str(self.tag);
        Ok(())
    }
}

fn governed_then_efficiency() -> MiddlewareStack {
    let mut stack = MiddlewareStack::new();
    stack.push_governed(Arc::new(Tag::new("G")));
    stack.push_efficiency(Arc::new(Tag::new("E")));
    stack
}

#[tokio::test]
async fn tool_and_run_results_come_back_through_the_stack_in_reverse() {
    let stack = governed_then_efficiency();
    with_ctx!(ctx, {
        let output = stack
            .after_tool("echo", &json!({}), json!("out:"), &ctx)
            .await
            .unwrap();
        assert_eq!(output, json!("out:EG"));

        let mut result = empty_result("run:");
        stack.after_run(&mut result, &ctx).await.unwrap();
        assert_eq!(result.reasoning, "run:EG");
    });
}

#[tokio::test]
async fn the_first_stop_of_the_stack_wins_and_ends_the_hook_chain() {
    let first = Tag::new("1");
    let second = Tag::stopping("2", "second says stop");
    let third = Tag::stopping("3", "third says stop");
    let hooks = [&first, &second, &third].map(|tag| Arc::clone(&tag.hooks));
    let mut stack = MiddlewareStack::new();
    stack.push_governed(Arc::new(first));
    stack.push_efficiency(Arc::new(second));
    stack.push_efficiency(Arc::new(third));

    with_ctx!(ctx, {
        let mut conversation = vec![LlmMessage::text("user", "seed")];
        assert_eq!(
            stack.before_run(&mut conversation, &ctx).await.unwrap(),
            Flow::Stop {
                reason: "second says stop".to_owned()
            }
        );
        // The third middleware never sees the run it can no longer change.
        assert_eq!(hooks[2].load(Ordering::SeqCst), 0);

        assert_eq!(
            stack.on_iteration(0, "thought", &ctx),
            Flow::Stop {
                reason: "second says stop".to_owned()
            }
        );
    });
}

#[tokio::test]
async fn compression_touches_user_messages_and_no_other_role() {
    struct Shout;
    #[async_trait]
    impl PromptCompressor for Shout {
        async fn compress(&self, text: String) -> String {
            text.to_uppercase()
        }
    }
    let request = bare_request(
        None,
        vec![
            LlmMessage::text("user", "ask"),
            LlmMessage::text("system", "rules"),
            LlmMessage::text("tool", "result"),
        ],
    );
    let out = with_ctx!(ctx, {
        CompressMiddleware::new(Arc::new(Shout))
            .before_model(request, &ctx)
            .await
            .unwrap()
    });
    let contents: Vec<&str> = out.messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(contents, ["ASK", "rules", "result"]);
}

#[tokio::test]
async fn reflection_lists_every_issue_it_found() {
    let gateway: Arc<dyn LlmGateway> = Scripted::new(vec![reply(
        r#"{"ok": false, "score": 0.3, "issues": ["weak intro", "no sources"]}"#,
    )]);
    let reflection = ReflectionMiddleware::new(gateway, LlmProvider::Anthropic, "critic", 0.8);
    let mut result = empty_result("draft");
    with_ctx!(ctx, {
        reflection.after_run(&mut result, &ctx).await.unwrap()
    });
    assert_eq!(
        result.reasoning,
        "draft\nreflection:needs_review:weak intro; no sources"
    );
}

#[tokio::test]
async fn an_empty_system_prompt_is_replaced_by_the_schema_reminder_alone() {
    let gateway: Arc<dyn LlmGateway> = Scripted::new(vec![reply("{}")]);
    let middleware = StructuredOutputMiddleware::new(
        gateway,
        "verdict",
        json!({ "type": "object" }),
        true,
        false,
        0,
    );
    let reminder = "You must respond with a single JSON value matching the 'verdict' schema. \
                    No prose, no code fences.";
    with_ctx!(ctx, {
        let empty = middleware
            .before_model(bare_request(Some(""), Vec::new()), &ctx)
            .await
            .unwrap();
        assert_eq!(empty.system.as_deref(), Some(reminder));

        let given = middleware
            .before_model(bare_request(Some("Be brief."), Vec::new()), &ctx)
            .await
            .unwrap();
        assert_eq!(given.system, Some(format!("Be brief.\n\n{reminder}")));
    });
}
