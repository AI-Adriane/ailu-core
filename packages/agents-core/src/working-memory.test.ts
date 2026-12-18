import { describe, expect, it } from "vitest";
import { DefaultLLMGateway, MockLLMProviderAdapter } from "../../llm-gateway/src/index.js";
import type { LLMRequest } from "../../llm-gateway/src/index.js";

import { compressShortTerm } from "./working-memory.js";

describe("working memory", () => {
  it("compresses old short-term messages when token limit exceeded", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new MockLLMProviderAdapter({
        provider: "openai",
        response: {
          content: "summary",
          usage: { promptTokens: 1, completionTokens: 1 },
          model: "mock",
          provider: "openai"
        }
      })
    );
    const compressed = await compressShortTerm(
      [
        { id: "1" as never, role: "human", content: "a".repeat(80), createdAt: new Date() },
        { id: "2" as never, role: "ai", content: "b".repeat(80), createdAt: new Date() },
        { id: "3" as never, role: "tool", content: "ok", toolCallId: "t1", createdAt: new Date() }
      ],
      gateway,
      20
    );
    expect(compressed.length).toBeGreaterThan(0);
    expect(compressed[0]?.role).toBe("system");
  });
});

describe("working memory token budget", () => {
  /** A gateway that always summarizes as "S" (one token) and records each request. */
  const summarizer = () => {
    const requests: LLMRequest[] = [];
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter({
      provider: "openai",
      complete: async (req: LLMRequest) => {
        requests.push(req);
        return { content: "S", usage: { promptTokens: 1, completionTokens: 1 }, model: "m", provider: "openai" };
      },
      stream: async function* () {
        yield { delta: "", done: true };
      }
    } as never);
    return { gateway, requests };
  };
  /** One message of `chars` characters: ceil(chars / 4) tokens, at least one. */
  const msg = (id: string, chars: number) =>
    ({ id: id as never, role: "human", content: "x".repeat(chars), createdAt: new Date() }) as const;
  const ids = (messages: Array<{ id: unknown }>) => messages.map((m) => String(m.id));

  it("returns the very same buffer, without a model call, when it fits the budget exactly", async () => {
    const { gateway, requests } = summarizer();
    const buffer = [msg("1", 4), msg("2", 4)];

    const result = await compressShortTerm(buffer, gateway, 2);

    expect(result).toBe(buffer);
    expect(requests).toHaveLength(0);
  });

  it("rounds each message up to whole tokens when estimating", async () => {
    const { gateway, requests } = summarizer();

    // 5 chars → 2 tokens, 2 chars → 1 token: 3 > 2, so the older message gets summarized.
    const result = await compressShortTerm([msg("1", 5), msg("2", 2)], gateway, 2);

    expect(requests).toHaveLength(1);
    expect(ids(result).slice(1)).toEqual(["2"]);
    expect(result[0]).toMatchObject({ role: "system", content: "S" });
  });

  it("keeps the newest half rounded down and summarizes only the rest, in the compressor prompt", async () => {
    const { gateway, requests } = summarizer();

    const result = await compressShortTerm([msg("1", 8), msg("2", 8), msg("3", 8)], gateway, 4);

    expect(ids(result).slice(1)).toEqual(["3"]);
    expect(requests[0]).toMatchObject({ provider: "openai", model: "working-memory-compressor" });
    expect(requests[0]?.messages).toEqual([
      {
        role: "user",
        content: `Summarize briefly:\n${JSON.stringify([
          { role: "human", content: "x".repeat(8) },
          { role: "human", content: "x".repeat(8) }
        ])}`
      }
    ]);
  });

  it("keeps the summary and the kept tail untouched when together they exactly fit the budget", async () => {
    const { gateway } = summarizer();

    // 4 tokens > 3; summary (1) + newest message (2) = 3, which fits.
    const result = await compressShortTerm([msg("1", 8), msg("2", 8)], gateway, 3);

    expect(result).toHaveLength(2);
    expect(ids(result).slice(1)).toEqual(["2"]);
  });

  it("truncates to the newest floor(maxTokens / 4) messages when the summary still does not fit", async () => {
    const { gateway } = summarizer();

    // 12 tokens > 5; summary (1) + two kept (3 each) = 7 > 5; tail = floor(5 / 4) = 1.
    const result = await compressShortTerm(
      [msg("1", 12), msg("2", 12), msg("3", 12), msg("4", 12)],
      gateway,
      5
    );

    expect(ids(result)).toEqual(["4"]);
  });
});

