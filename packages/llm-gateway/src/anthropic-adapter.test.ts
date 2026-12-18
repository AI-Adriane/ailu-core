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

  it.each(["react-agent", "claudette", "claude", "gpt-4o"])(
    "routes the non-Claude model %s onto the built-in default Claude model",
    async (model) => {
      const { port, calls } = recordingPort(makeResponse());

      const result = await new AnthropicProviderAdapter({ port }).complete(baseRequest({ model }));

      expect(calls[0]?.model).toBe("claude-opus-4-8");
      expect(result.model).toBe("claude-opus-4-8");
    }
  );

  it("reports the model it actually requested, not the placeholder it was asked for", async () => {
    const { port } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port, defaultModel: "claude-haiku-4-5" });

    expect((await adapter.complete(baseRequest({ model: "react-agent" }))).model).toBe(
      "claude-haiku-4-5"
    );
  });

  it("sends no system block and no tools when the request has neither", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const adapter = new AnthropicProviderAdapter({ port });

    await adapter.complete(baseRequest({ system: "", tools: [] }));
    for await (const chunk of adapter.stream(baseRequest({ system: "", tools: [] }))) void chunk;

    for (const params of calls) {
      expect(params).not.toHaveProperty("system");
      expect(params).not.toHaveProperty("tools");
    }
  });

  it("ignores an empty system string when joining system messages", async () => {
    const { port, calls } = recordingPort(makeResponse());

    await new AnthropicProviderAdapter({ port }).complete(
      baseRequest({
        system: "",
        messages: [
          { role: "system", content: "Only rule." },
          { role: "user", content: "Go" }
        ]
      })
    );

    expect(calls[0]?.system).toEqual([{ type: "text", text: "Only rule.", cacheable: true }]);
  });

  it("drops a system message whose content is blocks instead of folding it into the prefix", async () => {
    const { port, calls } = recordingPort(makeResponse());

    await new AnthropicProviderAdapter({ port }).complete(
      baseRequest({
        system: "Base.",
        messages: [
          { role: "system", content: [{ type: "text", text: "Block rule." }] },
          { role: "user", content: "Go" }
        ]
      })
    );

    expect(calls[0]?.system?.[0]?.text).toBe("Base.");
    expect(calls[0]?.messages).toEqual([{ role: "user", content: "Go" }]);
  });

  it("keeps the conversation roles, mapping only assistant and user", async () => {
    const { port, calls } = recordingPort(makeResponse());

    await new AnthropicProviderAdapter({ port }).complete(
      baseRequest({
        messages: [
          { role: "user", content: "q1" },
          { role: "assistant", content: "a1" },
          { role: "user", content: "q2" }
        ]
      })
    );

    expect(calls[0]?.messages).toEqual([
      { role: "user", content: "q1" },
      { role: "assistant", content: "a1" },
      { role: "user", content: "q2" }
    ]);
  });

  it("passes tools through with their description and schema, in order", async () => {
    const { port, calls } = recordingPort(makeResponse());
    const schema = { query: { type: "string" } };

    await new AnthropicProviderAdapter({ port }).complete(
      baseRequest({
        tools: [
          { name: "search", description: "Search.", inputSchema: schema },
          { name: "ping", inputSchema: {} }
        ]
      })
    );

    expect(calls[0]?.tools).toEqual([
      { name: "search", description: "Search.", inputSchema: schema, cacheable: false },
      { name: "ping", description: undefined, inputSchema: {}, cacheable: true }
    ]);
  });

  it("joins several text blocks with nothing between them and skips other block types", async () => {
    const { port } = recordingPort(
      makeResponse({
        content: [
          { type: "text", text: "Hel" },
          { type: "thinking", text: "ignored" },
          { type: "text", text: "lo" },
          { type: "text" }
        ]
      })
    );

    const result = await new AnthropicProviderAdapter({ port }).complete(baseRequest());

    expect(result.content).toBe("Hello");
    expect(result.toolCalls).toBeUndefined();
  });

  it("fills a tool_use block that lacks an id, a name or an input with empty values", async () => {
    const { port } = recordingPort(
      makeResponse({ content: [{ type: "tool_use" }, { type: "tool_use", id: "t2", name: "n" }] })
    );

    const result = await new AnthropicProviderAdapter({ port }).complete(baseRequest());

    expect(result.toolCalls).toEqual([
      { id: "", name: "", input: {} },
      { id: "t2", name: "n", input: {} }
    ]);
  });

  it.each([[null], [undefined]])("omits stopReason when the stop reason is %s", async (stop) => {
    const { port } = recordingPort(makeResponse({ stop_reason: stop }));

    const result = await new AnthropicProviderAdapter({ port }).complete(baseRequest());

    expect(result).not.toHaveProperty("stopReason");
  });

  it("defaults absent cache usage to zero", async () => {
    const { port } = recordingPort(makeResponse({ usage: { input_tokens: 1, output_tokens: 2 } }));

    const result = await new AnthropicProviderAdapter({ port }).complete(baseRequest());

    expect(result.usage).toEqual({
      promptTokens: 1,
      completionTokens: 2,
      cacheReadTokens: 0,
      cacheWriteTokens: 0
    });
  });
});

describe("AnthropicProviderAdapter default port errors", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
  });

  it.each(["warn", "debug"])(
    "writes nothing to the console on stream data that is not JSON (ANTHROPIC_LOG=%s)",
    async (envLevel) => {
      vi.stubEnv("ANTHROPIC_LOG", envLevel);
      // A fresh console object: the SDK caches bound log functions per logger object, so spies
      // set on the real console after an earlier client was built would see nothing.
      const sink = {
        ...console,
        error: vi.fn(),
        warn: vi.fn(),
        log: vi.fn(),
        info: vi.fn(),
        debug: vi.fn()
      };
      vi.stubGlobal("console", sink);
      const marker = "synthetic-sse-body-marker";
      vi.stubGlobal(
        "fetch",
        async () =>
          new Response(`event: message_start\ndata: ${marker}\n\n`, {
            headers: { "content-type": "text/event-stream" }
          })
      );
      const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });

      const error: unknown = await stream(adapter).catch((e: unknown) => e);

      expect(error).toBeInstanceOf(LLMProviderError);
      for (const method of [sink.error, sink.warn, sink.log, sink.info, sink.debug]) {
        expect(method.mock.calls).toEqual([]);
      }
    }
  );

  it.each([
    ["a trailing line feed", "sk-fake-AAA\n"],
    ["a leading line feed", "\nsk-fake-AAA"],
    ["spaces, a tab and CRLF around it", " \tsk-fake-AAA\r\n "]
  ])("accepts an API key with %s and sends it trimmed", async (_name, apiKey) => {
    let sent: string | null = null;
    vi.stubGlobal("fetch", async (_url: unknown, init: RequestInit) => {
      sent = new Headers(init.headers).get("x-api-key");
      return new Response(null, { status: 401, headers: { "x-should-retry": "false" } });
    });

    const error: unknown = await complete(new AnthropicProviderAdapter({ apiKey })).catch(
      (e: unknown) => e
    );

    expect(error).toBeInstanceOf(LLMProviderError);
    expect(sent).toBe("sk-fake-AAA");
  });

  it.each([
    ["an internal line feed", "sk-fake-AAA\nzzmarkerzz"],
    ["an internal CRLF", "sk-fake-AAA\r\nzzmarkerzz"],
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
      vi.spyOn(Messages.prototype, "create").mockImplementation(() => {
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
      ["a thrown string", marker],
      ["a DOMException that is not an abort", new DOMException(marker, "TimeoutError")],
      [
        "an error with a status that is not a number",
        Object.assign(new Error(marker), { status: "401" })
      ],
      [
        "an error whose error field is undefined",
        Object.assign(new Error(marker), { error: undefined })
      ]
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

describe("AnthropicProviderAdapter default port stream events", () => {
  const sdk = createRequire(import.meta.url)(
    "@anthropic-ai/sdk"
  ) as typeof import("@anthropic-ai/sdk");

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const event = (type: string, data: Record<string, unknown> = {}): string =>
    `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`;
  const start = event("message_start", {
    message: {
      id: "msg_synthetic",
      type: "message",
      role: "assistant",
      model: "claude-opus-4-8",
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 1, output_tokens: 0 }
    }
  });
  const block = event("content_block_start", {
    index: 0,
    content_block: { type: "text", text: "" }
  });
  const text = (value: string): string =>
    event("content_block_delta", { index: 0, delta: { type: "text_delta", text: value } });
  const blockStop = event("content_block_stop", { index: 0 });
  const messageDelta = event("message_delta", {
    delta: { stop_reason: "end_turn", stop_sequence: null },
    usage: { output_tokens: 2 }
  });
  const stop = event("message_stop");

  const read = async (body: BodyInit) => {
    vi.stubGlobal(
      "fetch",
      async () => new Response(body, { headers: { "content-type": "text/event-stream" } })
    );
    const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });
    const chunks: LLMStreamChunk[] = [];
    let error: unknown;
    try {
      for await (const chunk of adapter.stream(baseRequest())) chunks.push(chunk);
    } catch (e) {
      error = e;
    }
    return { chunks, error };
  };

  it("yields only the text deltas, in order, of a stream with tool use, usage and a stop reason", async () => {
    const tool = [
      event("content_block_start", {
        index: 1,
        content_block: { type: "tool_use", id: "toolu_synthetic", name: "search", input: {} }
      }),
      event("content_block_delta", {
        index: 1,
        delta: { type: "input_json_delta", partial_json: '{"q":"x"}' }
      }),
      event("content_block_stop", { index: 1 })
    ].join("");

    expect(
      await read(start + block + text("hel") + text("lo") + blockStop + tool + messageDelta + stop)
    ).toEqual({
      chunks: [
        { delta: "hel", done: false },
        { delta: "lo", done: false },
        { delta: "", done: true }
      ],
      error: undefined
    });
  });

  it("completes a stream that ends without message_stop", async () => {
    expect(await read(start + block + text("hel"))).toEqual({
      chunks: [
        { delta: "hel", done: false },
        { delta: "", done: true }
      ],
      error: undefined
    });
  });

  it("fails on an error event that follows text", async () => {
    const marker = "synthetic-midstream-marker";
    const { error } = await read(
      start +
        block +
        text("hel") +
        event("error", { error: { type: "overloaded_error", message: marker } })
    );

    expect(error).toBeInstanceOf(LLMProviderError);
    expect(error).toHaveProperty("status", 200);
    expect(String(error) + inspect(error, { showHidden: true, depth: null })).not.toContain(marker);
  });

  it.each([
    ["no events at all", ""],
    ["only a ping", event("ping")],
    ["an event before message_start", messageDelta + start + stop],
    ["a second message_start", start + start + stop],
    ["a delta before any content_block_start", start + text("hel") + stop]
  ])("fails a stream with %s", async (_name, body) => {
    const { error } = await read(body);

    expect((error as Error | undefined)?.message).toBe("LLM provider request failed.");
  });

  it("fails as aborted when the body read is aborted mid-stream", async () => {
    let pulls = 0;
    const body = new ReadableStream({
      pull(controller) {
        if (pulls++ === 0)
          controller.enqueue(new TextEncoder().encode(start + block + text("hel")));
        else controller.error(new DOMException("This operation was aborted", "AbortError"));
      }
    });

    const { error } = await read(body);

    expect(error).toBeInstanceOf(sdk.APIUserAbortError);
  });

  it("aborts the request when the consumer stops reading", async () => {
    let signal: AbortSignal | null | undefined;
    vi.stubGlobal("fetch", async (_url: unknown, init: RequestInit) => {
      signal = init.signal;
      const body = new ReadableStream({
        start(controller) {
          controller.enqueue(new TextEncoder().encode(start + block + text("hel")));
        }
      });
      return new Response(body, { headers: { "content-type": "text/event-stream" } });
    });
    const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });

    for await (const chunk of adapter.stream(baseRequest())) {
      expect(chunk.delta).toBe("hel");
      break;
    }

    await vi.waitFor(() => expect(signal?.aborted).toBe(true));
  });
});

describe("AnthropicProviderAdapter default port request", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const message = {
    id: "msg_synthetic",
    type: "message",
    role: "assistant",
    model: "claude-opus-4-8",
    content: [{ type: "text", text: "ok" }],
    stop_reason: "end_turn",
    stop_sequence: null,
    usage: { input_tokens: 3, output_tokens: 2 }
  };

  /** Stubs `fetch`, returns the bodies it was sent, parsed. */
  const stubFetch = (response: () => Response) => {
    const bodies: Record<string, unknown>[] = [];
    vi.stubGlobal("fetch", async (_url: unknown, init: RequestInit) => {
      bodies.push(JSON.parse(String(init.body)) as Record<string, unknown>);
      return response();
    });
    return bodies;
  };
  const json = () =>
    new Response(JSON.stringify(message), { headers: { "content-type": "application/json" } });

  const request = baseRequest({
    maxTokens: 1234,
    system: "Be brief.",
    tools: [
      {
        name: "search",
        description: "Search.",
        inputSchema: { properties: { q: { type: "string" } } }
      },
      { name: "ping", inputSchema: {} }
    ],
    messages: [
      { role: "user", content: "Quelle météo ?" },
      {
        role: "assistant",
        content: [
          { type: "text", text: "Je regarde." },
          { type: "tool_use", id: "tu1", name: "weather", input: { city: "Paris" } }
        ]
      },
      {
        role: "user",
        content: [
          { type: "tool_result", toolUseId: "tu1", content: "boom", isError: true },
          { type: "tool_result", toolUseId: "tu2", content: "fine", isError: false },
          { type: "tool_result", toolUseId: "tu3", content: "plain" }
        ]
      }
    ]
  });
  const expected = {
    model: "claude-opus-4-8",
    max_tokens: 1234,
    system: [{ type: "text", text: "Be brief.", cache_control: { type: "ephemeral" } }],
    tools: [
      {
        name: "search",
        description: "Search.",
        input_schema: { type: "object", properties: { q: { type: "string" } } }
      },
      {
        name: "ping",
        input_schema: { type: "object" },
        cache_control: { type: "ephemeral" }
      }
    ],
    messages: [
      { role: "user", content: "Quelle météo ?" },
      {
        role: "assistant",
        content: [
          { type: "text", text: "Je regarde." },
          { type: "tool_use", id: "tu1", name: "weather", input: { city: "Paris" } }
        ]
      },
      {
        role: "user",
        content: [
          { type: "tool_result", tool_use_id: "tu1", content: "boom", is_error: true },
          { type: "tool_result", tool_use_id: "tu2", content: "fine" },
          { type: "tool_result", tool_use_id: "tu3", content: "plain" }
        ]
      }
    ]
  };

  it("sends the cache breakpoints, tool schemas, budget and blocks the SDK expects", async () => {
    const bodies = stubFetch(json);
    const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });

    const result = await adapter.complete(request);

    expect(bodies).toEqual([expected]);
    expect(result.content).toBe("ok");
    expect(result.stopReason).toBe("end_turn");
    expect(result.usage).toMatchObject({ promptTokens: 3, completionTokens: 2 });
  });

  it("sends the same mapping, flagged as a stream, when streaming", async () => {
    const bodies = stubFetch(
      () => new Response("", { headers: { "content-type": "text/event-stream" } })
    );
    const adapter = new AnthropicProviderAdapter({ apiKey: "synthetic-key" });

    await expect(
      (async () => {
        for await (const chunk of adapter.stream(request)) void chunk;
      })()
    ).rejects.toBeInstanceOf(Error);

    expect(bodies).toEqual([{ ...expected, stream: true }]);
  });

  it("sends no system and no tools keys when the request has none", async () => {
    const bodies = stubFetch(json);

    await new AnthropicProviderAdapter({ apiKey: "synthetic-key" }).complete(baseRequest());

    expect(bodies).toEqual([
      { model: "claude-opus-4-8", max_tokens: 16000, messages: [{ role: "user", content: "Hi" }] }
    ]);
  });
});
