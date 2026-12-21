import { describe, expect, it, vi } from "vitest";

import type { Document } from "../types.js";
import { TokenSplitter } from "./token-splitter.js";

const doc = (content: string, extra: Partial<Document> = {}): Document => ({
  id: "d1",
  content,
  metadata: {},
  ...extra
});

const contents = (content: string, chunkSize: number, chunkOverlap = 0): string[] =>
  new TokenSplitter()
    .split(doc(content), { chunkSize, chunkOverlap })
    .map((chunk) => chunk.content);

describe("TokenSplitter", () => {
  it("cuts the tokens into consecutive windows of chunkSize", () => {
    expect(contents("a b c d e f g", 3)).toEqual(["a b c", "d e f", "g"]);
  });

  it("slides the window by chunkSize minus chunkOverlap", () => {
    expect(contents("a b c d e f g", 3, 1)).toEqual(["a b c", "c d e", "e f g"]);
  });

  it("stops at the window that reaches the last token", () => {
    expect(contents("a b c d e", 3, 1)).toEqual(["a b c", "c d e"]);
    expect(contents("a b c d e f", 3)).toEqual(["a b c", "d e f"]);
  });

  it("makes a single chunk when everything fits", () => {
    expect(contents("a b c", 10)).toEqual(["a b c"]);
  });

  it("splits on any whitespace and ignores leading and trailing whitespace", () => {
    expect(contents(" a\nb\tc  ", 3)).toEqual(["a b c"]);
    expect(contents(" a b c d ", 2)).toEqual(["a b", "c d"]);
  });

  it("treats a chunk size below 1 as 1", () => {
    expect(contents("a b c", 0)).toEqual(["a", "b", "c"]);
    expect(contents("a b c", -4)).toEqual(["a", "b", "c"]);
  });

  it("treats a negative overlap as no overlap", () => {
    expect(contents("a b c d", 2, -1)).toEqual(["a b", "c d"]);
  });

  it("still advances by one token when the overlap is not smaller than the chunk size", () => {
    // A split that never advances would loop forever: cap the slice calls so it fails instead.
    const realSlice = Array.prototype.slice;
    let calls = 0;
    const spy = vi.spyOn(Array.prototype, "slice").mockImplementation(function (
      this: unknown[],
      start?: number,
      end?: number
    ) {
      calls += 1;
      if (calls > 50) {
        throw new Error("splitter did not terminate");
      }
      return realSlice.call(this, start, end);
    });
    let result: string[];
    try {
      result = contents("a b c", 2, 5);
    } finally {
      spy.mockRestore();
    }
    expect(result).toEqual(["a b", "b c"]);
  }, 2000);

  it("returns no chunk for a document without tokens", () => {
    expect(contents("", 3)).toEqual([]);
    expect(contents(" \n\t ", 3)).toEqual([]);
  });

  it("numbers chunks from 0 and derives their ids and source from the document id", () => {
    const chunks = new TokenSplitter().split(doc("a b c d"), { chunkSize: 1, chunkOverlap: 0 });
    expect(
      chunks.map((chunk) => [chunk.chunkIndex, chunk.id, chunk.sourceId, chunk.content])
    ).toEqual([
      [0, "d1:chunk:0", "d1", "a"],
      [1, "d1:chunk:1", "d1", "b"],
      [2, "d1:chunk:2", "d1", "c"],
      [3, "d1:chunk:3", "d1", "d"]
    ]);
  });

  it("copies the document metadata onto every chunk", () => {
    const chunks = new TokenSplitter().split(doc("a b c", { metadata: { origin: "unit" } }), {
      chunkSize: 1,
      chunkOverlap: 0
    });
    expect(chunks).toHaveLength(3);
    for (const chunk of chunks) {
      expect(chunk.metadata).toEqual({ origin: "unit" });
    }
  });
});
