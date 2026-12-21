import { describe, expect, it } from "vitest";

import type { Chunk } from "../types.js";
import { InMemoryVectorStore } from "./in-memory-vector-store.js";

const chunk = (id: string, embedding?: number[]): Chunk => ({
  id,
  sourceId: "doc",
  chunkIndex: 0,
  content: id,
  metadata: {},
  ...(embedding === undefined ? {} : { embedding })
});

const scores = async (store: InMemoryVectorStore, query: number[], topK = 10) =>
  (await store.search(query, topK)).map((entry) => [entry.chunk.id, entry.score] as const);

describe("InMemoryVectorStore", () => {
  it("scores by cosine similarity, ignoring vector magnitude", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("same", [3, 0]), chunk("diag", [1, 1]), chunk("ortho", [0, 2])]);
    const [same, diag, ortho] = await store.search([2, 0], 3);
    expect(same?.chunk.id).toBe("same");
    expect(same?.score).toBeCloseTo(1, 10);
    expect(diag?.chunk.id).toBe("diag");
    expect(diag?.score).toBeCloseTo(Math.SQRT1_2, 10);
    expect(ortho?.chunk.id).toBe("ortho");
    expect(ortho?.score).toBeCloseTo(0, 10);
  });

  it("measures both vectors in full when the query is longer than the chunk embedding", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("short", [1])]);
    // dot = 1, |query| = sqrt(2), |chunk| = 1
    const [only] = await store.search([1, 1], 1);
    expect(only?.score).toBeCloseTo(Math.SQRT1_2, 10);
  });

  it("measures both vectors in full when the chunk embedding is longer than the query", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("long", [1, 1])]);
    const [only] = await store.search([1], 1);
    expect(only?.score).toBeCloseTo(Math.SQRT1_2, 10);
  });

  it.each([
    ["the query", [0, 0], [1, 0]],
    ["the chunk embedding", [1, 0], [0, 0]],
    ["both vectors", [0, 0], [0, 0]]
  ])("scores 0 when %s is the zero vector", async (_label, query, embedding) => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("c", embedding)]);
    expect(await scores(store, query)).toEqual([["c", 0]]);
  });

  it("scores a chunk without embedding as 0", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("bare"), chunk("empty", [])]);
    expect(await scores(store, [1, 2])).toEqual([
      ["bare", 0],
      ["empty", 0]
    ]);
  });

  it("orders results by descending score", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("far", [0, 1]), chunk("near", [1, 0.1]), chunk("mid", [1, 1])]);
    expect((await store.search([1, 0], 3)).map((entry) => entry.chunk.id)).toEqual([
      "near",
      "mid",
      "far"
    ]);
  });

  it("keeps insertion order between equal scores", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("a", [1, 0]), chunk("b", [2, 0]), chunk("c", [3, 0])]);
    expect((await store.search([1, 0], 3)).map((entry) => entry.chunk.id)).toEqual(["a", "b", "c"]);
  });

  it("returns at most topK results", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("a", [1, 0]), chunk("b", [0, 1]), chunk("c", [1, 1])]);
    expect(await store.search([1, 0], 2)).toHaveLength(2);
    expect(await store.search([1, 0], 10)).toHaveLength(3);
  });

  it.each([0, -1])("returns nothing when topK is %i", async (topK) => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("a", [1, 0]), chunk("b", [0, 1]), chunk("c", [1, 1])]);
    expect(await store.search([1, 0], topK)).toEqual([]);
  });

  it("replaces a chunk upserted again under the same id", async () => {
    const store = new InMemoryVectorStore();
    await store.upsert([chunk("a", [0, 1])]);
    await store.upsert([{ ...chunk("a", [1, 0]), content: "updated" }]);
    const results = await store.search([1, 0], 5);
    expect(results).toHaveLength(1);
    expect(results[0]?.chunk.content).toBe("updated");
    expect(results[0]?.score).toBeCloseTo(1, 10);
  });
});
