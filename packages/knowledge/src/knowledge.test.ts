import { describe, expect, it } from "vitest";

import {
  buildEdges,
  buildGraph,
  cosineSimilarity,
  InMemoryKnowledgeStore,
  neighbors,
  resolveTargetId,
  type KbDocument,
  type KbGraphEdge
} from "./index.js";

const doc = (id: string, ns: string, type: string, title?: string): KbDocument => ({
  id,
  namespace: ns,
  content: `content of ${id}`,
  type,
  ...(title !== undefined ? { title } : {}),
  createdAt: "2026-01-01T00:00:00Z"
});

describe("@ailu-ai/knowledge — pure ops", () => {
  it("resolveTargetId strips a leading slash and namespaces", () => {
    expect(resolveTargetId("kb", "/a/b.md")).toBe("kb:a/b.md");
    expect(resolveTargetId("kb", "rel.md")).toBe("kb:rel.md");
  });

  it("buildEdges turns links into references + typed relations, deduped", () => {
    const edges = buildEdges(
      "kb",
      "kb:src.md",
      ["/a.md", "a.md"],
      [{ type: "depends-on", target: "/b.md" }]
    );
    expect(edges).toEqual([
      { from: "kb:src.md", to: "kb:a.md", type: "references" },
      { from: "kb:src.md", to: "kb:b.md", type: "depends-on" }
    ]);
  });

  it("buildGraph projects documents to nodes", () => {
    const graph = buildGraph(
      [doc("a", "kb", "note", "Alpha"), doc("b", "kb", "doc")],
      [{ from: "a", to: "b", type: "references" }]
    );
    expect(graph.nodes).toHaveLength(2);
    expect(graph.nodes[0]?.title).toBe("Alpha");
    expect(graph.edges).toHaveLength(1);
  });

  it("neighbors does a depth-limited BFS", () => {
    const graph = {
      nodes: ["a", "b", "c", "d"].map((id) => ({ id, type: "n" })),
      edges: [
        { from: "a", to: "b", type: "r" },
        { from: "b", to: "c", type: "r" },
        { from: "c", to: "d", type: "r" }
      ]
    };
    expect(neighbors(graph, "a", 1).nodes.map((n) => n.id).sort()).toEqual(["a", "b"]);
    expect(neighbors(graph, "a", 2).nodes.map((n) => n.id).sort()).toEqual(["a", "b", "c"]);
  });

  it("cosineSimilarity scores aligned vectors higher", () => {
    expect(cosineSimilarity([1, 0], [1, 0])).toBeCloseTo(1);
    expect(cosineSimilarity([1, 0], [0, 1])).toBeCloseTo(0);
    expect(cosineSimilarity([1, 2], [1])).toBe(0);
  });
});

describe("@ailu-ai/knowledge — InMemoryKnowledgeStore", () => {
  it("ranks search by cosine similarity", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("refunds", "kb", "note", "Refunds"), [1, 0]);
    await store.putDocument(doc("weather", "kb", "note", "Weather"), [0, 1]);
    const hits = await store.search("kb", [1, 0.1], 2);
    expect(hits[0]?.id).toBe("refunds");
    expect(hits[0]!.score).toBeGreaterThan(hits[1]!.score);
  });

  it("builds the graph and depth-limited neighbors from stored docs + relations", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("kb:a.md", "kb", "note", "A"), [1]);
    await store.putDocument(doc("kb:b.md", "kb", "note", "B"), [1]);
    await store.setRelations("kb", "kb:a.md", buildEdges("kb", "kb:a.md", ["/b.md"], []));

    const graph = await store.graph("kb");
    expect(graph.nodes).toHaveLength(2);
    expect(graph.edges).toEqual([{ from: "kb:a.md", to: "kb:b.md", type: "references" }]);

    const nbrs = await store.neighbors("kb", "kb:a.md", 1);
    expect(nbrs.nodes).toHaveLength(2);
  });

  it("setRelations replaces a document's prior outgoing edges", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.setRelations("kb", "x", buildEdges("kb", "x", ["/a.md"], []));
    await store.setRelations("kb", "x", buildEdges("kb", "x", ["/b.md"], []));
    const edges = await store.listRelations("kb");
    expect(edges).toEqual([{ from: "x", to: "kb:b.md", type: "references" }]);
  });
});

describe("@ailu-ai/knowledge — graph contracts", () => {
  it("buildEdges keeps a link and a typed relation that point at the same target", () => {
    const edges = buildEdges(
      "kb",
      "kb:src.md",
      ["/a.md"],
      [{ type: "depends-on", target: "/a.md" }]
    );
    expect(edges).toEqual([
      { from: "kb:src.md", to: "kb:a.md", type: "references" },
      { from: "kb:src.md", to: "kb:a.md", type: "depends-on" }
    ]);
  });

  it("buildEdges de-duplicates a repeated typed relation but not a different type", () => {
    const edges = buildEdges(
      "kb",
      "kb:src.md",
      [],
      [
        { type: "depends-on", target: "/a.md" },
        { type: "depends-on", target: "a.md" },
        { type: "supersedes", target: "a.md" }
      ]
    );
    expect(edges.map((edge) => edge.type)).toEqual(["depends-on", "supersedes"]);
  });

  it("buildGraph omits the title of an untitled document and keeps each node type", () => {
    const graph = buildGraph([doc("a", "kb", "note"), doc("b", "kb", "runbook", "Beta")], []);
    expect(graph.nodes).toStrictEqual([
      { id: "a", type: "note" },
      { id: "b", type: "runbook", title: "Beta" }
    ]);
  });

  it("buildGraph returns its own copy of the edge list", () => {
    const edges: KbGraphEdge[] = [{ from: "a", to: "b", type: "r" }];
    const graph = buildGraph([], edges);
    edges.push({ from: "b", to: "c", type: "r" });
    expect(graph.edges).toEqual([{ from: "a", to: "b", type: "r" }]);
  });

  it("neighbors keeps only the edges whose two ends are both reached", () => {
    const graph = {
      nodes: ["a", "b", "c", "z"].map((id) => ({ id, type: "n" })),
      edges: [
        { from: "a", to: "b", type: "r" },
        { from: "b", to: "c", type: "r" },
        { from: "z", to: "a", type: "r" }
      ]
    };
    // b -> c leaves the depth-1 frontier and z -> a enters it from outside: both are dropped.
    expect(neighbors(graph, "a", 1).edges).toEqual([{ from: "a", to: "b", type: "r" }]);
  });

  // neighbors must stop as soon as a level adds no node, and must not revisit a reached node.
  // A finite depth cannot show either: the result is the same. So the depth is huge, the healthy
  // code returns at once, and a regression loops for seconds, which the explicit timeout turns
  // into a quick failure. The depth stays finite because a synchronous loop cannot be interrupted.
  it("neighbors does not requeue a node it already reached, even for a huge depth", () => {
    const graph = {
      nodes: ["a", "b", "c"].map((id) => ({ id, type: "n" })),
      edges: [
        { from: "a", to: "b", type: "r" },
        { from: "b", to: "a", type: "r" }
      ]
    };
    const sub = neighbors(graph, "a", 100_000_000);
    expect(sub.nodes.map((n) => n.id)).toEqual(["a", "b"]);
    expect(sub.edges).toHaveLength(2);
  }, 1000);

  it("neighbors stops once a level adds no node, even for a huge depth", () => {
    const graph = {
      nodes: ["a", "b"].map((id) => ({ id, type: "n" })),
      edges: [{ from: "a", to: "b", type: "r" }]
    };
    const sub = neighbors(graph, "a", 2_000_000_000);
    expect(sub.nodes.map((n) => n.id)).toEqual(["a", "b"]);
    expect(sub.edges).toHaveLength(1);
  }, 1000);

  it("neighbors follows every outgoing edge of a node", () => {
    const graph = {
      nodes: ["a", "b", "c", "d"].map((id) => ({ id, type: "n" })),
      edges: [
        { from: "a", to: "b", type: "r" },
        { from: "a", to: "c", type: "r" },
        { from: "a", to: "d", type: "r" }
      ]
    };
    const sub = neighbors(graph, "a", 1);
    expect(sub.nodes.map((n) => n.id)).toEqual(["a", "b", "c", "d"]);
    expect(sub.edges).toHaveLength(3);
  });
});

describe("@ailu-ai/knowledge — cosineSimilarity values", () => {
  it("is scale invariant and uses the magnitude of both vectors", () => {
    expect(cosineSimilarity([3, 4], [3, 4])).toBeCloseTo(1);
    expect(cosineSimilarity([1, 0], [3, 0])).toBeCloseTo(1);
    expect(cosineSimilarity([1, 2], [2, 1])).toBeCloseTo(0.8);
  });

  it("returns 0 when only one of the vectors is the zero vector", () => {
    expect(cosineSimilarity([0, 0], [1, 0])).toBe(0);
    expect(cosineSimilarity([1, 0], [0, 0])).toBe(0);
  });
});

describe("@ailu-ai/knowledge — InMemoryKnowledgeStore scoping", () => {
  it("keeps documents that share an id in different namespaces apart", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument({ ...doc("x", "one", "note"), content: "first" }, [1]);
    await store.putDocument({ ...doc("x", "two", "note"), content: "second" }, [1]);

    expect((await store.getDocument("one", "x"))?.content).toBe("first");
    expect((await store.getDocument("two", "x"))?.content).toBe("second");
    expect((await store.listDocuments("one")).map((d) => d.content)).toEqual(["first"]);
    expect(await store.getDocument("one", "y")).toBeUndefined();
    expect(await store.getDocument("three", "x")).toBeUndefined();
  });

  it("replaces both the document and its embedding when an id is put again", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument({ ...doc("x", "kb", "note"), content: "old" }, [1, 0]);
    await store.putDocument(doc("y", "kb", "note"), [0, 1]);
    await store.putDocument({ ...doc("x", "kb", "note"), content: "new" }, [0, 1]);

    expect((await store.listDocuments("kb")).map((d) => d.content)).toEqual([
      "new",
      "content of y"
    ]);
    const hits = await store.search("kb", [1, 0], 2);
    expect(hits.map((h) => h.score)).toEqual([0, 0]);
    expect((await store.search("kb", [0, 1], 2)).map((h) => h.id)).toEqual(["x", "y"]);
  });

  it("scopes relations by namespace when replacing and when reading", async () => {
    const store = new InMemoryKnowledgeStore();
    const edge = { from: "x", to: "t", type: "r" };
    await store.setRelations("one", "x", [edge]);
    await store.setRelations("two", "x", [edge]);

    expect(await store.listRelations("one")).toEqual([edge]);
    expect(await store.listRelations("two")).toEqual([edge]);

    await store.setRelations("two", "x", []);
    expect(await store.listRelations("one")).toEqual([edge]);
    expect(await store.listRelations("two")).toEqual([]);
  });

  it("setRelations leaves the edges of other documents in place and appends in order", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.setRelations("kb", "a", [{ from: "a", to: "1", type: "r" }]);
    await store.setRelations("kb", "b", [
      { from: "b", to: "2", type: "r" },
      { from: "b", to: "3", type: "r" }
    ]);
    expect((await store.listRelations("kb")).map((e) => `${e.from}>${e.to}`)).toEqual([
      "a>1",
      "b>2",
      "b>3"
    ]);
  });

  it("setRelations de-duplicates repeated edges and keeps edges that differ in one field", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.setRelations("kb", "a", [
      { from: "a", to: "t", type: "r" },
      { from: "a", to: "t", type: "r" },
      // Same concatenation of from/type/to as the next edge, but a different edge.
      { from: "a", to: "d", type: "bc" },
      { from: "ab", to: "d", type: "c" }
    ]);
    expect((await store.listRelations("kb")).map((e) => `${e.from}|${e.type}|${e.to}`)).toEqual([
      "a|r|t",
      "a|bc|d",
      "ab|c|d"
    ]);
  });
});

describe("@ailu-ai/knowledge — InMemoryKnowledgeStore search and traversal", () => {
  it("returns at most k hits carrying the document fields and the score", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("a", "kb", "note", "Alpha"), [1, 0]);
    await store.putDocument(doc("b", "kb", "runbook"), [1, 1]);
    await store.putDocument(doc("c", "kb", "note"), [0, 1]);

    const one = await store.search("kb", [1, 0], 1);
    expect(one).toStrictEqual([
      { id: "a", content: "content of a", score: 1, type: "note", title: "Alpha" }
    ]);

    const two = await store.search("kb", [1, 0], 2);
    expect(two).toHaveLength(2);
    expect(two[1]).toStrictEqual({
      id: "b",
      content: "content of b",
      score: expect.closeTo(Math.SQRT1_2),
      type: "runbook"
    });
  });

  it.each([
    { k: -1, ids: [] },
    { k: 0, ids: [] },
    { k: 1.9, ids: ["near"] },
    { k: NaN, ids: [] },
    { k: 10, ids: ["near", "mid", "far"] }
  ])("limits ranked search hits for k = $k", async ({ k, ids }) => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("far", "kb", "note"), [0, 1]);
    await store.putDocument(doc("mid", "kb", "note"), [1, 1]);
    await store.putDocument(doc("near", "kb", "note"), [1, 0]);

    const hits = await store.search("kb", [1, 0], k);
    expect(hits.map((h) => h.id)).toEqual(ids);
  });

  it("ranks hits best first whatever the insertion order", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("far", "kb", "note"), [0, 1]);
    await store.putDocument(doc("mid", "kb", "note"), [1, 1]);
    await store.putDocument(doc("near", "kb", "note"), [1, 0]);
    const hits = await store.search("kb", [1, 0], 3);
    expect(hits.map((h) => h.id)).toEqual(["near", "mid", "far"]);
    expect(hits.map((h) => h.score)).toEqual([1, expect.closeTo(Math.SQRT1_2), 0]);
  });

  it("ranks NaN scores last before limiting hits", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("nan", "kb", "note"), [NaN, 0]);
    await store.putDocument(doc("mid", "kb", "note"), [1, 1]);
    await store.putDocument(doc("high", "kb", "note"), [1, 0]);

    expect((await store.search("kb", [1, 0], 1)).map((h) => h.id)).toEqual(["high"]);
    const hits = await store.search("kb", [1, 0], 3);
    expect(hits.map((h) => h.id)).toEqual(["high", "mid", "nan"]);
    expect(hits[2]?.score).toBeNaN();
  });

  it("keeps insertion order for ties among negative and NaN scores", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("z", "kb", "note"), [-1]);
    await store.putDocument(doc("nan1", "kb", "note"), [NaN]);
    await store.putDocument(doc("a", "kb", "note"), [-1]);
    await store.putDocument(doc("nan2", "kb", "note"), [NaN]);

    const hits = await store.search("kb", [1], 4);
    expect(hits.map((h) => h.id)).toEqual(["z", "a", "nan1", "nan2"]);
  });

  it("keeps insertion order between hits with the same score", async () => {
    const store = new InMemoryKnowledgeStore();
    for (const id of ["a", "b", "c", "d"]) {
      await store.putDocument(doc(id, "kb", "note"), [1, 0]);
    }
    expect((await store.search("kb", [1, 0], 4)).map((h) => h.id)).toEqual(["a", "b", "c", "d"]);
  });

  it("searches only the asked namespace", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("a", "one", "note"), [1, 0]);
    await store.putDocument(doc("b", "two", "note"), [1, 0]);
    expect((await store.search("one", [1, 0], 5)).map((h) => h.id)).toEqual(["a"]);
  });

  it("neighbors on the store honours the depth it is given", async () => {
    const store = new InMemoryKnowledgeStore();
    for (const id of ["a", "b", "c"]) {
      await store.putDocument(doc(id, "kb", "note"), [1]);
    }
    await store.setRelations("kb", "a", [{ from: "a", to: "b", type: "r" }]);
    await store.setRelations("kb", "b", [{ from: "b", to: "c", type: "r" }]);

    expect((await store.neighbors("kb", "a", 1)).nodes.map((n) => n.id)).toEqual(["a", "b"]);
    expect((await store.neighbors("kb", "a", 2)).nodes.map((n) => n.id)).toEqual(["a", "b", "c"]);
  });

  it("graph reads the relations of its own namespace", async () => {
    const store = new InMemoryKnowledgeStore();
    await store.putDocument(doc("a", "one", "note"), [1]);
    await store.setRelations("one", "a", [{ from: "a", to: "b", type: "r" }]);
    await store.setRelations("two", "a", [{ from: "a", to: "z", type: "r" }]);
    expect((await store.graph("one")).edges).toEqual([{ from: "a", to: "b", type: "r" }]);
  });
});
