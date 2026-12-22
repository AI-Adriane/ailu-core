import { describe, expect, it } from "vitest";

import type { Document } from "../types.js";
import { RecursiveCharacterSplitter } from "./recursive-character-splitter.js";

const doc = (content: string, extra: Partial<Document> = {}): Document => ({
  id: "d1",
  content,
  metadata: {},
  ...extra
});

const contents = (content: string, chunkSize: number, chunkOverlap = 0): string[] =>
  new RecursiveCharacterSplitter()
    .split(doc(content), { chunkSize, chunkOverlap })
    .map((chunk) => chunk.content);

describe("RecursiveCharacterSplitter", () => {
  it("keeps sentences together, joined by a single space, while they fit the chunk size", () => {
    // "Alpha beta. Gamma delta." is exactly 24 characters long.
    expect(contents("Alpha beta.  Gamma delta.", 24)).toEqual(["Alpha beta. Gamma delta."]);
  });

  it("starts a new chunk when the next sentence would exceed the chunk size", () => {
    expect(contents("Alpha beta. Gamma delta.", 23)).toEqual(["Alpha beta.", "Gamma delta."]);
  });

  it("carries the last chunkOverlap characters of a chunk into the next one", () => {
    // "aaaa. bbbb." (11) fits; adding "cccc." (17) does not, so "bb." is carried over.
    expect(contents("aaaa. bbbb. cccc.", 11, 3)).toEqual(["aaaa. bbbb.", "bb. cccc."]);
  });

  it("carries no overlap, and no leading space, when chunkOverlap is 0", () => {
    expect(contents("aaaa. bbbb. cccc.", 11, 0)).toEqual(["aaaa. bbbb.", "cccc."]);
  });

  it("carries a chunk shorter than chunkOverlap whole into the next one", () => {
    // 10-character chunk, overlap 15: the whole chunk is carried, not a slice counted from its end.
    expect(contents("abcdefghi. klmnopqrst.", 20, 15)).toEqual([
      "abcdefghi.",
      "abcdefghi. klmnopqrst."
    ]);
  });

  it("does not split after a period that is not followed by whitespace", () => {
    expect(contents("Pi is 3.14 ok.", 6)).toEqual(["Pi is 3.14 ok."]);
  });

  it("keeps a document made of a single character", () => {
    expect(contents("a", 5)).toEqual(["a"]);
  });

  it("keeps a single sentence longer than the chunk size as one chunk", () => {
    expect(contents("abcdefghij. kl.", 3)).toEqual(["abcdefghij.", "kl."]);
  });

  it("splits sentences after a period, an exclamation mark and a question mark", () => {
    expect(contents("One! Two? Six. End", 4)).toEqual(["One!", "Two?", "Six.", "End"]);
  });

  it("splits on blank lines even without a sentence terminator", () => {
    expect(contents("para one\n\npara two", 8)).toEqual(["para one", "para two"]);
    expect(contents("para one\n\n\n\npara two", 8)).toEqual(["para one", "para two"]);
  });

  it("does not split on a single line break", () => {
    expect(contents("line a\nline b", 6)).toEqual(["line a\nline b"]);
  });

  it("trims sentences and drops empty ones", () => {
    expect(contents("  Alpha.  ", 50)).toEqual(["Alpha."]);
    expect(contents("para one \n\n para two", 8)).toEqual(["para one", "para two"]);
    expect(contents("\n\n\n", 50)).toEqual([]);
  });

  it("returns no chunk for an empty document", () => {
    expect(contents("", 10)).toEqual([]);
  });

  it("numbers chunks from 0 and derives their ids and source from the document id", () => {
    const chunks = new RecursiveCharacterSplitter().split(doc("One! Two? Six. End"), {
      chunkSize: 4,
      chunkOverlap: 0
    });
    expect(chunks.map((chunk) => [chunk.chunkIndex, chunk.id, chunk.sourceId])).toEqual([
      [0, "d1:chunk:0", "d1"],
      [1, "d1:chunk:1", "d1"],
      [2, "d1:chunk:2", "d1"],
      [3, "d1:chunk:3", "d1"]
    ]);
  });

  it("copies the document metadata onto every chunk, including the last one", () => {
    const chunks = new RecursiveCharacterSplitter().split(
      doc("One! Two? Six. End", { metadata: { origin: "unit" } }),
      { chunkSize: 4, chunkOverlap: 0 }
    );
    expect(chunks).toHaveLength(4);
    for (const chunk of chunks) {
      expect(chunk.metadata).toEqual({ origin: "unit" });
    }
  });
});
