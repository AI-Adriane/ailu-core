import { describe, expect, it } from "vitest";

import type { LLMGateway } from "../../../llm-gateway/src/interfaces.js";
import type { LLMRequest, LLMResponse } from "../../../llm-gateway/src/types.js";
import type { Chunk, RetrievalResult } from "../types.js";
import { LLMReranker } from "./llm-reranker.js";

const chunk = (id: string, content: string): Chunk => ({
  id,
  sourceId: "doc",
  chunkIndex: 0,
  content,
  metadata: { tag: id }
});

const result = (id: string, content: string, score: number): RetrievalResult => ({
  chunk: chunk(id, content),
  score
});

/** Gateway stub: answers each request with the reply registered for the chunk text it carries. */
const stubGateway = (replies: Record<string, string>) => {
  const requests: LLMRequest[] = [];
  const gateway: LLMGateway = {
    complete: async (req): Promise<LLMResponse> => {
      requests.push(req);
      const text = String(req.messages[0]?.content ?? "");
      const key = Object.keys(replies).find((candidate) => text.endsWith(`Text: ${candidate}`));
      return {
        content: key === undefined ? "" : (replies[key] ?? ""),
        usage: { promptTokens: 0, completionTokens: 0 },
        model: req.model,
        provider: req.provider
      };
    },
    stream: () => {
      throw new Error("stream is not used by the reranker");
    },
    registerAdapter: () => {}
  };
  return { gateway, requests };
};

describe("LLMReranker", () => {
  it("returns an empty list without calling the gateway when there is nothing to rerank", async () => {
    const { gateway, requests } = stubGateway({});
    expect(await new LLMReranker(gateway).rerank("q", [], 3)).toEqual([]);
    expect(requests).toHaveLength(0);
  });

  it("sends one user message per result carrying the query and the chunk text", async () => {
    const { gateway, requests } = stubGateway({ "first text": "0.5", "second text": "0.4" });
    await new LLMReranker(gateway).rerank(
      "my query",
      [result("a", "first text", 0), result("b", "second text", 0)],
      2
    );
    expect(requests).toHaveLength(2);
    for (const request of requests) {
      expect(request.provider).toBe("openai");
      expect(request.model).toBe("mock-reranker");
      expect(request.messages).toHaveLength(1);
      expect(request.messages[0]?.role).toBe("user");
    }
    expect(requests.map((request) => request.messages[0]?.content)).toEqual([
      "Score relevance from 0 to 1.\nQuery: my query\nText: first text",
      "Score relevance from 0 to 1.\nQuery: my query\nText: second text"
    ]);
  });

  it("replaces each score with the number the model replied, keeping the rest of the result", async () => {
    const { gateway } = stubGateway({ one: "0.25", two: "0.75" });
    const ranked = await new LLMReranker(gateway).rerank(
      "q",
      [result("a", "one", 0.9), result("b", "two", 0.1)],
      2
    );
    expect(ranked).toEqual([
      { chunk: chunk("b", "two"), score: 0.75 },
      { chunk: chunk("a", "one"), score: 0.25 }
    ]);
  });

  it("reads the leading number of a reply that has trailing words", async () => {
    const { gateway } = stubGateway({ one: "0.9 very relevant", two: "0.2" });
    const ranked = await new LLMReranker(gateway).rerank(
      "q",
      [result("a", "one", 0), result("b", "two", 0.5)],
      2
    );
    expect(ranked.map((entry) => [entry.chunk.id, entry.score])).toEqual([
      ["a", 0.9],
      ["b", 0.2]
    ]);
  });

  it.each([
    ["words", "not a score"],
    ["an empty reply", ""],
    ["a non finite number", "Infinity"]
  ])("keeps the previous score when the reply is %s", async (_label, reply) => {
    const { gateway } = stubGateway({ one: reply });
    const [only] = await new LLMReranker(gateway).rerank("q", [result("a", "one", 0.42)], 1);
    expect(only?.score).toBe(0.42);
  });

  it("orders results by descending score", async () => {
    const { gateway } = stubGateway({ low: "0.1", high: "0.9", mid: "0.5" });
    const ranked = await new LLMReranker(gateway).rerank(
      "q",
      [result("l", "low", 0), result("h", "high", 0), result("m", "mid", 0)],
      3
    );
    expect(ranked.map((entry) => entry.chunk.id)).toEqual(["h", "m", "l"]);
  });

  it("keeps only the topK best results", async () => {
    const { gateway } = stubGateway({ low: "0.1", high: "0.9", mid: "0.5" });
    const ranked = await new LLMReranker(gateway).rerank(
      "q",
      [result("l", "low", 0), result("h", "high", 0), result("m", "mid", 0)],
      2
    );
    expect(ranked.map((entry) => entry.chunk.id)).toEqual(["h", "m"]);
  });

  it.each([0, -1])("returns no result when topK is %i", async (topK) => {
    const { gateway } = stubGateway({ low: "0.1", high: "0.9", mid: "0.5" });
    const ranked = await new LLMReranker(gateway).rerank(
      "q",
      [result("l", "low", 0), result("h", "high", 0), result("m", "mid", 0)],
      topK
    );
    expect(ranked).toEqual([]);
  });
});
