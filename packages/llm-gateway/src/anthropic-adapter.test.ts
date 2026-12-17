import { createRequire } from "node:module";
import { inspect } from "node:util";

import { afterEach, describe, expect, it, vi } from "vitest";

import { LLMInvalidApiKeyError, LLMProviderError } from "./errors.js";

import {
  AnthropicProviderAdapter,
  type AnthropicClientPort,
  type AnthropicCreateParams,
  type AnthropicRawResponse
} from "./anthropic-adapter.js";
import type { LLMRequest, LLMStreamChunk } from "./types.js";

const makeResponse = (over?: Partial<AnthropicRawResponse>): AnthropicRawResponse => ({
  content: [{ type: "text", text: "hello" }],
  usage: {
    input_tokens: 100,
    output_tokens: 20,
    cache_read_input_tokens: 0,
    cache_creation_input_tokens: 0
  },
  ...over
});

/** Captures the params the adapter builds and returns a canned response. */
const recordingPort = (response: AnthropicRawResponse) => {
  const calls: AnthropicCreateParams[] = [];
  const port: AnthropicClientPort = {
    async create(params) {
      calls.push(params);
      return response;
    },
    async *stream(params) {
      calls.push(params);
      yield { delta: "hel", done: false } satisfies LLMStreamChunk;
      yield { delta: "lo", done: false } satisfies LLMStreamChunk;
      yield { delta: "", done: true } satisfies LLMStreamChunk;
    }
  };
  return { port, calls };
};

const baseRequest = (over?: Partial<LLMRequest>): LLMRequest => ({
  provider: "anthropic",
  model: "claude-opus-4-8",
  messages: [{ role: "user", content: "Hi" }],
  ...over
});

describe("AnthropicProviderAdapter", () => {
  it("caps complete and stream at the lower model output limit", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });
    const req = baseRequest({ model: "claude-3-haiku-20240307", maxTokens: 20000 });
    await adapter.complete(req);
    const chunks: LLMStreamChunk[] = [];
    for await (const chunk of adapter.stream(req)) chunks.push(chunk);
    expect(chunks.at(-1)?.done).toBe(true);
    expect(calls.map((call) => call.maxTokens)).toEqual([4096, 4096]);
  });

  it("marks the system block and the last tool as cacheable", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    await adapter.complete(
      baseRequest({
        system: "You are a helpful agent.",
        tools: [
          { name: "search", inputSchema: { query: { type: "string" } } },
          { name: "fetch", inputSchema: { url: { type: "string" } } }
        ]
      })
    );

    const params = calls[0]!;
    expect(params.system?.[0]?.cacheable).toBe(true);
    // Only the last tool carries the breakpoint — it caches the whole list.
    expect(params.tools?.map((t) => t.cacheable)).toEqual([false, true]);
  });

  it("maps usage including cache read/write tokens", async () => {
    const { port } = recordingPort(
      makeResponse({
        usage: {
          input_tokens: 12,
          output_tokens: 8,
          cache_read_input_tokens: 2048,
          cache_creation_input_tokens: 512
        }
      })
    );
    const adapter = new AnthropicProviderAdapter({ port });

    const result = await adapter.complete(baseRequest());

    expect(result.usage).toEqual({
      promptTokens: 12,
      completionTokens: 8,
      cacheReadTokens: 2048,
      cacheWriteTokens: 512
    });
    expect(result.content).toBe("hello");
    expect(result.provider).toBe("anthropic");
  });

  it("treats null cache usage as zero", async () => {
    const { port } = recordingPort(
      makeResponse({
        usage: {
          input_tokens: 5,
          output_tokens: 5,
          cache_read_input_tokens: null,
          cache_creation_input_tokens: null
        }
      })
    );
    const adapter = new AnthropicProviderAdapter({ port });

    const result = await adapter.complete(baseRequest());

    expect(result.usage.cacheReadTokens).toBe(0);
    expect(result.usage.cacheWriteTokens).toBe(0);
  });

  it("falls back to the default model when the request model is a placeholder", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port, defaultModel: "claude-opus-4-8" });

    await adapter.complete(baseRequest({ model: "react-agent" }));

    expect(calls[0]!.model).toBe("claude-opus-4-8");
  });

  it("keeps an explicit Claude model and folds system messages into the system prefix", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    await adapter.complete(
      baseRequest({
        model: "claude-haiku-4-5",
        system: "Base.",
        messages: [
          { role: "system", content: "Extra rule." },
          { role: "user", content: "Go" }
        ]
      })
    );

    const params = calls[0]!;
    expect(params.model).toBe("claude-haiku-4-5");
    expect(params.system?.[0]?.text).toBe("Base.\n\nExtra rule.");
    // System-role messages are pulled out of the message list.
    expect(params.messages).toEqual([{ role: "user", content: "Go" }]);
  });

  it("surfaces tool_use blocks as structured toolCalls and the stop reason", async () => {
    const { port } = recordingPort(
      makeResponse({
        stop_reason: "tool_use",
        content: [
          { type: "text", text: "Let me search." },
          { type: "tool_use", id: "tu_1", name: "search", input: { query: "ailu" } }
        ]
      })
    );
    const adapter = new AnthropicProviderAdapter({ port });

    const response = await adapter.complete(baseRequest());

    expect(response.content).toBe("Let me search.");
    expect(response.stopReason).toBe("tool_use");
    expect(response.toolCalls).toEqual([{ id: "tu_1", name: "search", input: { query: "ailu" } }]);
  });

  it("passes structured block content (tool_use / tool_result) through to the request", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    await adapter.complete(
      baseRequest({
        messages: [
          { role: "user", content: "Quelle météo ?" },
          {
            role: "assistant",
            content: [{ type: "tool_use", id: "tu1", name: "weather", input: { city: "Paris" } }]
          },
          {
            role: "user",
            content: [{ type: "tool_result", toolUseId: "tu1", content: '{"temperature":21}' }]
          }
        ]
      })
    );

    const sent = calls[0]!.messages;
    expect(sent).toHaveLength(3);
    expect(Array.isArray(sent[1]!.content)).toBe(true);
    expect(Array.isArray(sent[2]!.content)).toBe(true);
  });

  it("omits toolCalls when the model returns only text", async () => {
    const { port } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    const response = await adapter.complete(baseRequest());

    expect(response.toolCalls).toBeUndefined();
  });

  it("streams text deltas then a terminal chunk with the default output budget", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    const chunks: LLMStreamChunk[] = [];
    for await (const chunk of adapter.stream(baseRequest())) {
      chunks.push(chunk);
    }

    expect(chunks.map((c) => c.delta).join("")).toBe("hello");
    expect(chunks.at(-1)?.done).toBe(true);
    expect(calls[0]?.maxTokens).toBe(16000);
  });
});

describe("AnthropicProviderAdapter default port errors", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it.each([
    ["an internal line feed", "sk-fake-AAA\nzzmarkerzz"],
    ["an internal CRLF", "sk-fake-AAA\r\nzzmarkerzz"],
    ["a trailing line feed", "sk-fake-AAA-zzmarkerzz\n"],
    ["a NUL", "sk-fake-AAA\u0000zzmarkerzz"],
    ["a DEL", "sk-fake-AAA\u007fzzmarkerzz"]
  ])("rejects an API key with %s at construction, without quoting it", (_name, apiKey) => {
    let error: unknown;
    try {
      new AnthropicProviderAdapter({ apiKey });
    } catch (e) {
      error = e;
    }

    expect(error).toBeInstanceOf(LLMInvalidApiKeyError);
    expect((error as Error).message).toBe("LLM API key contains a control character.");
    const seen = String(error) + inspect(error, { showHidden: true, depth: null });
    expect(seen).not.toContain("sk-fake");
    expect(seen).not.toContain("zzmarkerzz");
  });

  const key = "synthetic-echoed-key-marker";
  const prompt = "synthetic-echoed-prompt-marker";
  const errorJson = JSON.stringify({
    type: "error",
    error: { type: "authentication_error", message: `bad key ${key}, prompt ${prompt}` }
  });
  const req: LLMRequest = {
    provider: "anthropic",
    model: "claude-opus-4-8",
    messages: [{ role: "user", content: "Hi" }]
  };
  const complete = (adapter: AnthropicProviderAdapter): Promise<unknown> => adapter.complete(req);
  const stream = async (adapter: AnthropicProviderAdapter): Promise<unknown> => {
    for await (const chunk of adapter.stream(req)) void chunk;
    return undefined;
  };
  const json = "application/json";
  const sse = "text/event-stream";

  it.each([
    ["complete, 401", complete, 401, json, errorJson],
    ["stream, 401", stream, 401, json, errorJson],
    ["stream, error event", stream, 200, sse, `event: error\ndata: ${errorJson}\n\n`],
    ["complete, 200 that is not JSON", complete, 200, json, key],
    // MessageStream wraps this SyntaxError and keeps it as `cause`.
    ["stream, data that is not JSON", stream, 200, sse, `event: message_start\ndata: ${key}\n\n`]
  ])("keeps only the status: %s", async (_name, call, status, contentType, body) => {
    const fetchStub = vi.fn(
      async () => new Response(body, { status, headers: { "content-type": contentType } })
    );
    vi.stubGlobal("fetch", fetchStub);
    const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });

    const error: unknown = await call(adapter).catch((e: unknown) => e);

    expect(fetchStub).toHaveBeenCalled();
    const deep = { showHidden: true, depth: null };
    const e = error as Error;
    const surfaces = [
      String(e),
      e.message,
      inspect(e.cause, deep),
      inspect(Reflect.get(e, "error"), deep),
      ...Object.getOwnPropertyNames(e).map((name) => inspect(Reflect.get(e, name), deep))
    ];
    for (const surface of surfaces) {
      // A JSON.parse error quotes only the first characters of the body.
      expect(surface).not.toContain(key.slice(0, 9));
      expect(surface).not.toContain(prompt);
    }
    expect(error).toBeInstanceOf(LLMProviderError);
    expect(error).toHaveProperty("status", status);
  });
});

describe("AnthropicProviderAdapter default port errors without a status", () => {
  const sdk = createRequire(import.meta.url)(
    "@anthropic-ai/sdk"
  ) as typeof import("@anthropic-ai/sdk");
  const { Messages } = sdk.Anthropic;

  afterEach(() => {
    vi.restoreAllMocks();
  });

  const marker = "synthetic-server-text-marker";
  const req: LLMRequest = {
    provider: "anthropic",
    model: "claude-opus-4-8",
    messages: [{ role: "user", content: "Hi" }]
  };
  const calls = {
    complete: async (thrown: unknown): Promise<unknown> => {
      vi.spyOn(Messages.prototype, "create").mockImplementation(() => {
        throw thrown;
      });
      const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });
      return adapter.complete(req).catch((e: unknown) => e);
    },
    stream: async (thrown: unknown): Promise<unknown> => {
      vi.spyOn(Messages.prototype, "stream").mockImplementation(() => {
        throw thrown;
      });
      const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });
      try {
        for await (const chunk of adapter.stream(req)) void chunk;
      } catch (e) {
        return e;
      }
      return undefined;
    }
  };

  describe.each(["complete", "stream"] as const)("%s", (method) => {
    it.each([
      ["an unexpected SDK error", new sdk.AnthropicError(`unexpected: ${marker}`)],
      ["an unexpected plain error", new Error("unexpected", { cause: marker })],
      ["a thrown string", marker]
    ])("replaces %s with a fixed message", async (_name, thrown) => {
      const error = await calls[method](thrown);

      expect(error).toBeInstanceOf(Error);
      expect((error as Error).message).toBe("LLM provider request failed.");
      expect(String(error) + inspect(error, { showHidden: true, depth: null })).not.toContain(
        marker
      );
    });

    it.each([
      ["AbortError", new DOMException("This operation was aborted", "AbortError")],
      ["APIUserAbortError", new sdk.APIUserAbortError()]
    ])("rethrows %s untouched", async (_name, thrown) => {
      expect(await calls[method](thrown)).toBe(thrown);
    });

    it.each([
      [sdk.APIConnectionError, "Connection error."],
      [sdk.APIConnectionTimeoutError, "Request timed out."]
    ])("keeps %o without its cause", async (ErrorClass, message) => {
      const thrown = new ErrorClass({ message: marker });
      Object.assign(thrown, { cause: new Error(marker) });

      const error = await calls[method](thrown);

      expect(error).toBeInstanceOf(ErrorClass);
      expect((error as Error).message).toBe(message);
      expect(String(error) + inspect(error, { showHidden: true, depth: null })).not.toContain(
        marker
      );
    });
  });
});
