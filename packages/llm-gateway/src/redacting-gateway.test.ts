import { describe, expect, it } from "vitest";

import type { LLMGateway, LLMProviderAdapter } from "./interfaces.js";
import { MockLLMProviderAdapter } from "./mock-adapter.js";
import { noopPiiRedactor, RedactingLLMGateway, type PiiRedactor } from "./redacting-gateway.js";
import type { LLMRequest, LLMResponse, LLMStreamChunk } from "./types.js";

const request = (text: string): LLMRequest => ({
  provider: "openai",
  model: "gpt-test",
  messages: [{ role: "user", content: text }]
});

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

/** Replaces `secret` by a token on the way out and puts it back on the way in. */
const tokenRedactor = (events: string[]): PiiRedactor => ({
  async redactRequest(req) {
    events.push("redact");
    return {
      ...req,
      messages: req.messages.map((m) => ({
        ...m,
        content: typeof m.content === "string" ? m.content.replace("secret", "<TOKEN>") : m.content
      }))
    };
  },
  hydrateResponse(res) {
    events.push("hydrate");
    return { ...res, content: res.content.replace("<TOKEN>", "secret") };
  }
});

/** An inner gateway that records the request it receives. */
const innerGateway = (events: string[]) => {
  const requests: LLMRequest[] = [];
  const adapters: LLMProviderAdapter[] = [];
  const inner: LLMGateway = {
    async complete(req) {
      events.push("inner");
      requests.push(req);
      return reply(`echo ${String(req.messages[0]?.content)}`);
    },
    async *stream(req) {
      events.push("inner");
      requests.push(req);
      yield { delta: String(req.messages[0]?.content), done: false };
      yield { delta: "", done: true };
    },
    registerAdapter(adapter) {
      adapters.push(adapter);
    }
  };
  return { inner, requests, adapters };
};

describe("RedactingLLMGateway", () => {
  it("redacts the request before the provider sees it and hydrates the answer after", async () => {
    const events: string[] = [];
    const { inner, requests } = innerGateway(events);
    const gateway = new RedactingLLMGateway(inner, tokenRedactor(events));

    const result = await gateway.complete(request("my secret"));

    expect(requests[0]?.messages[0]?.content).toBe("my <TOKEN>");
    expect(result.content).toBe("echo my secret");
    expect(events).toEqual(["redact", "inner", "hydrate"]);
  });

  it("redacts a streamed request before the provider sees it and passes the chunks through", async () => {
    const events: string[] = [];
    const { inner, requests } = innerGateway(events);
    const gateway = new RedactingLLMGateway(inner, tokenRedactor(events));

    const chunks = await drain(gateway.stream(request("my secret")));

    expect(requests[0]?.messages[0]?.content).toBe("my <TOKEN>");
    // Streaming is not re-hydrated: the chunks are the provider's, unchanged.
    expect(chunks).toEqual([
      { delta: "my <TOKEN>", done: false },
      { delta: "", done: true }
    ]);
    expect(events).toEqual(["redact", "inner"]);
  });

  it("waits for an asynchronous redactor and an asynchronous hydrator", async () => {
    const { inner, requests } = innerGateway([]);
    const gateway = new RedactingLLMGateway(inner, {
      redactRequest: async (req) => {
        await Promise.resolve();
        return { ...req, messages: [{ role: "user", content: "redacted" }] };
      },
      hydrateResponse: async (res) => {
        await Promise.resolve();
        return { ...res, content: "hydrated" };
      }
    });

    expect((await gateway.complete(request("raw"))).content).toBe("hydrated");
    expect(requests[0]?.messages[0]?.content).toBe("redacted");
  });

  it("forwards adapter registration to the wrapped gateway", () => {
    const { inner, adapters } = innerGateway([]);
    const adapter = new MockLLMProviderAdapter({ provider: "openai" });

    new RedactingLLMGateway(inner).registerAdapter(adapter);

    expect(adapters).toEqual([adapter]);
  });

  it("changes nothing with the default no-op redactor", async () => {
    const { inner, requests } = innerGateway([]);
    const gateway = new RedactingLLMGateway(inner);
    const req = request("my secret");

    const result = await gateway.complete(req);

    expect(requests[0]).toBe(req);
    expect(result).toEqual(reply("echo my secret"));
    expect(await drain(gateway.stream(req))).toEqual([
      { delta: "my secret", done: false },
      { delta: "", done: true }
    ]);
    expect(requests[1]).toBe(req);
  });
});

describe("noopPiiRedactor", () => {
  it("returns the very request and response it is given", () => {
    const req = request("x");
    const res = reply("y");

    expect(noopPiiRedactor.redactRequest(req)).toBe(req);
    expect(noopPiiRedactor.hydrateResponse(res)).toBe(res);
  });
});
