import { describe, expect, it } from "vitest";

import { MockEmbeddingsAdapter } from "./mock-embeddings-adapter.js";

describe("MockEmbeddingsAdapter", () => {
  it("counts characters into four buckets by char code modulo 4", async () => {
    // 'a'=97 -> 1, 'b'=98 -> 2, 'c'=99 -> 3, 'd'=100 -> 0
    const [vector] = await new MockEmbeddingsAdapter().embed(["aabcdd"]);
    expect(vector).toEqual([2, 2, 1, 1]);
  });

  it("returns a zero vector of four dimensions for an empty text", async () => {
    expect(await new MockEmbeddingsAdapter().embed([""])).toEqual([[0, 0, 0, 0]]);
  });

  it("returns one vector per text, in input order", async () => {
    expect(await new MockEmbeddingsAdapter().embed(["a", "b", ""])).toEqual([
      [0, 1, 0, 0],
      [0, 0, 1, 0],
      [0, 0, 0, 0]
    ]);
  });
});
