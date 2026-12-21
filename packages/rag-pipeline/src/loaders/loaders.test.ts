import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { CsvLoader } from "./csv-loader.js";
import { HtmlLoader } from "./html-loader.js";
import { JsonLoader } from "./json-loader.js";
import { MarkdownLoader } from "./markdown-loader.js";
import { PdfLoader } from "./pdf-loader.js";

let dir: string;

beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), "rag-loaders-"));
});

afterAll(async () => {
  await rm(dir, { recursive: true, force: true });
});

const fileWith = async (name: string, content: string): Promise<string> => {
  const path = join(dir, name);
  await writeFile(path, content, "utf8");
  return path;
};

describe("MarkdownLoader", () => {
  it("loads inline content as one document, untouched", async () => {
    expect(await new MarkdownLoader("# Title\n\n  body  \n").load()).toEqual([
      { id: "md:0", content: "# Title\n\n  body  \n", metadata: { loader: "markdown" } }
    ]);
  });

  it("reads the content from an existing file path", async () => {
    const path = await fileWith("doc.md", "# From file é");
    expect(await new MarkdownLoader(path).load()).toEqual([
      { id: "md:0", content: "# From file é", metadata: { loader: "markdown" } }
    ]);
  });

  it("treats an input that is not a readable file as inline content", async () => {
    const [loaded] = await new MarkdownLoader(join(dir, "missing.md")).load();
    expect(loaded?.content).toBe(join(dir, "missing.md"));
  });
});

describe("HtmlLoader", () => {
  it("replaces each tag with a space and collapses whitespace", async () => {
    expect(await new HtmlLoader("a<b>c</b>d   e\n\n f").load()).toEqual([
      { id: "html:0", content: "a c d e f", metadata: { loader: "html" } }
    ]);
  });

  it("removes an empty tag", async () => {
    const [loaded] = await new HtmlLoader("x<>y").load();
    expect(loaded?.content).toBe("x y");
  });

  it("trims the text around the outer tags", async () => {
    const [loaded] = await new HtmlLoader("  <p>x</p>\n").load();
    expect(loaded?.content).toBe("x");
  });

  it("removes a tag whose attributes span several lines", async () => {
    const [loaded] = await new HtmlLoader("<a\nhref='x'>link</a>").load();
    expect(loaded?.content).toBe("link");
  });

  it("reads the markup from an existing file path", async () => {
    const path = await fileWith("page.html", "<h1>Hello</h1><p>World</p>");
    const [loaded] = await new HtmlLoader(path).load();
    expect(loaded?.content).toBe("Hello World");
  });

  it("treats an input that is not a readable file as inline markup", async () => {
    const [loaded] = await new HtmlLoader(join(dir, "missing.html")).load();
    expect(loaded?.content).toBe(join(dir, "missing.html"));
  });
});

describe("PdfLoader", () => {
  it("loads inline text as one document", async () => {
    expect(await new PdfLoader("page one\npage two").load()).toEqual([
      { id: "pdf:0", content: "page one\npage two", metadata: { loader: "pdf" } }
    ]);
  });

  it("reads the text from an existing file path", async () => {
    const path = await fileWith("doc.pdf.txt", "extracted text");
    const [loaded] = await new PdfLoader(path).load();
    expect(loaded?.content).toBe("extracted text");
  });

  it("treats a path-like input that is not a readable file as inline text", async () => {
    const [loaded] = await new PdfLoader(join(dir, "missing.pdf")).load();
    expect(loaded?.content).toBe(join(dir, "missing.pdf"));
  });

  it("keeps an input containing a space as inline text even when a file has that name", async () => {
    const path = await fileWith("with space.txt", "file content");
    const [loaded] = await new PdfLoader(path).load();
    expect(loaded?.content).toBe(path);
  });

  it("keeps an input containing a line break as inline text even when a file has that name", async () => {
    const path = await fileWith("with\nbreak.txt", "file content");
    const [loaded] = await new PdfLoader(path).load();
    expect(loaded?.content).toBe(path);
  });
});

describe("CsvLoader", () => {
  it("makes one document per non-blank line, numbered after blank lines are dropped", async () => {
    const loaded = await new CsvLoader("h1,h2\r\n\r\n   \nr1,r2\n").load();
    expect(loaded).toEqual([
      { id: "csv:0", content: "h1,h2", metadata: { loader: "csv", row: 0 } },
      { id: "csv:1", content: "r1,r2", metadata: { loader: "csv", row: 1 } }
    ]);
  });

  it("keeps the spaces around a line's content", async () => {
    const [loaded] = await new CsvLoader("  a,b  ").load();
    expect(loaded?.content).toBe("  a,b  ");
  });

  it("keeps a line made of a single character", async () => {
    const loaded = await new CsvLoader("a\nb").load();
    expect(loaded.map((entry) => entry.content)).toEqual(["a", "b"]);
  });

  it("returns no document for empty input", async () => {
    expect(await new CsvLoader("").load()).toEqual([]);
  });

  it("reads the rows from an existing file path", async () => {
    const path = await fileWith("rows.csv", "a,b\nc,d\n");
    const loaded = await new CsvLoader(path).load();
    expect(loaded.map((entry) => entry.content)).toEqual(["a,b", "c,d"]);
  });

  it("treats an input that is not a readable file as inline rows", async () => {
    const loaded = await new CsvLoader(join(dir, "missing.csv")).load();
    expect(loaded.map((entry) => entry.content)).toEqual([join(dir, "missing.csv")]);
  });
});

describe("JsonLoader", () => {
  it("makes one document per array element, with compact JSON content", async () => {
    const loaded = await new JsonLoader('[ {"a": 1, "b": [1, 2]}, "text", 3 ]').load();
    expect(loaded).toEqual([
      { id: "json:0", content: '{"a":1,"b":[1,2]}', metadata: { loader: "json", index: 0 } },
      { id: "json:1", content: '"text"', metadata: { loader: "json", index: 1 } },
      { id: "json:2", content: "3", metadata: { loader: "json", index: 2 } }
    ]);
  });

  it("makes a single document from a value that is not an array", async () => {
    expect(await new JsonLoader('{"a": 1}').load()).toEqual([
      { id: "json:0", content: '{"a":1}', metadata: { loader: "json", index: 0 } }
    ]);
    expect(await new JsonLoader("42").load()).toEqual([
      { id: "json:0", content: "42", metadata: { loader: "json", index: 0 } }
    ]);
  });

  it("returns no document for an empty array", async () => {
    expect(await new JsonLoader("[]").load()).toEqual([]);
  });

  it("reads the JSON from an existing file path", async () => {
    const path = await fileWith("rows.json", '[{"k":"v"}]');
    const loaded = await new JsonLoader(path).load();
    expect(loaded.map((entry) => entry.content)).toEqual(['{"k":"v"}']);
  });

  it("rejects input that is not valid JSON with a SyntaxError", async () => {
    await expect(new JsonLoader("{not json").load()).rejects.toThrow(SyntaxError);
  });
});
