import { describe, expect, it } from "vitest";

import { MockLLMProviderAdapter } from "./mock-adapter.js";
import type { LLMResponse, LLMStreamChunk } from "./types.js";

const reply = (content: string): LLMResponse => ({
  content,
  usage: { promptTokens: 1, completionTokens: 1 },
  model: "m",
  provider: "openai"
});

const drain = async (chunks: AsyncIterable<LLMStreamChunk>): Promise<LLMStreamChunk[]> => {
  const seen: LLMStreamChunk[] = [];
  for await (const chunk of chunks) seen.push(chunk);
  return seen;
};

describe("MockLLMProviderAdapter", () => {
  it("exposes the provider it was built for", () => {
    expect(new MockLLMProviderAdapter({ provider: "anthropic" }).provider).toBe("anthropic");
  });

  it("answers with a fixed mock response, tagged with its provider, when given none", async () => {
    const adapter = new MockLLMProviderAdapter({ provider: "google" });

    expect(await adapter.complete()).toEqual({
      content: "mock-response",
      usage: { promptTokens: 1, completionTokens: 1 },
      model: "mock-model",
      provider: "google"
    });
  });

  it("repeats a single response on every call", async () => {
    const adapter = new MockLLMProviderAdapter({ provider: "openai", response: reply("only") });

    expect((await adapter.complete()).content).toBe("only");
    expect((await adapter.complete()).content).toBe("only");
    expect((await adapter.complete()).content).toBe("only");
  });

  it("replays scripted responses in order, one per call, then repeats the last", async () => {
    const adapter = new MockLLMProviderAdapter({
      provider: "openai",
      responses: [reply("one"), reply("two"), reply("three")]
    });

    const seen: string[] = [];
    for (let call = 0; call < 5; call++) seen.push((await adapter.complete()).content);

    expect(seen).toEqual(["one", "two", "three", "three", "three"]);
  });

  it("prefers the scripted responses over a single response", async () => {
    const adapter = new MockLLMProviderAdapter({
      provider: "openai",
      response: reply("single"),
      responses: [reply("scripted")]
    });

    expect((await adapter.complete()).content).toBe("scripted");
  });

  it("streams one terminal mock chunk by default", async () => {
    expect(await drain(new MockLLMProviderAdapter({ provider: "openai" }).stream())).toEqual([
      { delta: "mock-response", done: true }
    ]);
  });

  it("streams the scripted chunks in order, every time", async () => {
    const chunks = [
      { delta: "a", done: false },
      { delta: "b", done: true }
    ];
    const adapter = new MockLLMProviderAdapter({ provider: "openai", chunks });

    expect(await drain(adapter.stream())).toEqual(chunks);
    expect(await drain(adapter.stream())).toEqual(chunks);
  });
});
