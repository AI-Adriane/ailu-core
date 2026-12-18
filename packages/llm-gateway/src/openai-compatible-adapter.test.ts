import { inspect } from "node:util";

import { afterEach, describe, expect, it, vi } from "vitest";

import {
  buildRequestBody,
  OpenAICompatibleProviderAdapter,
  type OpenAIChatRequestBody,
  type OpenAIChatResponse,
  type OpenAICompatibleTransportPort
} from "./openai-compatible-adapter.js";
import { DefaultLLMGateway } from "./gateway.js";
import { LLMInvalidApiKeyError, LLMProviderError } from "./errors.js";
import type { LLMRequest } from "./types.js";

const baseRequest = (over?: Partial<LLMRequest>): LLMRequest => ({
  provider: "mistral",
  model: "mistral-small-latest",
  messages: [{ role: "user", content: "Hi" }],
  ...over
});

/** Captures the body the adapter builds and returns a canned response. */
const recordingPort = (response: OpenAIChatResponse) => {
  const calls: OpenAIChatRequestBody[] = [];
  const port: OpenAICompatibleTransportPort = {
    async send(body) {
      calls.push(body);
      return response;
    }
  };
  return { port, calls };
};

const textCompletion = (over?: Partial<OpenAIChatResponse>): OpenAIChatResponse => ({
  choices: [{ message: { content: "Bonjour." }, finish_reason: "stop" }],
  usage: { prompt_tokens: 11, completion_tokens: 4 },
  ...over
});

describe("buildRequestBody", () => {
  it("caps output at the known model limit while allowing larger explicit budgets", () => {
    expect(
      buildRequestBody(baseRequest({ model: "gpt-4", maxTokens: 20000 }), "gpt-4").max_tokens
    ).toBe(8192);
    expect(
      buildRequestBody(baseRequest({ model: "custom-model", maxTokens: 20000 }), "gpt-4o")
        .max_tokens
    ).toBe(20000);
  });

  it.each([
    ["gpt-4-turbo", 4096],
    ["gpt-3.5-turbo", 4096],
    ["openai/gpt-4", 8192],
    ["constructor", 16000]
  ] as const)("caps %s at %i by default", (model, expected) => {
    expect(buildRequestBody(baseRequest({ model }), model).max_tokens).toBe(expected);
  });

  it("folds system as the first message and maps tools to OpenAI function shape", () => {
    const inputSchema = { type: "object", properties: { query: { type: "string" } } };
    const body = buildRequestBody(
      baseRequest({
        system: "You are a helpful agent.",
        messages: [{ role: "user", content: "Find docs." }],
        tools: [{ name: "search", description: "Search the corpus.", inputSchema }]
      }),
      "mistral-small-latest"
    );

    expect(body.messages[0]).toEqual({ role: "system", content: "You are a helpful agent." });
    expect(body.messages[1]).toEqual({ role: "user", content: "Find docs." });
    expect(body.tools).toHaveLength(1);
    expect(body.tools?.[0]?.type).toBe("function");
    expect(body.tools?.[0]?.function.name).toBe("search");
    expect(body.tools?.[0]?.function.description).toBe("Search the corpus.");
    // parameters is the inputSchema verbatim.
    expect(body.tools?.[0]?.function.parameters).toEqual(inputSchema);
  });

  it("defaults max_tokens while preserving explicit options", () => {
    const withParams = buildRequestBody(
      baseRequest({ temperature: 0.3, maxTokens: 256 }),
      "mistral-small-latest"
    );
    expect(withParams.temperature).toBe(0.3);
    expect(withParams.max_tokens).toBe(256);

    const without = buildRequestBody(baseRequest(), "mistral-small-latest");
    expect(without.temperature).toBeUndefined();
    expect(without.max_tokens).toBe(16000);
  });

  it("falls back to the default model for a non-provider model id (e.g. a Claude/agent placeholder)", () => {
    expect(
      buildRequestBody(baseRequest({ model: "claude-opus-4-8" }), "mistral-small-latest").model
    ).toBe("mistral-small-latest");
    expect(
      buildRequestBody(baseRequest({ model: "react-agent" }), "mistral-small-latest").model
    ).toBe("mistral-small-latest");
    // A real provider model id is kept verbatim.
    expect(
      buildRequestBody(baseRequest({ model: "mistral-large-latest" }), "mistral-small-latest").model
    ).toBe("mistral-large-latest");
  });

  it("converts assistant tool_use and user tool_result blocks to OpenAI messages", () => {
    const body = buildRequestBody(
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
      }),
      "mistral-small-latest"
    );

    // user text, assistant-with-tool_calls, then a standalone role:'tool' message.
    expect(body.messages[0]).toEqual({ role: "user", content: "Quelle météo ?" });
    const assistant = body.messages[1]!;
    expect(assistant.role).toBe("assistant");
    expect(assistant.tool_calls).toEqual([
      { id: "tu1", type: "function", function: { name: "weather", arguments: '{"city":"Paris"}' } }
    ]);
    const toolMsg = body.messages[2]!;
    expect(toolMsg.role).toBe("tool");
    expect(toolMsg.tool_call_id).toBe("tu1");
    expect(toolMsg.content).toBe('{"temperature":21}');
  });
});

describe("OpenAICompatibleProviderAdapter", () => {
  it.each([undefined, 20000])(
    "uses max_completion_tokens for OpenAI reasoning complete and stream with budget %s",
    async (maxTokens) => {
      for (const model of ["o1", "o3", "o3-mini", "o4-mini", "openai/o3", "react-agent"]) {
        const { port, calls } = recordingPort(textCompletion());
        const adapter = new OpenAICompatibleProviderAdapter({
          provider: "openai",
          baseUrl: "http://unused",
          defaultModel: "o3",
          port
        });
        const req = baseRequest({ provider: "openai", model, maxTokens });
        await adapter.complete(req);
        for await (const chunk of adapter.stream(req)) {
          expect(chunk).toBeDefined();
        }
        expect(calls).toHaveLength(2);
        for (const body of calls) {
          expect(body).toHaveProperty("max_completion_tokens", maxTokens ?? 16000);
          expect(body).not.toHaveProperty("max_tokens");
        }
      }
    }
  );

  it("preserves max_tokens on other OpenAI-compatible providers", () => {
    for (const maxTokens of [undefined, 20000]) {
      const body = buildRequestBody(baseRequest({ model: "openai/o3", maxTokens }), "o3");
      expect(body.max_tokens).toBe(maxTokens ?? 16000);
      expect(body).not.toHaveProperty("max_completion_tokens");
    }
  });

  it.each([
    {
      usage: { prompt_tokens_details: { cached_tokens: 7, cache_write_tokens: 12 } },
      expected: { cacheReadTokens: 7, cacheWriteTokens: 12 }
    },
    { usage: { cache_creation_input_tokens: 19 }, expected: { cacheWriteTokens: 19 } },
    {
      usage: { prompt_tokens_details: { cache_write_tokens: 0 }, cache_creation_input_tokens: 19 },
      expected: { cacheWriteTokens: 0 }
    },
    { usage: {}, expected: {} }
  ])(
    "preserves reported cache counts, zero and absence: $expected",
    async ({ usage, expected }) => {
      const { port } = recordingPort({
        choices: [],
        usage: { prompt_tokens: 20, completion_tokens: 3, ...usage }
      });
      const result = await new OpenAICompatibleProviderAdapter({
        provider: "openai",
        baseUrl: "http://unused",
        defaultModel: "gpt-4o",
        port
      }).complete(baseRequest());
      expect(result.usage).toEqual({ promptTokens: 20, completionTokens: 3, ...expected });
    }
  );

  it("maps a text-only completion to LLMResponse (no toolCalls, usage + stopReason)", async () => {
    const { port } = recordingPort(textCompletion());
    const adapter = new OpenAICompatibleProviderAdapter({
      baseUrl: "https://api.mistral.ai/v1",
      defaultModel: "mistral-small-latest",
      port
    });

    const result = await adapter.complete(baseRequest());

    expect(result.content).toBe("Bonjour.");
    expect(result.toolCalls).toBeUndefined();
    expect(result.stopReason).toBe("stop");
    expect(result.usage).toEqual({ promptTokens: 11, completionTokens: 4 });
    expect(result.provider).toBe("mistral");
    expect(result.model).toBe("mistral-small-latest");
  });

  it("parses tool_calls into structured toolCalls (id/name/JSON-parsed input)", async () => {
    const { port } = recordingPort(
      textCompletion({
        choices: [
          {
            message: {
              content: null,
              tool_calls: [
                {
                  id: "call_1",
                  type: "function",
                  function: { name: "search", arguments: '{"query":"ailu"}' }
                }
              ]
            },
            finish_reason: "tool_calls"
          }
        ]
      })
    );
    const adapter = new OpenAICompatibleProviderAdapter({
      baseUrl: "https://api.mistral.ai/v1",
      defaultModel: "mistral-small-latest",
      port
    });

    const result = await adapter.complete(baseRequest());

    expect(result.content).toBe("");
    expect(result.stopReason).toBe("tool_calls");
    expect(result.toolCalls).toEqual([{ id: "call_1", name: "search", input: { query: "ailu" } }]);
  });

  it("throws LLMProviderError with status when the port reports a non-2xx", async () => {
    const port: OpenAICompatibleTransportPort = {
      async send() {
        throw new LLMProviderError(401);
      }
    };
    const adapter = new OpenAICompatibleProviderAdapter({
      baseUrl: "https://api.mistral.ai/v1",
      defaultModel: "mistral-small-latest",
      port
    });

    await expect(adapter.complete(baseRequest())).rejects.toMatchObject({
      name: "LLMProviderError",
      status: 401
    });
  });

  describe("default fetch port", () => {
    afterEach(() => {
      vi.unstubAllGlobals();
    });

    it.each([
      ["a trailing line feed", "sk-fake-AAA\n"],
      ["a leading line feed", "\nsk-fake-AAA"],
      ["spaces, a tab and CRLF around it", " \tsk-fake-AAA\r\n "]
    ])("accepts an API key with %s and sends it trimmed", async (_name, apiKey) => {
      let sent: unknown;
      // Read the header as the adapter built it: `Headers` would do the trimming itself.
      vi.stubGlobal("fetch", async (_url: unknown, init: { headers: Record<string, string> }) => {
        sent = init.headers.authorization;
        return new Response(null, { status: 401 });
      });

      const error: unknown = await OpenAICompatibleProviderAdapter.mistral(apiKey)
        .complete(baseRequest())
        .catch((e: unknown) => e);

      expect(error).toBeInstanceOf(LLMProviderError);
      expect(sent).toBe("Bearer sk-fake-AAA");
    });

    it.each([
      ["an internal line feed", "sk-fake-AAA\nzzmarkerzz"],
      ["an internal CRLF", "sk-fake-AAA\r\nzzmarkerzz"],
      ["a NUL", "sk-fake-AAA\u0000zzmarkerzz"],
      ["a DEL", "sk-fake-AAA\u007fzzmarkerzz"]
    ])("rejects an API key with %s at construction, without quoting it", (_name, apiKey) => {
      let error: unknown;
      try {
        OpenAICompatibleProviderAdapter.mistral(apiKey);
      } catch (e) {
        error = e;
      }

      expect(error).toBeInstanceOf(LLMInvalidApiKeyError);
      expect((error as Error).message).toBe("LLM API key contains a control character.");
      const seen = String(error) + inspect(error, { showHidden: true, depth: null });
      expect(seen).not.toContain("sk-fake");
      expect(seen).not.toContain("zzmarkerzz");
    });

    it("checks a key with a long run of inner whitespace in linear time", () => {
      const apiKey = `sk-fake${"\t".repeat(100_000)}x`;
      const started = performance.now();

      expect(() => OpenAICompatibleProviderAdapter.mistral(apiKey)).toThrow(LLMInvalidApiKeyError);

      expect(performance.now() - started).toBeLessThan(500);
    });

    it("keeps only the status of a non-2xx response", async () => {
      const marker = "synthetic-upstream-body";
      vi.stubGlobal("fetch", async () => new Response(marker, { status: 401 }));
      const adapter = new OpenAICompatibleProviderAdapter({
        baseUrl: "https://provider.invalid/v1",
        defaultModel: "mistral-small-latest"
      });

      const error: unknown = await adapter.complete(baseRequest()).catch((e: unknown) => e);

      expect(error).toBeInstanceOf(LLMProviderError);
      expect(error).toHaveProperty("status", 401);
      expect(error).not.toHaveProperty("body");
      // JSON.stringify skips message, cause and non-enumerable properties.
      const e = error as LLMProviderError;
      const deep = { showHidden: true, depth: null };
      const surfaces = [
        String(e),
        e.message,
        inspect(e.cause, deep),
        ...Object.getOwnPropertyNames(e).map((key) => inspect(Reflect.get(e, key), deep))
      ];
      for (const surface of surfaces) {
        expect(surface).not.toContain(marker);
      }
    });

    it("keeps only the status of a 2xx response that is not JSON", async () => {
      const marker = "synthetic-upstream-body";
      vi.stubGlobal("fetch", async () => new Response(marker, { status: 200 }));
      const adapter = new OpenAICompatibleProviderAdapter({
        baseUrl: "https://provider.invalid/v1",
        defaultModel: "mistral-small-latest"
      });

      const error: unknown = await adapter.complete(baseRequest()).catch((e: unknown) => e);

      // A JSON.parse error quotes only the first characters of the body.
      expect(inspect(error, { showHidden: true, depth: null })).not.toContain(marker.slice(0, 9));
      expect(error).toBeInstanceOf(LLMProviderError);
      expect(error).toHaveProperty("status", 200);
    });

    it("cancels the unread body of a non-2xx response", async () => {
      let cancelled = false;
      const body = new ReadableStream({
        cancel() {
          cancelled = true;
        }
      });
      vi.stubGlobal("fetch", async () => new Response(body, { status: 401 }));
      const adapter = new OpenAICompatibleProviderAdapter({
        baseUrl: "https://provider.invalid/v1",
        defaultModel: "mistral-small-latest"
      });

      await expect(adapter.complete(baseRequest())).rejects.toBeInstanceOf(LLMProviderError);

      expect(cancelled).toBe(true);
    });
  });

  it("routes through DefaultLLMGateway on provider 'mistral'", async () => {
    const { port, calls } = recordingPort(textCompletion());
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new OpenAICompatibleProviderAdapter({
        baseUrl: "https://api.mistral.ai/v1",
        defaultModel: "mistral-small-latest",
        port
      })
    );

    const result = await gateway.complete(baseRequest());

    expect(calls).toHaveLength(1);
    expect(result.content).toBe("Bonjour.");
    expect(result.provider).toBe("mistral");
  });

  it("streams the completion text as a delta then a terminal chunk", async () => {
    const { port } = recordingPort(textCompletion());
    const adapter = new OpenAICompatibleProviderAdapter({
      baseUrl: "https://api.mistral.ai/v1",
      defaultModel: "mistral-small-latest",
      port
    });

    const chunks = [];
    for await (const chunk of adapter.stream(baseRequest())) {
      chunks.push(chunk);
    }

    expect(chunks.map((c) => c.delta).join("")).toBe("Bonjour.");
    expect(chunks.at(-1)?.done).toBe(true);
  });

  it(".mistral() sets the Mistral baseUrl, provider and a sensible default model", async () => {
    const { port, calls } = recordingPort(textCompletion());
    // Construct via the convenience ctor but inject the port so it stays offline.
    const adapter = OpenAICompatibleProviderAdapter.mistral("sk-test");
    // The default model is asserted via routing of a placeholder model id below.
    expect(adapter.provider).toBe("mistral");

    // Drive the default-model path through a port-injected adapter mirroring .mistral().
    const injected = new OpenAICompatibleProviderAdapter({
      provider: "mistral",
      baseUrl: "https://api.mistral.ai/v1",
      defaultModel: "mistral-small-latest",
      port
    });
    await injected.complete(baseRequest({ model: "claude-opus-4-8" }));
    expect(calls[0]?.model).toBe("mistral-small-latest");
  });

  it(".google() registers under 'google' via the Gemini OpenAI-compatible endpoint + default model", async () => {
    const adapter = OpenAICompatibleProviderAdapter.google("gm-test");
    expect(adapter.provider).toBe("google");

    const { port, calls } = recordingPort(textCompletion());
    const injected = new OpenAICompatibleProviderAdapter({
      provider: "google",
      baseUrl: "https://generativelanguage.googleapis.com/v1beta/openai",
      defaultModel: "gemini-2.5-flash",
      port
    });
    await injected.complete(baseRequest({ model: "react-agent" }));
    expect(calls[0]?.model).toBe("gemini-2.5-flash");
  });

  it(".openai() registers under 'openai' with the OpenAI baseUrl + default model", async () => {
    const adapter = OpenAICompatibleProviderAdapter.openai("sk-test");
    expect(adapter.provider).toBe("openai");

    const { port, calls } = recordingPort(textCompletion());
    const injected = new OpenAICompatibleProviderAdapter({
      provider: "openai",
      baseUrl: "https://api.openai.com/v1",
      defaultModel: "gpt-4o",
      port
    });
    await injected.complete(baseRequest({ model: "react-agent" }));
    expect(calls[0]?.model).toBe("gpt-4o");
  });

  it(".ollama() registers under 'mistral' and defaults to the local model", async () => {
    const adapter = OpenAICompatibleProviderAdapter.ollama();
    // Registers under the mistral key so it shares the gateway slot with Mistral cloud.
    expect(adapter.provider).toBe("mistral");

    const { port, calls } = recordingPort(textCompletion());
    const injected = new OpenAICompatibleProviderAdapter({
      provider: "mistral",
      baseUrl: "http://localhost:11434/v1",
      defaultModel: "mistral",
      port
    });
    await injected.complete(baseRequest({ model: "claude-opus-4-8" }));
    expect(calls[0]?.model).toBe("mistral");
  });
});

describe("buildRequestBody message mapping", () => {
  const build = (over?: Partial<LLMRequest>) =>
    buildRequestBody(baseRequest(over), "mistral-small-latest");

  it("emits no system message and no tools key for an empty system and an empty tool list", () => {
    const body = build({ system: "", tools: [] });

    expect(body.messages).toEqual([{ role: "user", content: "Hi" }]);
    expect(body).not.toHaveProperty("tools");
  });

  it("omits the description key of a tool that has none", () => {
    const body = build({ tools: [{ name: "ping", inputSchema: {} }] });

    expect(body.tools).toStrictEqual([
      { type: "function", function: { name: "ping", parameters: {} } }
    ]);
  });

  it("keeps a temperature of zero", () => {
    expect(build({ temperature: 0 }).temperature).toBe(0);
  });

  it.each(["mock", "mock-model", ""])(
    "routes the placeholder model %j onto the default",
    (model) => {
      expect(build({ model }).model).toBe("mistral-small-latest");
    }
  );

  it.each(["o3x", "o", "omni-moderation", "gpt-o3"])(
    "treats %s as a regular model for the OpenAI budget parameter",
    (model) => {
      const body = buildRequestBody(baseRequest({ provider: "openai", model }), "gpt-4o");

      expect(body.max_tokens).toBe(16000);
      expect(body).not.toHaveProperty("max_completion_tokens");
    }
  );

  it("keeps the role and joins the text blocks of a text-only block message", () => {
    const body = build({
      messages: [
        {
          role: "assistant",
          content: [
            { type: "text", text: "Hel" },
            { type: "text", text: "lo" }
          ]
        }
      ]
    });

    expect(body.messages).toEqual([{ role: "assistant", content: "Hello" }]);
  });

  it("keeps the assistant text beside its tool calls and defaults a missing input to {}", () => {
    const body = build({
      messages: [
        {
          role: "assistant",
          content: [
            { type: "text", text: "Je " },
            { type: "text", text: "regarde." },
            { type: "tool_use", id: "t1", name: "weather", input: undefined },
            { type: "tool_use", id: "t2", name: "time", input: { tz: "UTC" } }
          ]
        }
      ]
    });

    expect(body.messages).toEqual([
      {
        role: "assistant",
        content: "Je regarde.",
        tool_calls: [
          { id: "t1", type: "function", function: { name: "weather", arguments: "{}" } },
          { id: "t2", type: "function", function: { name: "time", arguments: '{"tz":"UTC"}' } }
        ]
      }
    ]);
  });

  it("turns tool results alone into one tool message each, with no extra message", () => {
    const body = build({
      messages: [
        {
          role: "user",
          content: [
            { type: "tool_result", toolUseId: "t1", content: "r1" },
            { type: "tool_result", toolUseId: "t2", content: "r2", isError: true }
          ]
        }
      ]
    });

    expect(body.messages).toEqual([
      { role: "tool", content: "r1", tool_call_id: "t1" },
      { role: "tool", content: "r2", tool_call_id: "t2" }
    ]);
  });

  it("keeps the text that comes with tool results, after the tool messages, under its own role", () => {
    const body = build({
      messages: [
        {
          role: "user",
          content: [
            { type: "text", text: "Merci." },
            { type: "tool_result", toolUseId: "t1", content: "r1" }
          ]
        }
      ]
    });

    expect(body.messages).toEqual([
      { role: "tool", content: "r1", tool_call_id: "t1" },
      { role: "user", content: "Merci." }
    ]);
  });

  it("emits tool results before the assistant message when a turn has both", () => {
    const body = build({
      messages: [
        {
          role: "assistant",
          content: [
            { type: "tool_result", toolUseId: "t1", content: "r1" },
            { type: "tool_use", id: "t2", name: "next", input: {} }
          ]
        }
      ]
    });

    expect(body.messages.map((m) => m.role)).toEqual(["tool", "assistant"]);
  });
});

describe("OpenAICompatibleProviderAdapter response mapping", () => {
  const adapterWith = (response: OpenAIChatResponse) =>
    new OpenAICompatibleProviderAdapter({
      baseUrl: "http://unused",
      defaultModel: "mistral-small-latest",
      port: recordingPort(response).port
    });

  it("returns an empty answer without tool calls or stop reason when there are no choices", async () => {
    const result = await adapterWith({ choices: [] }).complete(baseRequest());

    expect(result).toStrictEqual({
      content: "",
      usage: { promptTokens: 0, completionTokens: 0 },
      model: "mistral-small-latest",
      provider: "mistral"
    });
  });

  it("omits the stop reason when the provider sends null", async () => {
    const result = await adapterWith(
      textCompletion({ choices: [{ message: { content: "x" }, finish_reason: null }] })
    ).complete(baseRequest());

    expect(result).not.toHaveProperty("stopReason");
  });

  it("reports the model it resolved and the provider of the request", async () => {
    const result = await adapterWith(textCompletion()).complete(
      baseRequest({ provider: "google", model: "react-agent" })
    );

    expect(result.model).toBe("mistral-small-latest");
    expect(result.provider).toBe("google");
  });

  it.each([
    ["an empty string", ""],
    ["text that is not JSON", "not json"],
    ["a truncated object", '{"query":']
  ])("falls back to an empty input for tool arguments that are %s", async (_name, args) => {
    const result = await adapterWith(
      textCompletion({
        choices: [
          {
            message: {
              tool_calls: [{ id: "c1", function: { name: "search", arguments: args } }]
            }
          }
        ]
      })
    ).complete(baseRequest());

    expect(result.toolCalls).toEqual([{ id: "c1", name: "search", input: {} }]);
  });

  it("streams only the terminal chunk when the answer has no text", async () => {
    const adapter = adapterWith(textCompletion({ choices: [{ message: { content: null } }] }));

    const chunks = [];
    for await (const chunk of adapter.stream(baseRequest())) chunks.push(chunk);

    expect(chunks).toEqual([{ delta: "", done: true }]);
  });
});

describe("OpenAICompatibleProviderAdapter default fetch port wiring", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  type Sent = { url: string; init: RequestInit };

  const completion = () =>
    new Response(JSON.stringify(textCompletion()), {
      headers: { "content-type": "application/json" }
    });

  /** Stubs `fetch`; returns what the adapter sent. */
  const stubFetch = (response: () => Response = completion) => {
    const sent: Sent[] = [];
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      sent.push({ url, init });
      return response();
    });
    return sent;
  };
  const headersOf = (call: Sent | undefined) =>
    (call?.init.headers ?? {}) as Record<string, string>;
  const bodyOf = (call: Sent | undefined) =>
    JSON.parse(String(call?.init.body)) as OpenAIChatRequestBody;

  it.each([
    [
      "mistral",
      () => OpenAICompatibleProviderAdapter.mistral("k-1"),
      "https://api.mistral.ai/v1/chat/completions",
      "mistral-small-latest",
      "Bearer k-1"
    ],
    [
      "google",
      () => OpenAICompatibleProviderAdapter.google("k-2"),
      "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
      "gemini-2.5-flash",
      "Bearer k-2"
    ],
    [
      "ollama",
      () => OpenAICompatibleProviderAdapter.ollama(),
      "http://localhost:11434/v1/chat/completions",
      "mistral",
      undefined
    ]
  ])(
    ".%s() posts to its endpoint with its default model and its key",
    async (_name, build, url, model, authorization) => {
      const sent = stubFetch();

      await build().complete(baseRequest({ model: "react-agent" }));

      expect(sent).toHaveLength(1);
      expect(sent[0]?.url).toBe(url);
      expect(sent[0]?.init.method).toBe("POST");
      expect(headersOf(sent[0])["content-type"]).toBe("application/json");
      expect(headersOf(sent[0]).authorization).toBe(authorization);
      expect(bodyOf(sent[0]).model).toBe(model);
    }
  );

  // The default model of `.openai()` is not pinned: this adapter says gpt-4o and the Rust
  // OPENAI_DEFAULT_MODEL says gpt-4o-mini, so a test on it would freeze the gap.
  it(".openai() posts to the OpenAI endpoint with its key", async () => {
    const sent = stubFetch();

    await OpenAICompatibleProviderAdapter.openai("k-3").complete(baseRequest());

    expect(sent[0]?.url).toBe("https://api.openai.com/v1/chat/completions");
    expect(sent[0]?.init.method).toBe("POST");
    expect(headersOf(sent[0]).authorization).toBe("Bearer k-3");
  });

  it.each([
    [
      "mistral",
      () => OpenAICompatibleProviderAdapter.mistral("k", "custom-m"),
      "https://api.mistral.ai/v1/chat/completions"
    ],
    [
      "google",
      () => OpenAICompatibleProviderAdapter.google("k", "custom-m"),
      "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    ],
    [
      "openai",
      () => OpenAICompatibleProviderAdapter.openai("k", "custom-m"),
      "https://api.openai.com/v1/chat/completions"
    ]
  ])(".%s() uses the model it is given in place of its default", async (_name, build, url) => {
    const sent = stubFetch();

    await build().complete(baseRequest({ model: "react-agent" }));

    expect(sent[0]?.url).toBe(url);
    expect(bodyOf(sent[0]).model).toBe("custom-m");
  });

  it(".ollama() takes a model and a base URL, and strips one trailing slash", async () => {
    const sent = stubFetch();

    await OpenAICompatibleProviderAdapter.ollama("llama3", "http://gpu-host:9/v1/").complete(
      baseRequest({ model: "react-agent" })
    );

    expect(sent[0]?.url).toBe("http://gpu-host:9/v1/chat/completions");
    expect(bodyOf(sent[0]).model).toBe("llama3");
    expect(headersOf(sent[0])).not.toHaveProperty("authorization");
  });

  it("strips a single trailing slash from the base URL of a constructed adapter", async () => {
    const sent = stubFetch();

    for (const baseUrl of ["http://h/v1", "http://h/v1/"]) {
      await new OpenAICompatibleProviderAdapter({ baseUrl, defaultModel: "m" }).complete(
        baseRequest()
      );
    }

    expect(sent.map((call) => call.url)).toEqual([
      "http://h/v1/chat/completions",
      "http://h/v1/chat/completions"
    ]);
  });

  it("sends the request body the pure mapping builds", async () => {
    const sent = stubFetch();
    const req = baseRequest({ system: "S", temperature: 0.2, maxTokens: 77 });

    await new OpenAICompatibleProviderAdapter({ baseUrl: "http://h", defaultModel: "m" }).complete(
      req
    );

    expect(bodyOf(sent[0])).toEqual(buildRequestBody(req, "m"));
  });

  it.each([
    ["no key", undefined],
    ["an empty key", ""],
    ["a key that is only whitespace", " \t\r\n "]
  ])("sends no authorization header with %s", async (_name, apiKey) => {
    const sent = stubFetch();

    await OpenAICompatibleProviderAdapter.mistral(apiKey).complete(baseRequest());

    expect(headersOf(sent[0])).toEqual({ "content-type": "application/json" });
  });

  /** Nothing the caller can read on the error may echo the API key or the request URL. */
  const expectNoKeyOrUrl = (error: unknown, key: string) => {
    const e = error as Error;
    const surfaces = [
      String(e),
      e.message,
      inspect(e, { showHidden: true, depth: null }),
      ...Object.getOwnPropertyNames(e).map((name) =>
        inspect(Reflect.get(e, name), { showHidden: true, depth: null })
      )
    ];
    for (const surface of surfaces) {
      expect(surface).not.toContain(key);
      expect(surface).not.toContain("api.mistral.ai");
    }
  };

  it.each([400, 401, 404, 429, 500, 503])(
    "rejects a %i even when the body is a valid completion",
    async (status) => {
      stubFetch(
        () =>
          new Response(JSON.stringify(textCompletion()), {
            status,
            headers: { "content-type": "application/json" }
          })
      );

      const error: unknown = await OpenAICompatibleProviderAdapter.mistral("sk-fake-status-key")
        .complete(baseRequest())
        .catch((e: unknown) => e);

      expect(error).toBeInstanceOf(LLMProviderError);
      expect(error).toHaveProperty("status", status);
      expectNoKeyOrUrl(error, "sk-fake-status-key");
    }
  );

  it("rejects a 3xx that fetch did not follow instead of reading it as a completion", async () => {
    stubFetch(
      () =>
        new Response(JSON.stringify(textCompletion()), {
          status: 302,
          headers: { "content-type": "application/json" }
        })
    );

    const error: unknown = await OpenAICompatibleProviderAdapter.mistral("sk-fake-status-key")
      .complete(baseRequest())
      .catch((e: unknown) => e);

    expect(error).toBeInstanceOf(LLMProviderError);
    expect(error).toHaveProperty("status", 302);
    expectNoKeyOrUrl(error, "sk-fake-status-key");
  });

  it("accepts any 2xx with a JSON body", async () => {
    stubFetch(
      () =>
        new Response(JSON.stringify(textCompletion()), {
          status: 201,
          headers: { "content-type": "application/json" }
        })
    );

    const result = await OpenAICompatibleProviderAdapter.mistral("k").complete(baseRequest());

    expect(result.content).toBe("Bonjour.");
  });
});
