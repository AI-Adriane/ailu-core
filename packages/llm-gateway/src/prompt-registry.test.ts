import { describe, expect, it } from "vitest";

import {
  InMemoryPromptRegistry,
  PromptNotFoundError,
  type PromptTemplate
} from "./prompt-registry.js";

const template = (id: string, version: string, system = `${id}@${version}`): PromptTemplate => ({
  id,
  version,
  system
});

const lookup = (registry: InMemoryPromptRegistry, id: string, version?: string): unknown => {
  try {
    return registry.get(id, version);
  } catch (error) {
    return error;
  }
};

describe("InMemoryPromptRegistry", () => {
  it("returns a registered template by id and by id plus version", () => {
    const registry = new InMemoryPromptRegistry();
    const v1 = { ...template("triage", "1"), description: "first" };
    registry.register(v1);

    expect(registry.get("triage")).toBe(v1);
    expect(registry.get("triage", "1")).toBe(v1);
  });

  it("resolves a lookup without a version to the most recently registered version", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("triage", "1"));
    registry.register(template("triage", "2"));
    registry.register(template("other", "9"));

    expect(registry.get("triage").version).toBe("2");
  });

  it("makes a re-registered older version the default again", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("triage", "1"));
    registry.register(template("triage", "2"));
    registry.register(template("triage", "1", "patched"));

    expect(registry.get("triage").system).toBe("patched");
    expect(registry.get("triage", "2").system).toBe("triage@2");
  });

  it("keeps every version addressable and does not leak across ids", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1"));
    registry.register(template("a", "2"));
    registry.register(template("b", "1"));

    expect(registry.get("a", "1").system).toBe("a@1");
    expect(registry.get("a", "2").system).toBe("a@2");
    expect(registry.get("b", "1").system).toBe("b@1");
    expect(lookup(registry, "b", "2")).toBeInstanceOf(PromptNotFoundError);
  });

  it("replaces a template registered twice under the same id and version", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1", "old"));
    registry.register(template("a", "1", "new"));

    expect(registry.get("a", "1").system).toBe("new");
    expect(registry.list()).toHaveLength(1);
  });

  it("lists every template grouped by id, in registration order", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1"));
    registry.register(template("b", "1"));
    registry.register(template("a", "2"));

    expect(registry.list().map((t) => `${t.id}@${t.version}`)).toEqual(["a@1", "a@2", "b@1"]);
    expect(new InMemoryPromptRegistry().list()).toEqual([]);
  });

  it("throws a typed error naming the id for an unknown id, with or without a version", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1"));

    for (const version of [undefined, "1"]) {
      const error = lookup(registry, "missing", version) as PromptNotFoundError;

      expect(error).toBeInstanceOf(PromptNotFoundError);
      expect(error.name).toBe("PromptNotFoundError");
      expect(error.promptId).toBe("missing");
      expect(error.version).toBeUndefined();
      expect(error.message).toBe("No prompt registered for id 'missing'.");
    }
  });

  it("throws a typed error naming the id and the version for an unknown version", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1"));

    const error = lookup(registry, "a", "7") as PromptNotFoundError;

    expect(error).toBeInstanceOf(PromptNotFoundError);
    expect(error.promptId).toBe("a");
    expect(error.version).toBe("7");
    expect(error.message).toBe("No prompt registered for id 'a' at version '7'.");
  });

  it("does not fall back to the latest version when an explicit version is missing", () => {
    const registry = new InMemoryPromptRegistry();
    registry.register(template("a", "1"));
    registry.register(template("a", "2"));

    expect(lookup(registry, "a", "3")).toBeInstanceOf(PromptNotFoundError);
  });
});
