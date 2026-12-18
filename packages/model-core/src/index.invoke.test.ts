import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  API_KEY_ENV_ALLOWLIST_ENV,
  MissingProviderKeyError,
  model,
  NoProviderInEnvError,
  openaiCompatible
} from "./index.js";

// The only mocked seam is the native engine (the napi addon `Model.invoke()` loads): nothing
// leaves the process, and the test reads the request and provider keys the SDK puts on the wire.
const { llmComplete } = vi.hoisted(() => ({ llmComplete: vi.fn() }));
vi.mock("node:module", async (importOriginal) => ({
  ...(await importOriginal<typeof import("node:module")>()),
  createRequire: () => (id: string) => {
    if (id === "@ailu-ai/napi") return { llmComplete };
    throw new Error(`unexpected require: ${id}`);
  }
}));

const OPENAI_KEY = "synthetic-openai-key-0001";
const ENDPOINT_KEY = "synthetic-endpoint-key-0002";
const ENDPOINT_URL = "https://models.synthetic.example/v1";
const RESPONSE = {
  content: '{"ok":true}',
  usage: { promptTokens: 3, completionTokens: 5 },
  model: "m-resolved",
  provider: "openai"
};

const PROVIDER_VARS = [
  "ANTHROPIC_API_KEY",
  "OPENAI_API_KEY",
  "GEMINI_API_KEY",
  "GOOGLE_API_KEY",
  "MISTRAL_API_KEY",
  "OPENROUTER_API_KEY",
  "MINIMAX_API_KEY",
  "HF_TOKEN",
  "HUGGINGFACE_API_KEY",
  "AILU_LLM_MOCK",
  API_KEY_ENV_ALLOWLIST_ENV
];

const wire = (): { request: Record<string, unknown>; keys: Record<string, string> } => {
  expect(llmComplete).toHaveBeenCalledTimes(1);
  const [requestJson, keysJson] = llmComplete.mock.calls[0] as [string, string];
  return { request: JSON.parse(requestJson), keys: JSON.parse(keysJson) };
};

describe("Model.invoke() over the native seam", () => {
  beforeEach(() => {
    llmComplete.mockReset().mockResolvedValue(JSON.stringify(RESPONSE));
    for (const name of PROVIDER_VARS) vi.stubEnv(name, undefined);
    vi.stubEnv("OPENAI_API_KEY", OPENAI_KEY);
  });
  afterEach(() => vi.unstubAllEnvs());

  it("sends a string as one user message, and returns the engine's response", async () => {
    const response = await model.openai("gpt-4o").invoke("hello");
    const { request, keys } = wire();
    expect(request.messages).toEqual([{ role: "user", content: "hello" }]);
    expect(request.provider).toBe("openai");
    expect(request.model).toBe("gpt-4o");
    expect(keys).toEqual({ openai: OPENAI_KEY });
    expect(response).toEqual(RESPONSE);
  });

  it("sends a message list as given", async () => {
    const messages = [
      { role: "system", content: "be brief" },
      { role: "user", content: "hi" },
      { role: "assistant", content: "hello" },
      { role: "user", content: "again" }
    ] as const;
    await model.openai("gpt-4o").invoke([...messages]);
    expect(wire().request.messages).toEqual(messages);
  });

  it("keeps the key off the request: it travels only in the key map", async () => {
    await model.openai("gpt-4o").invoke("hello");
    expect(String(llmComplete.mock.calls[0]?.[0])).not.toContain(OPENAI_KEY);
  });

  it("leaves the model empty for the engine to resolve when the spec names none", async () => {
    await model.openai.fast.invoke("hello");
    const { request } = wire();
    expect(request.model).toBe("");
    expect(request).not.toHaveProperty("baseUrl");
  });

  it("forwards maxTokens and temperature, each under its own name", async () => {
    await model.openai("gpt-4o").invoke("hello", { maxTokens: 123, temperature: 0.25 });
    const { request } = wire();
    expect(request.maxTokens).toBe(123);
    expect(request.temperature).toBe(0.25);
  });

  it("forwards a temperature of 0 and omits options that were not given", async () => {
    await model.openai("gpt-4o").invoke("hello", { temperature: 0 });
    const { request } = wire();
    expect(request.temperature).toBe(0);
    expect(request).not.toHaveProperty("maxTokens");
    expect(request).not.toHaveProperty("responseFormat");
  });

  it("a provider-less model takes the provider whose key is set", async () => {
    vi.stubEnv("OPENAI_API_KEY", undefined);
    vi.stubEnv("MISTRAL_API_KEY", "synthetic-mistral-key-0003");
    await model.invoke("hello");
    const { request, keys } = wire();
    expect(request.provider).toBe("mistral");
    expect(request.model).toBe("");
    expect(keys).toEqual({ mistral: "synthetic-mistral-key-0003" });
  });

  it("a missing key rejects before the engine is called, naming the variable", async () => {
    vi.stubEnv("OPENAI_API_KEY", undefined);
    const failure = model.openai("gpt-4o").invoke("hello");
    await expect(failure).rejects.toBeInstanceOf(MissingProviderKeyError);
    await expect(failure).rejects.toMatchObject({ envVar: "OPENAI_API_KEY" });
    await expect(model.fast.invoke("hello")).rejects.toBeInstanceOf(NoProviderInEnvError);
    expect(llmComplete).not.toHaveBeenCalled();
  });

  it("a custom endpoint goes on the wire with only its own key", async () => {
    vi.stubEnv(API_KEY_ENV_ALLOWLIST_ENV, "SYNTHETIC_ENDPOINT_KEY");
    vi.stubEnv("SYNTHETIC_ENDPOINT_KEY", ENDPOINT_KEY);
    await openaiCompatible("m", {
      baseURL: ENDPOINT_URL,
      apiKeyEnv: "SYNTHETIC_ENDPOINT_KEY"
    }).invoke("hello");
    const { request, keys } = wire();
    expect(request.baseUrl).toBe(ENDPOINT_URL);
    expect(request.model).toBe("m");
    expect(keys).toEqual({ openai: ENDPOINT_KEY });
    expect(String(llmComplete.mock.calls[0]?.join(""))).not.toContain(OPENAI_KEY);
  });

  it("a keyless custom endpoint sends no key, even with the provider key set", async () => {
    await openaiCompatible("m", { baseURL: ENDPOINT_URL }).invoke("hello");
    const { request, keys } = wire();
    expect(request.baseUrl).toBe(ENDPOINT_URL);
    expect(keys).toEqual({});
  });

  describe(".output()", () => {
    const jsonSchema = { type: "object", properties: { ok: { type: "boolean" } } };

    it("sends the schema as strict structured output under its name, and parses the answer", async () => {
      const typed = model.openai("gpt-4o").output<{ ok: boolean }>({
        name: "Answer",
        jsonSchema,
        parse: (value) => value as { ok: boolean }
      });
      const response = await typed.invoke("question", { maxTokens: 50 });
      const { request } = wire();
      expect(request.responseFormat).toEqual({
        type: "jsonSchema",
        name: "Answer",
        schema: jsonSchema,
        strict: true
      });
      expect(request.maxTokens).toBe(50);
      expect(response.parsed).toEqual({ ok: true });
      expect(response.content).toBe(RESPONSE.content);
      expect(response.usage).toEqual(RESPONSE.usage);
    });

    it("names the schema `output` when it has no name", async () => {
      await model
        .openai("gpt-4o")
        .output({ jsonSchema, parse: (value) => value })
        .invoke("question");
      expect(wire().request.responseFormat).toMatchObject({ name: "output" });
    });

    it("hands parse the decoded JSON of the answer, not its text", async () => {
      const seen: unknown[] = [];
      await model
        .openai("gpt-4o")
        .output({ jsonSchema, parse: (value) => (seen.push(value), value) })
        .invoke("question");
      expect(seen).toEqual([{ ok: true }]);
    });
  });
});
