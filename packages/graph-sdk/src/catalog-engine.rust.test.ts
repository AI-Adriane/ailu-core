import { describe, expect, it } from "vitest";

import { DEFAULT_TIER_TABLE } from "@ailu-ai/llm-gateway";

import {
  componentCatalog,
  prebuilt,
  prebuiltCatalog,
  runCatalogGraph,
  rustEngineAvailable,
  tierCatalog,
  type ComponentCatalogEntry,
  type GraphDefinition
} from "./index.js";

/**
 * The catalog is the metadata the API serves and the docs are generated from. These tests hold it
 * against what runs: the Rust engine builds every component from `{ kind, params }`, and the
 * prebuilt agents and tier table are the SDK's own public surfaces. The generated docs only detect
 * that the catalog changed; here the engine and the factories decide whether it is true.
 */

/** Every channel a sample below reads or writes; each starts out null. */
const CHANNELS = [
  "src",
  "dst",
  "ok",
  "errs",
  "conf",
  "pass",
  "status",
  "exp",
  "act",
  "ctx",
  "sys",
  "q",
  "store",
  "c1",
  "c2"
];

/** A valid value for every parameter name the catalog documents. */
const SAMPLE: Record<string, unknown> = {
  template: "Hi {{src}}",
  into: "dst",
  from: "src",
  okInto: "ok",
  errorsInto: "errs",
  requiredKeys: ["a"],
  expectType: "string",
  rules: [{ equals: "x", route: "r" }],
  defaultRoute: "d",
  query: "q",
  queryFrom: "q",
  k: 2,
  docs: [{ id: "1", content: "alpha" }],
  lowercase: true,
  stripHtml: true,
  collapseWhitespace: true,
  trim: true,
  by: "chars",
  size: 4,
  overlap: 1,
  delimiter: ",",
  header: true,
  fromChannels: ["c1", "c2"],
  dedupeBy: "id",
  key: "id",
  maxChars: 5,
  ellipsis: "…",
  pattern: "a",
  group: 0,
  all: false,
  contextFrom: "ctx",
  mapping: { out: "a" },
  path: "a",
  finalOnly: false,
  k1: 1.2,
  b: 0.75,
  windowSize: 2,
  stride: 1,
  confidenceInto: "conf",
  field: "a",
  op: "equals",
  value: "x",
  mode: "concat",
  idKey: "id",
  rrfK: 60,
  expectedFrom: "exp",
  actualFrom: "act",
  metric: "tokenF1",
  passInto: "pass",
  threshold: 0.5,
  statusInto: "status",
  emptyIsMissing: false,
  messages: [{ role: "user", content: "hi" }],
  systemFrom: "sys",
  branches: [{ when: { field: "a", op: "equals", value: "x" }, route: "r" }],
  store: "store"
};

/** Does `value` have the JSON shape the catalog's `type` string promises? */
const matchesType = (type: string, value: unknown): boolean => {
  if (type === "string" || type === "number" || type === "boolean") return typeof value === type;
  if (type === "string[]") return Array.isArray(value) && value.every((v) => typeof v === "string");
  if (type.startsWith('"')) return type.split(" | ").includes(JSON.stringify(value));
  if (type.endsWith("[]")) return Array.isArray(value);
  if (type.startsWith("Record<")) return typeof value === "object" && value !== null;
  return true;
};

const definitionOf = (
  kind: string,
  params: Record<string, unknown>,
  channels: Record<string, unknown> = {}
): GraphDefinition =>
  ({
    id: `catalog-${kind}`,
    version: "1",
    name: `catalog-${kind}`,
    channels: Object.fromEntries(
      CHANNELS.map((name) => [
        name,
        { type: "json", reducer: "replace", default: channels[name] ?? null }
      ])
    ),
    nodes: [{ id: "c", type: "action", label: "c", metadata: { component: { kind, params } } }],
    edges: [],
    entryNodeId: "c"
  }) as unknown as GraphDefinition;

/** Run one component on the native engine; the error message when the engine refuses it. */
const runComponent = async (
  kind: string,
  params: Record<string, unknown>,
  channels: Record<string, unknown> = {}
): Promise<{ error: string } | { channels: Record<string, unknown> }> => {
  try {
    const outcome = await runCatalogGraph(definitionOf(kind, params, channels));
    return { channels: outcome.state.channels as unknown as Record<string, unknown> };
  } catch (error) {
    return { error: error instanceof Error ? error.message : String(error) };
  }
};

/** The channels after a run that must succeed. */
const channelsAfter = async (
  kind: string,
  params: Record<string, unknown>,
  channels: Record<string, unknown> = {}
): Promise<Record<string, unknown>> => {
  const result = await runComponent(kind, params, channels);
  if ("error" in result) throw new Error(`${kind} was refused: ${result.error}`);
  return result.channels;
};

const sampleParams = (entry: ComponentCatalogEntry, omit?: string): Record<string, unknown> => {
  const params = Object.fromEntries(
    entry.params.filter((p) => p.name !== omit).map((p) => [p.name, SAMPLE[p.name]])
  );
  // The catalog says `value` is required except for exists/absent, so leave it out with one of those.
  return entry.kind === "metadataFilter" && omit === "value" ? { ...params, op: "exists" } : params;
};

/** `bm25Retriever` -> `bm25 retriever`: a title is the identifier in words, whatever its casing. */
const words = (identifier: string): string => identifier.replace(/([A-Z])/g, " $1").toLowerCase();

const pureEntries = componentCatalog.filter((entry) => !entry.integration);

const param = (kind: string, name: string): string => {
  const found = componentCatalog
    .find((entry) => entry.kind === kind)
    ?.params.find((p) => p.name === name);
  if (found === undefined) throw new Error(`catalog has no ${kind}.${name}`);
  return found.description;
};

describe("@ailu-ai/graph-sdk — catalog against the Rust engine", () => {
  it("runs on the native engine", () => {
    expect(rustEngineAvailable()).toBe(true);
  });

  it("has a sample value of the documented type for every parameter", () => {
    for (const entry of pureEntries) {
      for (const p of entry.params) {
        expect(SAMPLE, `${entry.kind}.${p.name}`).toHaveProperty(p.name);
        expect(matchesType(p.type, SAMPLE[p.name]), `${entry.kind}.${p.name}: ${p.type}`).toBe(
          true
        );
      }
    }
  });

  it("every pure component is built by the engine from its documented parameters", async () => {
    for (const entry of pureEntries) {
      const result = await runComponent(entry.kind, sampleParams(entry));
      expect(result, entry.kind).not.toHaveProperty("error");
    }
  });

  it("an integration component is not an engine component, and a pure one is", async () => {
    for (const entry of componentCatalog) {
      const result = await runComponent(entry.kind, {});
      const unknownToEngine = "error" in result && result.error.includes("unknown component kind");
      expect(unknownToEngine, entry.kind).toBe(entry.integration);
    }
  });

  it("the engine refuses a pure component missing a parameter the catalog marks required", async () => {
    for (const entry of pureEntries) {
      for (const p of entry.params.filter((candidate) => candidate.required)) {
        const result = await runComponent(entry.kind, sampleParams(entry, p.name));
        expect(result, `${entry.kind}.${p.name}`).toEqual({
          error: expect.stringContaining(
            `component ${entry.kind}: missing required param \`${p.name}\``
          )
        });
      }
    }
  });

  it("the engine accepts a pure component missing a parameter the catalog marks optional", async () => {
    for (const entry of pureEntries) {
      for (const p of entry.params.filter((candidate) => !candidate.required)) {
        const result = await runComponent(entry.kind, sampleParams(entry, p.name));
        expect(result, `${entry.kind}.${p.name}`).not.toHaveProperty("error");
      }
    }
  });

  it("a component title is its kind in words", () => {
    for (const entry of componentCatalog) {
      expect(entry.title.toLowerCase(), entry.kind).toBe(words(entry.kind));
    }
  });
});

describe("@ailu-ai/graph-sdk — documented defaults against the Rust engine", () => {
  const docs = (count: number) =>
    Array.from({ length: count }, (_, i) => ({ id: `d${i}`, content: `alpha beta ${i}` }));

  it.each(["retriever", "bm25Retriever", "keywordRetriever"])(
    "%s keeps 4 results when k is absent",
    async (kind) => {
      expect(param(kind, "k")).toContain("default 4");
      const after = await channelsAfter(
        kind,
        { query: "q", into: "dst", docs: docs(6) },
        { q: "alpha" }
      );
      expect(after.dst).toHaveLength(4);
    }
  );

  it("truncator ends with an ellipsis by default", async () => {
    expect(param("truncator", "ellipsis")).toContain('Defaults to "…"');
    const after = await channelsAfter(
      "truncator",
      { from: "src", into: "dst", maxChars: 5 },
      { src: "abcdefghij" }
    );
    expect(after.dst).toBe("abcd…");
  });

  it("csvParser splits on a comma and reads the first row as keys by default", async () => {
    expect(param("csvParser", "delimiter")).toContain('Defaults to ","');
    expect(param("csvParser", "header")).toContain("When true (default)");
    const csv = { src: "a,b\n1,2" };
    const after = await channelsAfter("csvParser", { from: "src", into: "dst" }, csv);
    expect(after.dst).toEqual([{ a: "1", b: "2" }]);
    const noHeader = await channelsAfter(
      "csvParser",
      { from: "src", into: "dst", header: false },
      csv
    );
    expect(noHeader.dst).toEqual([
      ["a", "b"],
      ["1", "2"]
    ]);
  });

  it("sentenceWindowSplitter windows 3 sentences, advancing 1, by default", async () => {
    expect(param("sentenceWindowSplitter", "windowSize")).toContain("Defaults to 3");
    expect(param("sentenceWindowSplitter", "stride")).toContain("Defaults to 1");
    const after = await channelsAfter(
      "sentenceWindowSplitter",
      { from: "src", into: "dst" },
      { src: "One. Two. Three. Four. Five." }
    );
    expect(after.dst).toEqual(["One. Two. Three.", "Two. Three. Four.", "Three. Four. Five."]);
  });

  it("documentSplitter repeats nothing between chunks by default", async () => {
    expect(param("documentSplitter", "overlap")).toContain("Defaults to 0");
    const after = await channelsAfter(
      "documentSplitter",
      { from: "src", into: "dst", by: "chars", size: 3 },
      { src: "abcdef" }
    );
    expect(after.dst).toEqual(["abc", "def"]);
  });

  it("mergeRanker fuses over the `id` field with a constant of 60 by default", async () => {
    expect(param("mergeRanker", "rrfK")).toContain("Defaults to 60");
    expect(param("mergeRanker", "idKey")).toContain('Defaults to "id"');
    // `a` repeats across lists with different content, `b` and `c` share a content with different ids.
    const after = await channelsAfter(
      "mergeRanker",
      { fromChannels: ["c1", "c2"], into: "dst" },
      {
        c1: [
          { id: "a", content: "x" },
          { id: "b", content: "y" }
        ],
        c2: [
          { id: "a", content: "z" },
          { id: "c", content: "y" }
        ]
      }
    );
    expect(after.dst).toEqual([
      expect.objectContaining({
        id: "a",
        content: "x",
        provenance: [expect.objectContaining({ algorithm: "rrf", algorithmVersion: "k=60" })]
      }),
      expect.objectContaining({ id: "b" }),
      expect.objectContaining({ id: "c" })
    ]);
  });

  it("evaluator scores token F1 and passes from 0.5 by default", async () => {
    expect(param("evaluator", "metric")).toContain('Defaults to "tokenF1"');
    expect(param("evaluator", "threshold")).toContain("Defaults to 0.5");
    const base = { expectedFrom: "exp", actualFrom: "act", into: "dst", passInto: "pass" };
    const texts = { exp: "a b", act: "a c" };
    const byDefault = await channelsAfter("evaluator", base, texts);
    expect(byDefault.dst).toBeCloseTo(0.5, 9);
    expect(byDefault.pass).toBe(true);
    const stricter = await channelsAfter("evaluator", { ...base, threshold: 0.6 }, texts);
    expect(stricter.pass).toBe(false);
    const exact = await channelsAfter("evaluator", { ...base, metric: "exact" }, texts);
    expect(exact.dst).toBe(0);
    // F1 is 0.4 here, under the default threshold.
    const below = await channelsAfter("evaluator", base, { exp: "a b", act: "a c d" });
    expect(below.dst).toBeCloseTo(0.4, 9);
    expect(below.pass).toBe(false);
    const near = { exp: "a ".repeat(20), act: "a ".repeat(9) + "b ".repeat(11) };
    expect(await channelsAfter("evaluator", base, near)).toMatchObject({ dst: 0.45, pass: false });
  });

  it("evaluator reads an empty text as present by default", async () => {
    expect(param("evaluator", "emptyIsMissing")).toContain("Defaults to false");
    const after = await channelsAfter(
      "evaluator",
      { expectedFrom: "exp", actualFrom: "act", into: "dst" },
      { exp: "", act: "" }
    );
    expect(after.dst).toBe(1);
  });

  it("bm25Retriever ranks with k1 1.2 and b 0.75 by default", async () => {
    expect(param("bm25Retriever", "k1")).toContain("Defaults to 1.2");
    expect(param("bm25Retriever", "b")).toContain("Defaults to 0.75");
    const docs = [
      { id: "short", content: "alpha beta" },
      { id: "long", content: "alpha alpha alpha beta gamma delta epsilon zeta eta theta iota" }
    ];
    const scores = async (extra: Record<string, unknown>): Promise<unknown> => {
      const after = await channelsAfter(
        "bm25Retriever",
        { query: "q", into: "dst", docs, ...extra },
        { q: "alpha" }
      );
      return (after.dst as { score: number }[]).map((hit) => hit.score);
    };
    const byDefault = await scores({});
    expect(byDefault).toEqual(await scores({ k1: 1.2, b: 0.75 }));
    expect(byDefault).not.toEqual(await scores({ k1: 2, b: 0.75 }));
    expect(byDefault).not.toEqual(await scores({ k1: 1.2, b: 0.1 }));
  });

  it("listJoiner concatenates by default", async () => {
    expect(param("listJoiner", "mode")).toContain('Defaults to "concat"');
    const after = await channelsAfter(
      "listJoiner",
      { fromChannels: ["c1", "c2"], into: "dst" },
      { c1: [1, 2], c2: [3, 2] }
    );
    expect(after.dst).toEqual([1, 2, 3, 2]);
  });

  it("regexExtractor returns the first match, not all of them, by default", async () => {
    expect(param("regexExtractor", "all")).toContain("Defaults to false");
    const after = await channelsAfter(
      "regexExtractor",
      { from: "src", into: "dst", pattern: "a" },
      { src: "banana" }
    );
    expect(after.dst).toBe("a");
  });

  it("fieldExtractor keeps a `final:` trace whole until finalOnly is set", async () => {
    expect(param("fieldExtractor", "finalOnly")).toContain("Defaults to false");
    const trace = "thinking... final: 42";
    const after = await channelsAfter(
      "fieldExtractor",
      { from: "src", into: "dst" },
      { src: trace }
    );
    expect(after.dst).toBe(trace);
    const only = await channelsAfter(
      "fieldExtractor",
      { from: "src", into: "dst", finalOnly: true },
      { src: trace }
    );
    expect(only.dst).toBe("42");
  });

  it("textCleaner changes nothing until a flag is set", async () => {
    for (const flag of ["lowercase", "stripHtml", "collapseWhitespace", "trim"]) {
      expect(param("textCleaner", flag)).toContain("Defaults to false");
    }
    const text = "  Hi <b>THERE</b>   you  ";
    const after = await channelsAfter("textCleaner", { from: "src", into: "dst" }, { src: text });
    expect(after.dst).toBe(text);
  });

  it("documentWriter appends to the `into` channel unless a store is named", async () => {
    expect(param("documentWriter", "store")).toContain("Defaults to into");
    const after = await channelsAfter(
      "documentWriter",
      { from: "src", into: "dst" },
      { src: [{ id: "b" }], dst: [{ id: "a" }] }
    );
    expect(after.dst).toEqual([{ id: "a" }, { id: "b" }]);
  });
});

describe("@ailu-ai/graph-sdk — prebuilt catalog against the prebuilt agents", () => {
  it("each entry matches the agent its factory builds: tier, tools, approval gate and output channel", () => {
    for (const entry of prebuiltCatalog) {
      const definition = prebuilt[entry.name as keyof typeof prebuilt]().definition;
      const agentNodes = definition.nodes.filter((node) => node.type === "agent");
      expect(agentNodes, entry.name).toHaveLength(1);
      const agent = (agentNodes[0]?.metadata as { agent: Record<string, unknown> }).agent;
      expect(
        {
          tier: agent.tier,
          tools: agent.toolNames,
          suspendForApproval: agent.suspendForApproval,
          outputChannel: agent.outputChannel
        },
        entry.name
      ).toEqual({
        tier: entry.tier,
        tools: entry.tools,
        suspendForApproval: entry.suspendForApproval,
        outputChannel: entry.outputChannel
      });
    }
  });

  it("a title is the agent name in words", () => {
    for (const entry of prebuiltCatalog) {
      expect(entry.title.toLowerCase(), entry.name).toBe(words(entry.name));
    }
  });
});

describe("@ailu-ai/graph-sdk — tier catalog against the gateway's tier table", () => {
  it("gives each tier the gateway's model for every provider that has a table", () => {
    const providers = Object.entries(DEFAULT_TIER_TABLE).filter(([, table]) => table !== undefined);
    expect(providers.length).toBeGreaterThan(0);
    for (const info of tierCatalog) {
      expect(Object.keys(info.models).sort(), info.tier).toEqual(
        providers.map(([name]) => name).sort()
      );
      for (const [provider, table] of providers) {
        expect(info.models[provider], `${info.tier}/${provider}`).toBe(table?.[info.tier]);
      }
    }
  });
});
