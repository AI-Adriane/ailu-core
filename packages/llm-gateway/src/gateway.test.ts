import { describe, expect, it } from "vitest";

import { LLMProviderNotFoundError, LLMValidationError } from "./errors.js";
import { DefaultLLMGateway } from "./gateway.js";
import type { LLMProviderAdapter } from "./interfaces.js";
import { MockLLMProviderAdapter } from "./mock-adapter.js";
import type { LLMRequest, LLMResponse, LLMStreamChunk } from "./types.js";

const validRequest = (over?: Partial<LLMRequest>): LLMRequest => ({
  provider: "openai",
  model: "gpt-test",
  messages: [{ role: "user", content: "hello" }],
  ...over
});

const response = (content: string): LLMResponse => ({
  content,
  usage: { promptTokens: 1, completionTokens: 1 },
  model: "m",
  provider: "openai"
});

/** An adapter that records every request it receives. */
const recordingAdapter = (content = "ok") => {
  const requests: LLMRequest[] = [];
  const adapter: LLMProviderAdapter = {
    provider: "openai",
    async complete(req) {
      requests.push(req);
      return response(content);
    },
    async *stream(req) {
      requests.push(req);
      yield { delta: content, done: false } satisfies LLMStreamChunk;
      yield { delta: "", done: true } satisfies LLMStreamChunk;
    }
  };
  return { adapter, requests };
};

const drain = async (chunks: AsyncIterable<LLMStreamChunk>): Promise<LLMStreamChunk[]> => {
  const seen: LLMStreamChunk[] = [];
  for await (const chunk of chunks) seen.push(chunk);
  return seen;
};

describe("DefaultLLMGateway", () => {
  it("routes complete request to the correct adapter", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new MockLLMProviderAdapter({
        provider: "openai",
        response: {
          content: "openai-response",
          usage: { promptTokens: 10, completionTokens: 20 },
          model: "gpt-test",
          provider: "openai"
        }
      })
    );

    const response = await gateway.complete({
      provider: "openai",
      model: "gpt-test",
      messages: [{ role: "user", content: "hello" }]
    });

    expect(response.content).toBe("openai-response");
    expect(response.provider).toBe("openai");
  });

  it("throws LLMProviderNotFoundError if provider is missing", async () => {
    const gateway = new DefaultLLMGateway();

    await expect(
      gateway.complete({
        provider: "anthropic",
        model: "claude-test",
        messages: [{ role: "user", content: "hello" }]
      })
    ).rejects.toBeInstanceOf(LLMProviderNotFoundError);
  });

  it("throws LLMValidationError for invalid request", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(new MockLLMProviderAdapter({ provider: "mistral" }));

    await expect(
      gateway.complete({
        provider: "mistral",
        model: "",
        messages: []
      })
    ).rejects.toBeInstanceOf(LLMValidationError);
  });
});

describe("DefaultLLMGateway request validation", () => {
  const gatewayWith = (adapter: LLMProviderAdapter) => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(adapter);
    return gateway;
  };

  it("reports one readable message per problem, in the error's issues", async () => {
    const { adapter, requests } = recordingAdapter();

    const error: unknown = await gatewayWith(adapter)
      .complete(validRequest({ model: "", messages: [] }))
      .catch((e: unknown) => e);

    expect(error).toBeInstanceOf(LLMValidationError);
    const { issues } = error as LLMValidationError;
    expect(issues).toHaveLength(2);
    expect(issues.every((issue) => issue.length > 0)).toBe(true);
    expect(requests).toEqual([]);
  });

  it.each([
    ["an unknown provider", { provider: "bogus" }],
    ["a temperature above 2", { temperature: 2.1 }],
    ["a negative temperature", { temperature: -0.1 }],
    ["a zero maxTokens", { maxTokens: 0 }],
    ["a negative maxTokens", { maxTokens: -5 }],
    ["a fractional maxTokens", { maxTokens: 1.5 }],
    ["an empty message string", { messages: [{ role: "user", content: "" }] }],
    ["an empty content block list", { messages: [{ role: "user", content: [] }] }],
    ["an unknown role", { messages: [{ role: "tool", content: "x" }] }],
    ["an empty tool name", { tools: [{ name: "", inputSchema: {} }] }],
    [
      "a tool_use block with an empty id",
      {
        messages: [
          { role: "assistant", content: [{ type: "tool_use", id: "", name: "t", input: {} }] }
        ]
      }
    ],
    [
      "a tool_use block with an empty name",
      {
        messages: [
          { role: "assistant", content: [{ type: "tool_use", id: "i", name: "", input: {} }] }
        ]
      }
    ],
    [
      "a tool_result block with an empty toolUseId",
      {
        messages: [
          { role: "user", content: [{ type: "tool_result", toolUseId: "", content: "r" }] }
        ]
      }
    ],
    ["a non-boolean stream flag", { stream: "yes" }]
  ])("rejects %s before any adapter runs", async (_name, over) => {
    const { adapter, requests } = recordingAdapter();
    const gateway = gatewayWith(adapter);
    const req = validRequest(over as unknown as Partial<LLMRequest>);

    await expect(gateway.complete(req)).rejects.toBeInstanceOf(LLMValidationError);
    await expect(drain(gateway.stream(req))).rejects.toBeInstanceOf(LLMValidationError);
    expect(requests).toEqual([]);
  });

  it("accepts the edges of the valid range and every block type", async () => {
    const { adapter, requests } = recordingAdapter();
    const gateway = gatewayWith(adapter);

    for (const over of [
      { temperature: 0 },
      { temperature: 2 },
      { maxTokens: 1 },
      { system: "" },
      { stream: false },
      { tools: [{ name: "search", description: "d", inputSchema: { type: "object" } }] },
      {
        messages: [
          { role: "system" as const, content: "rules" },
          { role: "user" as const, content: [{ type: "text" as const, text: "" }] },
          {
            role: "assistant" as const,
            content: [{ type: "tool_use" as const, id: "i", name: "t", input: undefined }]
          },
          {
            role: "user" as const,
            content: [{ type: "tool_result" as const, toolUseId: "i", content: "", isError: true }]
          }
        ]
      }
    ]) {
      await expect(gateway.complete(validRequest(over))).resolves.toBeDefined();
    }
    expect(requests).toHaveLength(7);
  });
});

describe("DefaultLLMGateway routing", () => {
  it("hands the adapter the caller's request unchanged, for complete and stream", async () => {
    const { adapter, requests } = recordingAdapter();
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(adapter);
    const req = validRequest({ system: "s", temperature: 0.5, maxTokens: 10 });

    await gateway.complete(req);
    await drain(gateway.stream(req));

    expect(requests).toEqual([req, req]);
    expect(requests[0]).toBe(req);
    expect(requests[1]).toBe(req);
  });

  it("streams every chunk of the adapter in order", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new MockLLMProviderAdapter({
        provider: "openai",
        chunks: [
          { delta: "a", done: false },
          { delta: "b", done: false },
          { delta: "", done: true }
        ]
      })
    );

    expect(await drain(gateway.stream(validRequest()))).toEqual([
      { delta: "a", done: false },
      { delta: "b", done: false },
      { delta: "", done: true }
    ]);
  });

  it("throws LLMProviderNotFoundError, naming the provider, when streaming without an adapter", async () => {
    const gateway = new DefaultLLMGateway();

    const error: unknown = await drain(gateway.stream(validRequest({ provider: "google" }))).catch(
      (e: unknown) => e
    );

    expect(error).toBeInstanceOf(LLMProviderNotFoundError);
    expect(error).toHaveProperty("provider", "google");
    expect((error as Error).message).toBe("No LLM adapter registered for provider 'google'.");
  });

  it("routes by provider among several adapters", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new MockLLMProviderAdapter({ provider: "openai", response: response("from-openai") })
    );
    gateway.registerAdapter(
      new MockLLMProviderAdapter({ provider: "mistral", response: response("from-mistral") })
    );

    expect((await gateway.complete(validRequest({ provider: "mistral" }))).content).toBe(
      "from-mistral"
    );
    expect((await gateway.complete(validRequest({ provider: "openai" }))).content).toBe(
      "from-openai"
    );
  });

  it("lets a later adapter replace the one registered for the same provider", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(recordingAdapter("first").adapter);
    gateway.registerAdapter(recordingAdapter("second").adapter);

    expect((await gateway.complete(validRequest())).content).toBe("second");
  });
});
