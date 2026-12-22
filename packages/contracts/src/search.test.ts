import { describe, expect, it } from "vitest";

import { SearchHitDtoSchema, SearchResourceTypeSchema } from "./search.js";

describe("search contracts", () => {
  it("searches graphs, agents and knowledge bases", () => {
    expect([...SearchResourceTypeSchema.options].sort()).toEqual(["graph", "agent", "kb"].sort());
  });

  it("returns a hit from outside any namespace", () => {
    const hit = { type: "graph", id: "g", title: "t", snippet: "s", href: "/graphs/g", score: 1 };
    expect(SearchHitDtoSchema.parse(hit)).toEqual(hit);
  });
});
