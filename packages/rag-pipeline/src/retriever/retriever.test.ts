import { describe, expect, it } from "vitest";

import { RunnableLambda } from "../../../runnable/src/runnable-lambda.js";
import type { EmbeddingsAdapter } from "../embeddings/embeddings-adapter.js";
import type { Chunk, RetrievalResult } from "../types.js";
import type { VectorStore } from "../vector-store/vector-store.js";
import { InMemoryVectorStore } from "../vector-store/in-memory-vector-store.js";
import { Retriever } from "./retriever.js";

/** Embeds "x" to [1, 0] and "y" to [0, 1]; records every batch it is asked to embed. */
const axisEmbeddings = () => {
  const calls: string[][] = [];
  const adapter: EmbeddingsAdapter = {
    embed: async (texts) => {
      calls.push([...texts]);
      return texts.map((text) => (text === "y" ? [0, 1] : [1, 0]));
    }
  };
  return { adapter, calls };
};

const chunk = (id: string, embedding: number[]): Chunk => ({
  id,
  sourceId: "doc",
  chunkIndex: 0,
  content: id,
  metadata: {},
  embedding
});

const storeWith = async (chunks: Chunk[]): Promise<InMemoryVectorStore> => {
  const store = new InMemoryVectorStore();
  await store.upsert(chunks);
  return store;
};

const ids = (results: RetrievalResult[]): string[] => results.map((entry) => entry.chunk.id);

describe("Retriever", () => {
  it("embeds the query alone and searches the store with its vector", async () => {
    const { adapter, calls } = axisEmbeddings();
    const store = await storeWith([chunk("on-x", [1, 0]), chunk("on-y", [0, 1])]);
    const results = await new Retriever(store, adapter, 1).invoke("y");
    expect(calls).toEqual([["y"]]);
    expect(ids(results)).toEqual(["on-y"]);
  });

  it("returns at most topK results", async () => {
    const { adapter } = axisEmbeddings();
    const store = await storeWith([
      chunk("a", [1, 0]),
      chunk("b", [1, 0.1]),
      chunk("c", [1, 0.2]),
      chunk("d", [1, 0.3])
    ]);
    expect(ids(await new Retriever(store, adapter, 3).invoke("x"))).toEqual(["a", "b", "c"]);
  });

  it("returns 5 results by default", async () => {
    const { adapter } = axisEmbeddings();
    const store = await storeWith(
      ["a", "b", "c", "d", "e", "f", "g"].map((id, index) => chunk(id, [1, index]))
    );
    expect(ids(await new Retriever(store, adapter).invoke("x"))).toEqual(["a", "b", "c", "d", "e"]);
  });

  it("returns nothing, without searching, when the embedder produces no vector", async () => {
    let searched = false;
    const store: VectorStore = {
      upsert: async () => {},
      search: async () => {
        searched = true;
        return [];
      }
    };
    const empty: EmbeddingsAdapter = { embed: async () => [] };
    expect(await new Retriever(store, empty, 3).invoke("x")).toEqual([]);
    expect(searched).toBe(false);
  });

  it("streams the invoke result as a single item", async () => {
    const { adapter } = axisEmbeddings();
    const retriever = new Retriever(await storeWith([chunk("a", [1, 0])]), adapter, 3);
    const items: RetrievalResult[][] = [];
    for await (const item of retriever.stream("x")) {
      items.push(item);
    }
    expect(items).toHaveLength(1);
    expect(items[0]).toEqual(await retriever.invoke("x"));
    expect(ids(items[0] ?? [])).toEqual(["a"]);
  });

  it("batches queries and keeps their order", async () => {
    const { adapter } = axisEmbeddings();
    const store = await storeWith([chunk("on-x", [1, 0]), chunk("on-y", [0, 1])]);
    const batches = await new Retriever(store, adapter, 1).batch(["y", "x", "x"]);
    expect(batches.map(ids)).toEqual([["on-y"], ["on-x"], ["on-x"]]);
  });

  it("pipes its results into the next runnable", async () => {
    const { adapter } = axisEmbeddings();
    const retriever = new Retriever(await storeWith([chunk("a", [1, 0])]), adapter, 3);
    const piped = retriever.pipe(
      new RunnableLambda<RetrievalResult[], string>(async (results) => ids(results).join(","))
    );
    expect(await piped.invoke("x")).toBe("a");
  });

  it("retries a failing embedding up to the policy and then succeeds", async () => {
    let attempts = 0;
    const flaky: EmbeddingsAdapter = {
      embed: async () => {
        attempts += 1;
        if (attempts < 3) {
          throw new Error("embedding backend unavailable");
        }
        return [[1, 0]];
      }
    };
    const retriever = new Retriever(await storeWith([chunk("a", [1, 0])]), flaky, 3);
    expect(ids(await retriever.withRetry({ maxAttempts: 3 }).invoke("x"))).toEqual(["a"]);
    expect(attempts).toBe(3);
  });

  it("falls back to the next runnable when the retriever fails", async () => {
    const failing: EmbeddingsAdapter = {
      embed: async () => {
        throw new Error("embedding backend unavailable");
      }
    };
    const backup = new Retriever(
      await storeWith([chunk("from-backup", [1, 0])]),
      axisEmbeddings().adapter,
      3
    );
    const retriever = new Retriever(new InMemoryVectorStore(), failing, 3);
    expect(ids(await retriever.withFallbacks([backup]).invoke("x"))).toEqual(["from-backup"]);
  });
});
