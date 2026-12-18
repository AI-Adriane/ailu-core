import { describe, expect, it } from "vitest";

import {
  buildOkfIndex,
  extractLinks,
  isReservedOkfFile,
  parseOkfDocument,
  serializeOkfDocument
} from "./index.js";

describe("@ailu-ai/okf — parse", () => {
  it("defaults type to 'document' and trims the body when there is no frontmatter", () => {
    const doc = parseOkfDocument("\n# Hello\n\nbody text\n");
    expect(doc.type).toBe("document");
    expect(doc.body).toBe("# Hello\n\nbody text");
    expect(doc.title).toBeUndefined();
  });

  it("reads frontmatter scalars, block lists, and inline lists", () => {
    const raw = [
      "---",
      "type: note",
      "title: Checkpointing",
      "description: how it works",
      "tags:",
      "  - runtime",
      "  - determinism",
      "links: [./a.md, ./b.md]",
      "---",
      "Body."
    ].join("\n");
    const doc = parseOkfDocument(raw);
    expect(doc.type).toBe("note");
    expect(doc.title).toBe("Checkpointing");
    expect(doc.description).toBe("how it works");
    expect(doc.tags).toEqual(["runtime", "determinism"]);
    // Inline frontmatter links are merged with body links (deduped).
    expect(doc.links).toEqual(["./a.md", "./b.md"]);
    expect(doc.body).toBe("Body.");
  });

  it("parses typed `relations` (`<type>:<target>`) into edges", () => {
    const raw = [
      "---",
      "type: note",
      "relations:",
      "  - depends-on:/runtime/checkpointing.md",
      "  - references:/runtime/gates.md",
      "  - malformed",
      "---",
      "x"
    ].join("\n");
    const doc = parseOkfDocument(raw);
    expect(doc.relations).toEqual([
      { type: "depends-on", target: "/runtime/checkpointing.md" },
      { type: "references", target: "/runtime/gates.md" }
    ]);
  });

  it("merges body markdown links and skips external http(s) links", () => {
    const raw = "---\ntype: note\n---\nSee [a](./a.md) and [ext](https://x.com) and [b](../b.md).";
    const doc = parseOkfDocument(raw);
    expect(doc.links).toEqual(["./a.md", "../b.md"]);
  });

  it("preserves unknown frontmatter keys for round-trip", () => {
    const raw = "---\ntype: note\nauthor: alice\n---\nx";
    const doc = parseOkfDocument(raw);
    expect(doc.frontmatter).toEqual({ author: "alice" });
  });
});

describe("@ailu-ai/okf — serialize", () => {
  it("round-trips a document's frontmatter and body", () => {
    const md = serializeOkfDocument({
      type: "note",
      title: "T",
      description: "D",
      tags: ["a", "b"],
      timestamp: "2026-01-01T00:00:00Z",
      frontmatter: { author: "alice" },
      body: "Hello body"
    });
    const reparsed = parseOkfDocument(md);
    expect(reparsed.type).toBe("note");
    expect(reparsed.title).toBe("T");
    expect(reparsed.description).toBe("D");
    expect(reparsed.tags).toEqual(["a", "b"]);
    expect(reparsed.timestamp).toBe("2026-01-01T00:00:00Z");
    expect(reparsed.frontmatter).toEqual({ author: "alice" });
    expect(reparsed.body).toBe("Hello body");
  });

  it("quotes scalars that YAML would otherwise misread", () => {
    const md = serializeOkfDocument({ type: "note", title: "a: b # c", body: "x" });
    expect(md).toContain('title: "a: b # c"');
  });
});

describe("@ailu-ai/okf — helpers", () => {
  it("extractLinks finds relative links only", () => {
    expect(extractLinks("[a](./a.md) [x](http://e.com)")).toEqual(["./a.md"]);
  });

  it("isReservedOkfFile flags index.md and log.md", () => {
    expect(isReservedOkfFile("dir/index.md")).toBe(true);
    expect(isReservedOkfFile("log.md")).toBe(true);
    expect(isReservedOkfFile("notes/topic.md")).toBe(false);
  });

  it("buildOkfIndex lists exported entries", () => {
    const index = buildOkfIndex("kb", [
      { path: "a.md", title: "Alpha", description: "first" },
      { path: "b.md" }
    ]);
    expect(index).toContain("# kb");
    expect(index).toContain("* [Alpha](/a.md) - first");
    expect(index).toContain("* [b.md](/b.md)");
  });
});

describe("@ailu-ai/okf — frontmatter scalars", () => {
  it("reads resource, timestamp and every known key without leaking it into `frontmatter`", () => {
    const raw = [
      "---",
      "type: note",
      "title: T",
      "description: D",
      "resource: gs://bucket/obj",
      "timestamp: 2026-01-01T00:00:00Z",
      "tags: [a]",
      "links: [./a.md]",
      "relations:",
      "  - depends-on:/x.md",
      "okf_version: 0.1",
      "extra: kept",
      "---",
      "body"
    ].join("\n");
    const doc = parseOkfDocument(raw);
    expect(doc.resource).toBe("gs://bucket/obj");
    expect(doc.timestamp).toBe("2026-01-01T00:00:00Z");
    expect(doc.frontmatter).toEqual({ extra: "kept" });
  });

  it("leaves optional fields undefined when the frontmatter has no extras", () => {
    const doc = parseOkfDocument("---\ntype: note\n---\nplain body");
    expect(doc.frontmatter).toBeUndefined();
    expect(doc.links).toBeUndefined();
    expect(doc.relations).toBeUndefined();
    expect(doc.tags).toBeUndefined();
    expect(doc.resource).toBeUndefined();
    expect(doc.timestamp).toBeUndefined();
  });

  it("treats empty values as absent and falls back to the default type", () => {
    const doc = parseOkfDocument('---\ntype: ""\ntitle: \'\'\nresource: ""\n---\nx');
    expect(doc.type).toBe("document");
    expect(doc.title).toBeUndefined();
    expect(doc.resource).toBeUndefined();
  });

  it("strips one layer of matching quotes and nothing else", () => {
    const raw = [
      "---",
      "title: 'single quoted'",
      'description: "say "hi" now"',
      'resource: "unterminated',
      'timestamp: trailing"',
      "---",
      "x"
    ].join("\n");
    const doc = parseOkfDocument(raw);
    expect(doc.title).toBe("single quoted");
    expect(doc.description).toBe('say "hi" now');
    expect(doc.resource).toBe('"unterminated');
    expect(doc.timestamp).toBe('trailing"');
  });

  it("does not unquote a lone quote character or mismatched quotes", () => {
    const doc = parseOkfDocument('---\ntitle: "\ndescription: "abc\'\n---\nx');
    expect(doc.title).toBe('"');
    expect(doc.description).toBe("\"abc'");
  });

  it("accepts a value without a space after the colon and trims trailing spaces", () => {
    const doc = parseOkfDocument("---\ntitle:tight\ndescription:   padded   \n---\nx");
    expect(doc.title).toBe("tight");
    expect(doc.description).toBe("padded");
  });

  it("only reads keys at column 0 made of letters, digits, `_` and `-`", () => {
    const raw = [
      "---",
      "a-b: hyphen",
      "c_d: underscore",
      "e3: digit",
      "bad.key: dotted",
      "  indented: skipped",
      "---",
      "x"
    ].join("\n");
    expect(parseOkfDocument(raw).frontmatter).toEqual({
      "a-b": "hyphen",
      c_d: "underscore",
      e3: "digit"
    });
  });
});

describe("@ailu-ai/okf — frontmatter lists", () => {
  it("parses inline lists, unquoting items and dropping empty ones", () => {
    const doc = parseOkfDocument("---\ntags: [a, 'b', \"c d\", ]\nlinks: []\n---\nx");
    expect(doc.tags).toEqual(["a", "b", "c d"]);
    expect(doc.links).toBeUndefined();
  });

  it("reads an inline list only when it starts with `[` and ends with `]`", () => {
    const doc = parseOkfDocument("---\ntitle: [open\ndescription: close]\ntags: [a\n---\nx");
    expect(doc.title).toBe("[open");
    expect(doc.description).toBe("close]");
    expect(doc.tags).toBeUndefined();
  });

  it("reads unindented and quoted block items up to the next key", () => {
    const doc = parseOkfDocument('---\ntags:\n- a\n  -   "b c"\ntitle: T\n---\nx');
    expect(doc.tags).toEqual(["a", "b c"]);
    expect(doc.title).toBe("T");
  });

  it("ends a block list at a dash that is not followed by whitespace", () => {
    const doc = parseOkfDocument("---\ntags:\n  - a\n  -b\ntitle: T\n---\nx");
    expect(doc.tags).toEqual(["a"]);
    expect(doc.title).toBe("T");
  });

  it("yields an empty tag list for a key with no items", () => {
    expect(parseOkfDocument("---\ntags:\ntitle: T\n---\nx").tags).toEqual([]);
  });

  it("ignores a scalar where a list is expected", () => {
    const raw = "---\ntags: solo\nlinks: ./a.md\nrelations: depends-on:/x.md\n---\nx";
    const doc = parseOkfDocument(raw);
    expect(doc.tags).toBeUndefined();
    expect(doc.links).toBeUndefined();
    expect(doc.relations).toBeUndefined();
  });
});

describe("@ailu-ai/okf — frontmatter fences", () => {
  it("normalizes every CRLF, not only the first", () => {
    const raw = "---\r\ntype: note\r\ntitle: T\r\n---\r\nline1\r\nline2\r\n";
    const doc = parseOkfDocument(raw);
    expect(doc.type).toBe("note");
    expect(doc.title).toBe("T");
    expect(doc.body).toBe("line1\nline2");
  });

  it("returns an empty body when the closing fence ends the file", () => {
    const doc = parseOkfDocument("---\ntype: note\n---");
    expect(doc.type).toBe("note");
    expect(doc.body).toBe("");
  });

  it("keeps the text after the closing fence line as the body", () => {
    const doc = parseOkfDocument("---\ntype: note\n---\n\n\nfirst\nsecond\n\n");
    expect(doc.body).toBe("first\nsecond");
  });

  it("closes the frontmatter at a fence on its own line, not at `---` inside a value", () => {
    const doc = parseOkfDocument("---\ntitle: a---b\ntype: note\n---\nbody");
    expect(doc.title).toBe("a---b");
    expect(doc.type).toBe("note");
    expect(doc.body).toBe("body");
  });

  it("treats an unclosed frontmatter as plain body", () => {
    const raw = "---\ntype: note\nno closing fence";
    const doc = parseOkfDocument(raw);
    expect(doc.type).toBe("document");
    expect(doc.body).toBe(raw);
  });

  it("requires the opening fence to be exactly `---` at the start of the file", () => {
    const glued = "---title: x\n---\nbody";
    expect(parseOkfDocument(glued).type).toBe("document");
    expect(parseOkfDocument(glued).body).toBe(glued);

    const indented = "\n---\ntype: note\n---\nx";
    expect(parseOkfDocument(indented).type).toBe("document");
    expect(parseOkfDocument(indented).body).toBe("---\ntype: note\n---\nx");
  });
});

describe("@ailu-ai/okf — relations", () => {
  it("splits at the first colon and trims both sides", () => {
    const raw = [
      "---",
      "relations:",
      "  - depends-on:http://example.com/y",
      "  -  spaced : /z.md ",
      "---",
      "x"
    ].join("\n");
    expect(parseOkfDocument(raw).relations).toEqual([
      { type: "depends-on", target: "http://example.com/y" },
      { type: "spaced", target: "/z.md" }
    ]);
  });

  it("drops entries with no type or no target", () => {
    const raw = [
      "---",
      "relations:",
      "  - :/no-type.md",
      "  - no-target:",
      "  - blank:   ",
      "  - ok:/a.md",
      "---",
      "x"
    ].join("\n");
    expect(parseOkfDocument(raw).relations).toEqual([{ type: "ok", target: "/a.md" }]);
  });

  it("is undefined when no entry is valid", () => {
    const raw = "---\nrelations:\n  - malformed\n  - empty:\n---\nx";
    expect(parseOkfDocument(raw).relations).toBeUndefined();
  });
});

describe("@ailu-ai/okf — links", () => {
  it("puts frontmatter links first and dedupes against body links", () => {
    const raw = "---\nlinks: [./z.md, ./a.md]\n---\n[a](./a.md) [b](./b.md) [z](./z.md)";
    expect(parseOkfDocument(raw).links).toEqual(["./z.md", "./a.md", "./b.md"]);
  });

  it("has no links when the body has none", () => {
    expect(parseOkfDocument("---\ntype: note\n---\nno links here").links).toBeUndefined();
  });
});

describe("@ailu-ai/okf — extractLinks", () => {
  it("skips http:// and https:// targets independently", () => {
    expect(extractLinks("[a](http://e.com)")).toEqual([]);
    expect(extractLinks("[a](https://e.com)")).toEqual([]);
    expect(extractLinks("[a](ftp://e.com/x)")).toEqual(["ftp://e.com/x"]);
  });

  it("trims targets and skips empty ones", () => {
    expect(extractLinks("[a]( ./a.md ) [b]() [c](   )")).toEqual(["./a.md"]);
  });

  it("returns each target once, in first-seen order", () => {
    expect(extractLinks("[b](./b.md) [a](./a.md) [b2](./b.md)")).toEqual(["./b.md", "./a.md"]);
  });

  it("needs `(` right after `]` and a closing `)`", () => {
    expect(extractLinks("[a]xy) and [b] (c)")).toEqual([]);
    expect(extractLinks("[a](./unclosed")).toEqual([]);
    expect(extractLinks("[unclosed label (./a.md)")).toEqual([]);
  });

  it("does not rescan the text of a link it already consumed", () => {
    expect(extractLinks("[a](x [b](y)")).toEqual(["x [b](y"]);
  });

  it("keeps scanning after a bracket that is not a link", () => {
    expect(extractLinks("[a] then [b](./b.md)")).toEqual(["./b.md"]);
  });
});

describe("@ailu-ai/okf — serialize layout", () => {
  it("writes fields in a fixed order between two fences and ends with a newline", () => {
    const md = serializeOkfDocument({
      type: "note",
      title: "T",
      description: "D",
      resource: "gs://b/o",
      tags: ["a", "b"],
      timestamp: "2026-01-01T00:00:00Z",
      frontmatter: { author: "alice" },
      body: "Body text"
    });
    expect(md).toBe(
      [
        "---",
        "type: note",
        "title: T",
        "description: D",
        'resource: "gs://b/o"',
        "tags:",
        "  - a",
        "  - b",
        'timestamp: "2026-01-01T00:00:00Z"',
        "author: alice",
        "---",
        "Body text",
        ""
      ].join("\n")
    );
  });

  it("omits null, undefined and empty optional fields", () => {
    const empty = serializeOkfDocument({
      type: "note",
      title: "",
      description: "",
      resource: "",
      timestamp: "",
      tags: [],
      frontmatter: null,
      body: "b"
    });
    expect(empty).toBe("---\ntype: note\n---\nb\n");

    const missing = serializeOkfDocument({
      type: "note",
      title: null,
      description: null,
      resource: null,
      timestamp: null,
      tags: null,
      body: "b"
    });
    expect(missing).toBe("---\ntype: note\n---\nb\n");
  });

  it("quotes tag items that need it", () => {
    const md = serializeOkfDocument({ type: "note", tags: ["plain", "a: b", ""], body: "x" });
    expect(md).toContain('tags:\n  - plain\n  - "a: b"\n  - ""\n');
  });
});

describe("@ailu-ai/okf — serialize quoting", () => {
  it.each([
    ["", '""'],
    ["a:b", '"a:b"'],
    ["a#b", '"a#b"'],
    [" lead", '" lead"'],
    ["trail ", '"trail "'],
    ["[x]", '"[x]"'],
    ["{x}", '"{x}"'],
    ['a: "b" and "c"', '"a: \\"b\\" and \\"c\\""'],
    ["a[0]", "a[0]"],
    ["a{0}", "a{0}"],
    ['say "hi"', 'say "hi"'],
    ["plain text", "plain text"]
  ])("renders the scalar %j as %s", (value, expected) => {
    expect(serializeOkfDocument({ type: value, body: "" })).toBe(`---\ntype: ${expected}\n---\n\n`);
  });
});

describe("@ailu-ai/okf — serialize frontmatter values", () => {
  it("renders strings, lists and JSON values", () => {
    const md = serializeOkfDocument({
      type: "note",
      frontmatter: {
        count: 3,
        empty: [],
        flag: true,
        list: ["a: b", "c", 1, null, { x: 1 }],
        meta: { k: 1 },
        nothing: null,
        note: "x: y",
        word: "plain"
      },
      body: "b"
    });
    expect(md).toBe(
      [
        "---",
        "type: note",
        "count: 3",
        "empty: []",
        "flag: true",
        'list: ["a: b", c, 1, null, {"x":1}]',
        'meta: {"k":1}',
        "nothing: null",
        'note: "x: y"',
        "word: plain",
        "---",
        "b",
        ""
      ].join("\n")
    );
  });

  it("round-trips a list with quoted items", () => {
    const md = serializeOkfDocument({
      type: "note",
      frontmatter: { items: ["a: b", "c"] },
      body: "b"
    });
    expect(parseOkfDocument(md).frontmatter).toEqual({ items: ["a: b", "c"] });
  });
});

describe("@ailu-ai/okf — buildOkfIndex layout", () => {
  it("renders a header, a blank line, one bullet per entry and a final newline", () => {
    expect(
      buildOkfIndex("kb", [
        { path: "a.md", title: "Alpha", description: "first" },
        { path: "dir/b.md", title: null, description: null },
        { path: "c.md", title: "", description: "" }
      ])
    ).toBe("# kb\n\n* [Alpha](/a.md) - first\n* [dir/b.md](/dir/b.md)\n* [c.md](/c.md)\n");
  });

  it("renders only the header for an empty listing", () => {
    expect(buildOkfIndex("kb", [])).toBe("# kb\n\n");
  });
});
