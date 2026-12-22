import { describe, expect, it } from "vitest";

import { InMemorySearchProvider } from "./in-memory.js";
import type { SearchDocument } from "./types.js";

const doc = (
  over: Partial<SearchDocument> & Pick<SearchDocument, "type" | "id">
): SearchDocument => ({
  tenantId: "t1",
  title: "",
  text: "",
  href: "/x",
  ...over
});

describe("InMemorySearchProvider", () => {
  it("ranks title matches above body-only matches", async () => {
    const p = new InMemorySearchProvider();
    await p.index([
      doc({ type: "graph", id: "g1", title: "Refund approval flow", text: "handles money" }),
      doc({ type: "graph", id: "g2", title: "Onboarding", text: "a refund step somewhere" })
    ]);

    const hits = await p.search("refund", { tenantId: "t1" });

    expect(hits.map((h) => h.id)).toEqual(["g1", "g2"]);
    expect(hits[0]!.score).toBeGreaterThan(hits[1]!.score);
  });

  it("returns a tenant's own docs plus global (tenantId null) docs, never another tenant's", async () => {
    const p = new InMemorySearchProvider();
    await p.index([
      doc({ type: "graph", id: "mine", tenantId: "t1", title: "alpha graph" }),
      doc({ type: "agent", id: "global", tenantId: null, title: "alpha agent" }),
      doc({ type: "graph", id: "theirs", tenantId: "t2", title: "alpha secret" })
    ]);

    const ids = (await p.search("alpha", { tenantId: "t1" })).map((h) => h.id).sort();

    expect(ids).toEqual(["global", "mine"]);
  });

  it("honours the type filter and the limit", async () => {
    const p = new InMemorySearchProvider();
    await p.index([
      doc({ type: "graph", id: "g", title: "report graph" }),
      doc({ type: "kb", id: "k", title: "report doc" }),
      doc({ type: "agent", id: "a", title: "report agent" })
    ]);

    const onlyKb = await p.search("report", { tenantId: "t1", types: ["kb"] });
    expect(onlyKb.map((h) => h.type)).toEqual(["kb"]);

    const capped = await p.search("report", { tenantId: "t1", limit: 2 });
    expect(capped).toHaveLength(2);
  });

  it("upserts by (type,id) and removes", async () => {
    const p = new InMemorySearchProvider();
    await p.index([doc({ type: "graph", id: "g1", title: "old name" })]);
    await p.index([doc({ type: "graph", id: "g1", title: "new shiny name" })]);

    expect(await p.search("shiny", { tenantId: "t1" })).toHaveLength(1);
    expect(await p.search("old", { tenantId: "t1" })).toHaveLength(0);

    await p.remove("graph", "g1");
    expect(await p.search("shiny", { tenantId: "t1" })).toHaveLength(0);
  });

  it("returns nothing for a blank query", async () => {
    const p = new InMemorySearchProvider();
    await p.index([doc({ type: "graph", id: "g1", title: "anything" })]);
    expect(await p.search("   ", { tenantId: "t1" })).toEqual([]);
  });

  describe("tokenisation", () => {
    it("ignores one-character query words but keeps two-character ones", async () => {
      const p = new InMemorySearchProvider();
      await p.index([doc({ type: "graph", id: "g1", title: "go lang", text: "a b c" })]);

      expect(await p.search("a", { tenantId: "t1" })).toEqual([]);
      expect(await p.search("go", { tenantId: "t1" })).toHaveLength(1);
    });

    it("matches case-insensitively in the query, the title and the body", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "title", title: "Refund Flow" }),
        doc({ type: "graph", id: "body", title: "Other", text: "A REFUND Step" })
      ]);

      const hits = await p.search("REFUND", { tenantId: "t1" });

      expect(hits.map((h) => h.id)).toEqual(["title", "body"]);
    });

    it("does not count a repeated query word twice", async () => {
      const p = new InMemorySearchProvider();
      await p.index([doc({ type: "graph", id: "g1", title: "refund" })]);

      const once = await p.search("refund", { tenantId: "t1" });
      const twice = await p.search("refund refund", { tenantId: "t1" });

      expect(twice[0]!.score).toBe(once[0]!.score);
    });

    it("splits the query on punctuation and keeps digits inside words", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "beta", title: "beta only" }),
        doc({ type: "graph", id: "gpt3", title: "gpt3 notes" }),
        doc({ type: "graph", id: "gpt4", title: "gpt4 notes" })
      ]);

      const split = await p.search("alpha-beta", { tenantId: "t1" });
      expect(split.map((h) => h.id)).toEqual(["beta"]);

      const digits = await p.search("gpt4", { tenantId: "t1" });
      expect(digits.map((h) => h.id)).toEqual(["gpt4"]);
    });
  });

  describe("ranking", () => {
    it("ranks one title match above two body matches", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "title", title: "Zulu alpha" }),
        doc({ type: "graph", id: "body", title: "Aardvark", text: "alpha and beta" })
      ]);

      const hits = await p.search("alpha beta", { tenantId: "t1" });

      expect(hits.map((h) => h.id)).toEqual(["title", "body"]);
    });

    it("ranks a title-and-body match above a title-only match", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "title-only", title: "Aardvark alpha" }),
        doc({ type: "graph", id: "both", title: "Zulu alpha", text: "alpha again" })
      ]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits.map((h) => h.id)).toEqual(["both", "title-only"]);
    });

    it("orders equal scores by title, whatever the indexing order", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "z", title: "beta alpha" }),
        doc({ type: "graph", id: "y", title: "gamma alpha" }),
        doc({ type: "graph", id: "x", title: "alpha alpha" })
      ]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits.map((h) => h.id)).toEqual(["x", "z", "y"]);
    });
  });

  describe("scoping and limits", () => {
    it("treats an empty type list as no type filter", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "g", title: "report graph" }),
        doc({ type: "kb", id: "k", title: "report doc" })
      ]);

      const hits = await p.search("report", { tenantId: "t1", types: [] });

      expect(hits).toHaveLength(2);
    });

    it("returns at most 10 hits by default and none for a zero limit", async () => {
      const p = new InMemorySearchProvider();
      await p.index(
        Array.from({ length: 12 }, (_, i) =>
          doc({ type: "graph", id: `g${i}`, title: `report ${i}` })
        )
      );

      expect(await p.search("report", { tenantId: "t1" })).toHaveLength(10);
      expect(await p.search("report", { tenantId: "t1", limit: 0 })).toEqual([]);
    });
  });

  describe("hits", () => {
    it("carries the document's identity fields", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({
          type: "kb",
          id: "docs:intro",
          tenantId: "t1",
          namespace: "docs",
          title: "Intro",
          text: "welcome",
          href: "/sources?ns=docs"
        })
      ]);

      const hits = await p.search("welcome", { tenantId: "t1" });

      expect(hits).toHaveLength(1);
      expect(hits[0]).toMatchObject({
        type: "kb",
        id: "docs:intro",
        tenantId: "t1",
        namespace: "docs",
        title: "Intro",
        snippet: "welcome",
        href: "/sources?ns=docs"
      });
    });

    it("reports a global document with a null tenant", async () => {
      const p = new InMemorySearchProvider();
      await p.index([doc({ type: "agent", id: "a", tenantId: null, title: "planner" })]);

      const hits = await p.search("planner", { tenantId: "t1" });

      expect(hits[0]!.tenantId).toBeNull();
    });
  });

  describe("snippets", () => {
    const filler = (n: number): string => "-".repeat(n);

    it("excerpts the body, not the title, when the body matches", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({
          type: "graph",
          id: "g1",
          title: "Refund flow",
          text: "customers can request a refund here"
        })
      ]);

      const hits = await p.search("refund", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe("customers can request a refund here");
    });

    it.each([
      ["empty", ""],
      ["whitespace only", " \t\n"],
      ["unrelated", "Onboarding steps for new users"],
      ["unrelated and exactly 160 characters long", filler(160)],
      ["unrelated and longer than 160 characters", filler(161)]
    ])("falls back to the title when the body is %s", async (_, text) => {
      const p = new InMemorySearchProvider();
      await p.index([doc({ type: "graph", id: "g1", title: "Refund flow", text })]);

      const hits = await p.search("refund", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe("Refund flow");
    });

    it("collapses whitespace and trims the excerpt", async () => {
      const p = new InMemorySearchProvider();
      await p.index([doc({ type: "graph", id: "g1", title: "x", text: "\n  refund \t\n me  \n" })]);

      const hits = await p.search("refund", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe("refund me");
    });

    it("starts the excerpt 40 characters before the match and marks both cut ends", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(100)}alpha${filler(295)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(60, 220)}…`);
    });

    it("does not mark a start cut when the match is within 40 characters of the start", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(10)}alpha${filler(385)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`${text.slice(0, 160)}…`);
    });

    it("does not mark an end cut when the excerpt reaches the end of the body", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(100)}alpha${filler(115)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(60)}`);
    });

    it("centres on a match whose case differs from the query", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(100)}ALPHA${filler(295)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(60, 220)}…`);
    });

    it("marks a start cut as soon as the excerpt starts after the first character", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(41)}alpha${filler(354)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(1, 161)}…`);
    });

    it("marks an end cut when a single character is left out", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(100)}alpha${filler(116)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(60, 220)}…`);
    });

    it("centres on the earliest matching word, whatever the query order", async () => {
      const p = new InMemorySearchProvider();
      const text = `alpha${filler(295)}zeta${filler(5)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "x", text })]);

      const hits = await p.search("zeta alpha", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`${text.slice(0, 160)}…`);
    });

    it("ignores query words absent from the body when centring", async () => {
      const p = new InMemorySearchProvider();
      const text = `${filler(200)}alpha${filler(100)}`;
      await p.index([doc({ type: "graph", id: "g1", title: "missing", text })]);

      const hits = await p.search("alpha missing", { tenantId: "t1" });

      expect(hits[0]!.snippet).toBe(`…${text.slice(160, 305)}`);
    });
  });

  describe("remove", () => {
    it("removes only the document of the given type", async () => {
      const p = new InMemorySearchProvider();
      await p.index([
        doc({ type: "graph", id: "x", title: "shared graph" }),
        doc({ type: "kb", id: "x", title: "shared doc" })
      ]);

      await p.remove("kb", "x");

      const hits = await p.search("shared", { tenantId: "t1" });
      expect(hits.map((h) => h.type)).toEqual(["graph"]);
    });

    it("ignores a missing id", async () => {
      const p = new InMemorySearchProvider();

      await expect(p.remove("graph", "nope")).resolves.toBeUndefined();
    });
  });
});
