import { describe, expect, it, vi } from "vitest";
import { DefaultLLMGateway, InMemoryPromptRegistry } from "../../llm-gateway/src/index.js";
import type {
  LLMProvider,
  LLMProviderAdapter,
  LLMRequest,
  LLMResponse,
  LLMStreamChunk
} from "../../llm-gateway/src/index.js";
import { InMemoryCallbackManager } from "../../callbacks/src/index.js";
import { InMemoryStore } from "../../memory-store/src/in-memory-store.js";

import { ReActAgent } from "./react-agent.js";
import { InMemoryToolRegistry, type ToolDefinition, type ToolId } from "./tools.js";
import type { WorkingMemory } from "./working-memory.js";

/** Adapter that records every request and replays a scripted list of contents. */
class RecordingAdapter implements LLMProviderAdapter {
  public readonly provider: LLMProvider = "anthropic";
  public readonly requests: LLMRequest[] = [];
  private index = 0;

  public constructor(private readonly contents: string[]) {}

  public async complete(req: LLMRequest): Promise<LLMResponse> {
    this.requests.push(req);
    const content = this.contents[Math.min(this.index, this.contents.length - 1)] ?? "FINAL: done";
    this.index += 1;
    return {
      content,
      usage: { promptTokens: 1, completionTokens: 1 },
      model: req.model,
      provider: this.provider
    };
  }

  public async *stream(): AsyncIterable<LLMStreamChunk> {
    yield { delta: "", done: true };
  }
}

/** Adapter that replays scripted full responses — used to drive native tool_use turns. */
class ScriptedAdapter implements LLMProviderAdapter {
  public readonly provider: LLMProvider = "anthropic";
  public readonly requests: LLMRequest[] = [];
  private index = 0;

  public constructor(private readonly responses: LLMResponse[]) {}

  public async complete(req: LLMRequest): Promise<LLMResponse> {
    this.requests.push(req);
    const response = this.responses[Math.min(this.index, this.responses.length - 1)];
    this.index += 1;
    return (
      response ?? {
        content: "FINAL: done",
        usage: { promptTokens: 1, completionTokens: 1 },
        model: req.model,
        provider: this.provider
      }
    );
  }

  public async *stream(): AsyncIterable<LLMStreamChunk> {
    yield { delta: "", done: true };
  }
}

const passthrough = { parse: (input: unknown) => input };

const gatewayWith = (adapter: RecordingAdapter): DefaultLLMGateway => {
  const gateway = new DefaultLLMGateway();
  gateway.registerAdapter(adapter);
  return gateway;
};

const runContext = () => {
  const memory = new InMemoryStore();
  const workingMemory: WorkingMemory = { shortTerm: [], longTerm: memory };
  return { memory, workingMemory };
};

describe("ReActAgent", () => {
  it("stops the loop when a final answer appears", async () => {
    const adapter = new RecordingAdapter(["FINAL: done"]);
    const agent = new ReActAgent<string>({
      id: "react-1" as ToolId as never,
      name: "react",
      description: "react",
      llm: gatewayWith(adapter),
      tools: new InMemoryToolRegistry(),
      maxIterations: 3
    });

    const result = await agent.run("goal", {} as never, runContext());

    expect(result.reasoning).toContain("FINAL");
    expect(result.requiresHumanReview).toBe(false);
    expect(adapter.requests[0]?.provider).toBe("anthropic");
  });

  it("resolves the system prompt from the registry and emits tool defs to the gateway", async () => {
    const prompts = new InMemoryPromptRegistry();
    prompts.register({ id: "react.system", version: "1.0.0", system: "You are a ReAct agent." });

    const tools = new InMemoryToolRegistry();
    const search: ToolDefinition<unknown, unknown> = {
      id: "search" as ToolId,
      name: "search",
      description: "Search the corpus",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: [],
      jsonSchema: { type: "object", properties: { query: { type: "string" } } }
    };
    tools.register(search, async () => ({}));

    const adapter = new RecordingAdapter(["FINAL: done"]);
    const agent = new ReActAgent<string>({
      id: "react-2" as ToolId as never,
      name: "react",
      description: "react",
      llm: gatewayWith(adapter),
      tools,
      promptRegistry: prompts,
      promptId: "react.system",
      maxIterations: 2
    });

    await agent.run("goal", {} as never, runContext());

    const req = adapter.requests[0]!;
    expect(req.system).toBe("You are a ReAct agent.");
    expect(req.tools).toEqual([
      {
        name: "search",
        description: "Search the corpus",
        inputSchema: { type: "object", properties: { query: { type: "string" } } }
      }
    ]);
  });

  it("gates an approval-required tool instead of executing it", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const tools = new InMemoryToolRegistry();
    const danger: ToolDefinition<unknown, unknown> = {
      id: "delete-prod" as ToolId,
      name: "delete-prod",
      description: "Deletes production data",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: ["admin"],
      requiresApproval: true
    };
    tools.register(danger, handler);

    const adapter = new RecordingAdapter(['ACTION: delete-prod {"table": "users"}']);
    const agent = new ReActAgent<string>({
      id: "react-3" as ToolId as never,
      name: "react",
      description: "react",
      llm: gatewayWith(adapter),
      tools,
      maxIterations: 3
    });

    const result = await agent.run("goal", {} as never, runContext());

    expect(handler).not.toHaveBeenCalled();
    expect(result.requiresHumanReview).toBe(true);
    // ADR 0051 D1 (R5): the request carries the call's arguments, so the signer sees the call.
    // No `callInput` / `callKey` here: only the Rust engine computes the canonical form.
    expect(result.approvalRequests).toEqual([
      {
        subject: { description: "tool:delete-prod" },
        reason: "Tool 'delete-prod' requires human approval before execution.",
        input: { table: "users" }
      }
    ]);
  });

  it("never lets a name grant unlock a tool with conditions — the Rust engine decides those per call", async () => {
    // ADR 0046: a conditioned tool's grant is one call, which this TypeScript agent cannot pin;
    // fail-closed, it stays gated even when its name was granted.
    const handler = vi.fn(async () => ({ ok: true }));
    const tools = new InMemoryToolRegistry();
    const refund: ToolDefinition<unknown, unknown> = {
      id: "refund" as ToolId,
      name: "refund",
      description: "Refunds an order",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: ["payments"],
      requiresApproval: true,
      approvalWhen: [{ argument: "amount", above: 500 }]
    };
    tools.register(refund, handler);

    const agent = new ReActAgent<string>({
      id: "react-conditioned" as ToolId as never,
      name: "react",
      description: "react",
      llm: gatewayWith(new RecordingAdapter(['ACTION: refund {"amount": 20}'])),
      tools,
      maxIterations: 2,
      approvedToolNames: ["refund"]
    });

    const result = await agent.run("goal", {} as never, runContext());

    expect(handler).not.toHaveBeenCalled();
    expect(result.requiresHumanReview).toBe(true);
  });

  it("never lets a name grant unlock a gated tool of a per-call agent (ADR 0051 D4)", async () => {
    // `approvalScope: "call"`: the grant is one call, which this TypeScript agent cannot pin; it
    // stays gated even when its name was granted, as a conditioned tool does.
    const handler = vi.fn(async () => ({ ok: true }));
    const tools = new InMemoryToolRegistry();
    const refund: ToolDefinition<unknown, unknown> = {
      id: "refund" as ToolId,
      name: "refund",
      description: "Refunds an order",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: ["payments"],
      requiresApproval: true
    };
    tools.register(refund, handler);

    const agentWith = (approvalScope: "tool" | "call") =>
      new ReActAgent<string>({
        id: "react-per-call" as ToolId as never,
        name: "react",
        description: "react",
        llm: gatewayWith(new RecordingAdapter(['ACTION: refund {"amount": 20}', "FINAL: done"])),
        tools,
        maxIterations: 2,
        approvedToolNames: ["refund"],
        approvalScope
      });

    const perCall = await agentWith("call").run("goal", {} as never, runContext());
    expect(handler).not.toHaveBeenCalled();
    expect(perCall.requiresHumanReview).toBe(true);

    const perTool = await agentWith("tool").run("goal", {} as never, runContext());
    expect(handler).toHaveBeenCalledTimes(1);
    expect(perTool.requiresHumanReview).toBe(false);
  });

  it("executes a tool from native tool_use blocks, then finalizes", async () => {
    const handler = vi.fn(async () => ({ temperature: 21 }));
    const tools = new InMemoryToolRegistry();
    const weather: ToolDefinition<unknown, unknown> = {
      id: "weather" as ToolId,
      name: "weather",
      description: "Current weather",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: [],
      jsonSchema: { type: "object" }
    };
    tools.register(weather, handler);

    const adapter = new ScriptedAdapter([
      {
        content: "",
        toolCalls: [{ id: "tu1", name: "weather", input: { city: "Paris" } }],
        stopReason: "tool_use",
        usage: { promptTokens: 1, completionTokens: 1 },
        model: "m",
        provider: "anthropic"
      },
      { content: "FINAL: 21C", usage: { promptTokens: 1, completionTokens: 1 }, model: "m", provider: "anthropic" }
    ]);
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(adapter);

    const agent = new ReActAgent<string>({
      id: "react-tool" as ToolId as never,
      name: "react",
      description: "react",
      llm: gateway,
      tools,
      maxIterations: 4
    });

    const result = await agent.run("goal", {} as never, runContext());

    expect(handler).toHaveBeenCalledTimes(1);
    expect(result.reasoning).toContain('observation:{"temperature":21}');
    expect(result.requiresHumanReview).toBe(false);

    // The follow-up turn carries a real multi-turn conversation: the assistant's
    // tool_use turn, then the tool_result fed back to the model (not a text trace).
    const followUp = adapter.requests[1];
    expect(followUp).toBeDefined();
    const assistantTurn = followUp?.messages.find((m) => m.role === "assistant");
    const toolResultTurn = followUp?.messages.find(
      (m) => Array.isArray(m.content) && m.content.some((b) => b.type === "tool_result")
    );
    expect(Array.isArray(assistantTurn?.content)).toBe(true);
    expect(
      Array.isArray(assistantTurn?.content) && assistantTurn.content.some((b) => b.type === "tool_use")
    ).toBe(true);
    expect(toolResultTurn).toBeDefined();
    const resultBlock =
      Array.isArray(toolResultTurn?.content) &&
      toolResultTurn.content.find((b) => b.type === "tool_result");
    expect(resultBlock && resultBlock.type === "tool_result" && resultBlock.content).toContain("21");
  });

  it("gates an approval-required tool surfaced via native tool_use", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const tools = new InMemoryToolRegistry();
    const deploy: ToolDefinition<unknown, unknown> = {
      id: "deploy" as ToolId,
      name: "deploy",
      description: "Deploys to production",
      inputSchema: passthrough,
      outputSchema: passthrough,
      permissions: ["admin"],
      requiresApproval: true
    };
    tools.register(deploy, handler);

    const adapter = new ScriptedAdapter([
      {
        content: "",
        toolCalls: [{ id: "tu1", name: "deploy", input: {} }],
        stopReason: "tool_use",
        usage: { promptTokens: 1, completionTokens: 1 },
        model: "m",
        provider: "anthropic"
      }
    ]);
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(adapter);

    const agent = new ReActAgent<string>({
      id: "react-gate" as ToolId as never,
      name: "react",
      description: "react",
      llm: gateway,
      tools,
      maxIterations: 3
    });

    const result = await agent.run("goal", {} as never, runContext());

    expect(handler).not.toHaveBeenCalled();
    expect(result.requiresHumanReview).toBe(true);
    expect(result.approvalRequests[0]?.reason).toContain("deploy");
  });
});

/**
 * Replays scripted replies and keeps a snapshot of every request: the agent grows its
 * conversation in place, so a stored reference would show the final state, not what was sent.
 */
class SnapshotAdapter implements LLMProviderAdapter {
  public readonly requests: LLMRequest[] = [];
  private index = 0;

  public constructor(
    private readonly replies: Array<string | Partial<LLMResponse>>,
    public readonly provider: LLMProvider = "anthropic"
  ) {}

  public async complete(req: LLMRequest): Promise<LLMResponse> {
    this.requests.push(structuredClone(req));
    const reply = this.replies[Math.min(this.index, this.replies.length - 1)] ?? "FINAL: done";
    this.index += 1;
    return {
      content: "",
      usage: { promptTokens: 1, completionTokens: 1 },
      model: req.model,
      provider: this.provider,
      ...(typeof reply === "string" ? { content: reply } : reply)
    };
  }

  public async *stream(): AsyncIterable<LLMStreamChunk> {
    yield { delta: "", done: true };
  }
}

const toolOf = (
  name: string,
  extra: Partial<ToolDefinition<unknown, unknown>> = {}
): ToolDefinition<unknown, unknown> => ({
  id: name as ToolId,
  name,
  description: `${name} tool`,
  inputSchema: passthrough,
  outputSchema: passthrough,
  permissions: [],
  jsonSchema: { type: "object" },
  ...extra
});

const registryOf = (
  ...tools: Array<[ToolDefinition<unknown, unknown>, (input: unknown) => Promise<unknown>]>
): InMemoryToolRegistry => {
  const registry = new InMemoryToolRegistry();
  for (const [definition, handler] of tools) {
    registry.register(definition, handler);
  }
  return registry;
};

const agentOver = (
  adapter: SnapshotAdapter,
  options: Partial<ConstructorParameters<typeof ReActAgent<string>>[0]> = {}
): ReActAgent<string> => {
  const llm = new DefaultLLMGateway();
  llm.registerAdapter(adapter);
  return new ReActAgent<string>({
    id: "react-loop" as ToolId as never,
    name: "react",
    description: "react",
    llm,
    ...options
  });
};

const stateWith = (channels: Record<string, unknown> = {}) =>
  ({ runId: "run-1", currentNodeId: "node-1", channels }) as never;

const toolUse = (id: string, name: string, input: unknown = {}): Partial<LLMResponse> => ({
  toolCalls: [{ id, name, input }],
  stopReason: "tool_use"
});

describe("ReActAgent loop contract", () => {
  it("defaults to six iterations on anthropic with claude-opus-4-8", async () => {
    const adapter = new SnapshotAdapter(["ACTION: echo {}"]);
    const agent = agentOver(adapter, { tools: registryOf([toolOf("echo"), async () => ({ ok: true })]) });

    await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests).toHaveLength(6);
    expect(adapter.requests.every((r) => r.provider === "anthropic" && r.model === "claude-opus-4-8")).toBe(
      true
    );
  });

  it("asks the model exactly maxIterations times when it never finishes", async () => {
    const adapter = new SnapshotAdapter(["ACTION: echo {}"]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("echo"), async () => ({ ok: true })]),
      maxIterations: 3
    });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests).toHaveLength(3);
    expect(result.reasoning.split("\n").filter((line) => line.startsWith("thought:"))).toHaveLength(3);
  });

  it("sends the configured provider and model", async () => {
    const adapter = new SnapshotAdapter(["FINAL: ok"], "openai");
    const agent = agentOver(adapter, { provider: "openai", model: "gpt-test" });

    await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests[0]).toMatchObject({ provider: "openai", model: "gpt-test" });
  });

  it("opens the conversation with the input and the channels", async () => {
    const adapter = new SnapshotAdapter(["FINAL: ok"]);

    await agentOver(adapter).run("goal", stateWith({ topic: "x" }), runContext());

    expect(adapter.requests[0]?.messages).toEqual([
      { role: "user", content: 'Input: "goal"\nState: {"topic":"x"}' }
    ]);
  });

  it("trims the model reply before reading the protocol and recording the thought", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const adapter = new SnapshotAdapter(['  \n ACTION: echo {"a":1}  \n', "  FINAL: x \n"]);
    const agent = agentOver(adapter, { tools: registryOf([toolOf("echo"), handler]) });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(handler).toHaveBeenCalledWith({ a: 1 });
    expect(result.reasoning).toBe(
      'thought:ACTION: echo {"a":1}\nobservation:{"ok":true}\nthought:FINAL: x\nfinal:x'
    );
  });

  it("treats an ACTION that is not at the start of the reply as a final answer", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const adapter = new SnapshotAdapter(["I would use ACTION: echo {}"]);
    const agent = agentOver(adapter, { tools: registryOf([toolOf("echo"), handler]) });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(handler).not.toHaveBeenCalled();
    expect(adapter.requests).toHaveLength(1);
    expect(result.reasoning).toBe(
      "thought:I would use ACTION: echo {}\nfinal:I would use ACTION: echo {}"
    );
  });

  it("calls an ACTION tool with an empty object when no payload follows the name", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const adapter = new SnapshotAdapter(["ACTION: echo", "FINAL: x"]);
    const agent = agentOver(adapter, { tools: registryOf([toolOf("echo"), handler]) });

    await agent.run("goal", stateWith(), runContext());

    expect(handler).toHaveBeenCalledWith({});
  });

  it("feeds an ACTION observation back as the next user turn", async () => {
    const adapter = new SnapshotAdapter(['ACTION: echo {"a":1}', "FINAL: x"]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("echo"), async () => ({ ok: true })])
    });

    await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests[1]?.messages).toEqual([
      { role: "user", content: 'Input: "goal"\nState: {}' },
      { role: "assistant", content: 'ACTION: echo {"a":1}' },
      { role: "user", content: 'observation:{"ok":true}' }
    ]);
  });

  it.each([
    ["FINAL: done", "done"],
    ["Because of X. FINAL:   42  ", "42"],
    ["no marker here", "no marker here"]
  ])("answers %j with the final text %j in one request", async (reply, answer) => {
    const adapter = new SnapshotAdapter([reply]);

    const result = await agentOver(adapter).run("goal", stateWith(), runContext());

    expect(adapter.requests).toHaveLength(1);
    expect(result.reasoning).toBe(`thought:${reply.trim()}\nfinal:${answer}`);
  });

  it("replays a native tool turn as tool_use then tool_result blocks, without an empty text block", async () => {
    const adapter = new SnapshotAdapter([
      { ...toolUse("tu1", "echo", { a: 1 }), content: "" },
      "FINAL: x"
    ]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("echo"), async () => ({ ok: true })])
    });

    await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests[1]?.messages.slice(1)).toEqual([
      { role: "assistant", content: [{ type: "tool_use", id: "tu1", name: "echo", input: { a: 1 } }] },
      {
        role: "user",
        content: [{ type: "tool_result", toolUseId: "tu1", content: '{"ok":true}', isError: false }]
      }
    ]);
  });

  it("keeps the text the model wrote before its native tool calls and answers every call in order", async () => {
    const adapter = new SnapshotAdapter([
      {
        content: "  Let me check.  ",
        toolCalls: [
          { id: "tu1", name: "first", input: {} },
          { id: "tu2", name: "second", input: {} }
        ],
        stopReason: "tool_use"
      },
      "FINAL: x"
    ]);
    const agent = agentOver(adapter, {
      tools: registryOf(
        [toolOf("first"), async () => "one"],
        [toolOf("second"), async () => "two"]
      )
    });

    await agent.run("goal", stateWith(), runContext());

    const [assistant, results] = adapter.requests[1]?.messages.slice(1) ?? [];
    expect(assistant?.content).toEqual([
      { type: "text", text: "Let me check." },
      { type: "tool_use", id: "tu1", name: "first", input: {} },
      { type: "tool_use", id: "tu2", name: "second", input: {} }
    ]);
    expect(results?.content).toEqual([
      { type: "tool_result", toolUseId: "tu1", content: '"one"', isError: false },
      { type: "tool_result", toolUseId: "tu2", content: '"two"', isError: false }
    ]);
  });

  it("stops at the first approval-gated native call: no later call runs and the model is not asked again", async () => {
    const safe = vi.fn(async () => ({ ok: true }));
    const gated = vi.fn(async () => ({ ok: true }));
    const adapter = new SnapshotAdapter([
      {
        toolCalls: [
          { id: "tu1", name: "deploy", input: { env: "prod" } },
          { id: "tu2", name: "safe", input: {} }
        ],
        stopReason: "tool_use"
      }
    ]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("deploy", { requiresApproval: true }), gated], [toolOf("safe"), safe]),
      maxIterations: 4
    });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests).toHaveLength(1);
    expect(gated).not.toHaveBeenCalled();
    expect(safe).not.toHaveBeenCalled();
    expect(result.approvalRequests).toHaveLength(1);
    expect(result.requiresHumanReview).toBe(true);
    expect(result.reasoning).toBe("thought:\nobservation:approval_required:deploy");
  });

  it("records the approval gate in the trace on the ACTION protocol too", async () => {
    const adapter = new SnapshotAdapter(["ACTION: deploy {}"]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("deploy", { requiresApproval: true }), async () => ({ ok: true })])
    });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(adapter.requests).toHaveLength(1);
    expect(result.reasoning).toBe("thought:ACTION: deploy {}\nobservation:approval_required:deploy");
  });

  it("lets a granted name run a gated tool by default (per-tool scope)", async () => {
    const handler = vi.fn(async () => ({ ok: true }));
    const adapter = new SnapshotAdapter(["ACTION: refund {}", "FINAL: done"]);
    const agent = agentOver(adapter, {
      tools: registryOf([toolOf("refund", { requiresApproval: true }), handler]),
      approvedToolNames: ["refund"]
    });

    const result = await agent.run("goal", stateWith(), runContext());

    expect(handler).toHaveBeenCalledTimes(1);
    expect(result.requiresHumanReview).toBe(false);
  });

  it("traces an unknown tool and keeps looping, on the ACTION protocol and on native calls", async () => {
    const action = new SnapshotAdapter(["ACTION: nope {}", "FINAL: x"]);
    const viaAction = await agentOver(action, { tools: registryOf([toolOf("echo"), async () => 1]) }).run(
      "goal",
      stateWith(),
      runContext()
    );
    expect(action.requests).toHaveLength(2);
    expect(viaAction.reasoning).toBe(
      "thought:ACTION: nope {}\nobservation:tool_not_found:nope\nthought:FINAL: x\nfinal:x"
    );

    const native = new SnapshotAdapter([toolUse("tu1", "nope"), "FINAL: x"]);
    const viaNative = await agentOver(native).run("goal", stateWith(), runContext());
    expect(native.requests).toHaveLength(2);
    expect(viaNative.reasoning).toBe(
      "thought:\nobservation:tool_not_found:nope\nthought:FINAL: x\nfinal:x"
    );
  });

  it("advertises no tools when there is no registry, or when no tool carries a JSON schema", async () => {
    const bare = new SnapshotAdapter(["FINAL: x"]);
    await agentOver(bare).run("goal", stateWith(), runContext());
    expect(bare.requests[0]?.tools).toBeUndefined();

    const schemaless = new SnapshotAdapter(["FINAL: x"]);
    const tools = registryOf([toolOf("echo", { jsonSchema: undefined }), async () => 1]);
    await agentOver(schemaless, { tools }).run("goal", stateWith(), runContext());
    expect(schemaless.requests[0]?.tools).toBeUndefined();
  });

  it("resolves the system prompt at the requested version, else the latest, else none", async () => {
    const prompts = new InMemoryPromptRegistry();
    prompts.register({ id: "react.system", version: "1.0.0", system: "old" });
    prompts.register({ id: "react.system", version: "2.0.0", system: "new" });

    const pinned = new SnapshotAdapter(["FINAL: x"]);
    await agentOver(pinned, {
      promptRegistry: prompts,
      promptId: "react.system",
      promptVersion: "1.0.0"
    }).run("goal", stateWith(), runContext());
    expect(pinned.requests[0]?.system).toBe("old");

    const latest = new SnapshotAdapter(["FINAL: x"]);
    await agentOver(latest, { promptRegistry: prompts, promptId: "react.system" }).run(
      "goal",
      stateWith(),
      runContext()
    );
    expect(latest.requests[0]?.system).toBe("new");

    const noId = new SnapshotAdapter(["FINAL: x"]);
    await agentOver(noId, { promptRegistry: prompts }).run("goal", stateWith(), runContext());
    expect(noId.requests[0]?.system).toBeUndefined();
  });

  it("persists the trace and the short-term size under the agent namespace", async () => {
    const context = runContext();
    context.workingMemory.shortTerm.push(
      { id: "m1" as never, role: "human", content: "a", createdAt: new Date() },
      { id: "m2" as never, role: "ai", content: "b", createdAt: new Date() }
    );

    const result = await agentOver(new SnapshotAdapter(["FINAL: x"])).run("goal", stateWith(), context);

    expect((await context.memory.get(["agent", "react"], "last-react-trace"))?.value).toEqual([
      "thought:FINAL: x",
      "final:x"
    ]);
    expect((await context.memory.get(["agent", "react"], "short-term-count"))?.value).toBe(2);
    expect(result.reasoning).toBe("thought:FINAL: x\nfinal:x");
  });

  it("reports a plain 0.7-confidence result with nothing attached", async () => {
    const result = await agentOver(new SnapshotAdapter(["FINAL: x"])).run("goal", stateWith(), runContext());

    expect(result).toEqual({
      artifacts: [],
      blockers: [],
      approvalRequests: [],
      confidence: 0.7,
      reasoning: "thought:FINAL: x\nfinal:x",
      requiresHumanReview: false
    });
  });

  it("emits an onAgentAction event for every tool call, known or not, before running it", async () => {
    const events: Array<Record<string, unknown>> = [];
    const callbacks = new InMemoryCallbackManager([
      { onAgentAction: (event) => void events.push({ ...event }) }
    ]);
    const adapter = new SnapshotAdapter(['ACTION: echo {"a":1}', "ACTION: nope {}", "FINAL: x"]);
    const agent = agentOver(adapter, { tools: registryOf([toolOf("echo"), async () => ({ ok: true })]) });

    await agent.run("goal", stateWith(), { ...runContext(), callbacks });

    expect(events.map((e) => e.action)).toEqual(["echo", "nope"]);
    expect(events[0]).toMatchObject({
      type: "onAgentAction",
      runId: "run-1",
      nodeId: "node-1",
      action: "echo",
      payload: { a: 1 }
    });
    expect(Number.isNaN(Date.parse(String(events[0]?.timestamp)))).toBe(false);
  });
});
