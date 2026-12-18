import { inspect } from "node:util";

import { describe, expect, it } from "vitest";

import {
  LLMInvalidApiKeyError,
  LLMProviderError,
  LLMProviderNotFoundError,
  LLMValidationError,
  normalizeApiKey
} from "./errors.js";

describe("typed errors", () => {
  it("LLMProviderNotFoundError names the provider in a fixed message and keeps it", () => {
    const error = new LLMProviderNotFoundError("anthropic");

    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("LLMProviderNotFoundError");
    expect(error.message).toBe("No LLM adapter registered for provider 'anthropic'.");
    expect(error.provider).toBe("anthropic");
  });

  it("LLMValidationError keeps the issue list and has a fixed message", () => {
    const error = new LLMValidationError(["first", "second"]);

    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("LLMValidationError");
    expect(error.message).toBe("Invalid LLM request.");
    expect(error.issues).toEqual(["first", "second"]);
  });

  it("LLMProviderError carries the status in its message and as a field", () => {
    const error = new LLMProviderError(503);

    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("LLMProviderError");
    expect(error.message).toBe("LLM provider request failed with status 503.");
    expect(error.status).toBe(503);
  });

  it("LLMInvalidApiKeyError has a fixed message", () => {
    const error = new LLMInvalidApiKeyError();

    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("LLMInvalidApiKeyError");
    expect(error.message).toBe("LLM API key contains a control character.");
  });
});

describe("normalizeApiKey", () => {
  it("passes an absent key through as absent, not as an empty string", () => {
    expect(normalizeApiKey(undefined)).toBeUndefined();
  });

  it("returns a clean key unchanged", () => {
    expect(normalizeApiKey("sk-fake-AAA")).toBe("sk-fake-AAA");
    expect(normalizeApiKey("")).toBe("");
  });

  it.each([
    ["a space", " sk-fake-AAA ", "sk-fake-AAA"],
    ["a tab", "\tsk-fake-AAA\t", "sk-fake-AAA"],
    ["a line feed", "\nsk-fake-AAA\n", "sk-fake-AAA"],
    ["a carriage return", "\rsk-fake-AAA\r", "sk-fake-AAA"],
    ["every HTTP whitespace character", "\t\n\r sk-fake-AAA \r\n\t", "sk-fake-AAA"]
  ])("trims %s at both ends", (_name, key, expected) => {
    expect(normalizeApiKey(key)).toBe(expected);
  });

  it("keeps a space inside the key and trims only the ends", () => {
    expect(normalizeApiKey("  sk fake  ")).toBe("sk fake");
  });

  it.each([
    ["only whitespace", " \t\r\n "],
    ["a single space", " "]
  ])("reduces a key of %s to an empty string", (_name, key) => {
    expect(normalizeApiKey(key)).toBe("");
  });

  const rejection = (key: string): unknown => {
    try {
      normalizeApiKey(key);
    } catch (e) {
      return e;
    }
    return undefined;
  };

  it("does not trim whitespace that HTTP does not trim", () => {
    // A form feed is a control character: it is rejected, not trimmed away.
    expect(() => normalizeApiKey("\fsk-fake-AAA")).toThrow(LLMInvalidApiKeyError);
    // A no-break space is not a control character and is not HTTP whitespace.
    expect(normalizeApiKey(" sk-fake-AAA")).toBe(" sk-fake-AAA");
  });

  it.each([
    ["NUL", "\u0000"],
    ["a unit separator", "\u001f"],
    ["DEL", "\u007f"],
    ["a C1 control (NEL)", "\u0085"],
    ["the last C1 control", "\u009f"],
    ["an inner line feed", "\n"]
  ])("rejects a key with %s inside", (_name, control) => {
    const error = rejection(`sk-fake${control}AAA`);

    expect(error).toBeInstanceOf(LLMInvalidApiKeyError);
    expect((error as Error).message).toBe("LLM API key contains a control character.");
    expect(String(error) + inspect(error, { showHidden: true, depth: null })).not.toContain(
      "sk-fake"
    );
  });

  it("rejects a control character that is only in the middle, not one that trimming removes", () => {
    expect(normalizeApiKey("sk-fake-AAA\n")).toBe("sk-fake-AAA");
    expect(rejection("sk-fake\n-AAA\n")).toBeInstanceOf(LLMInvalidApiKeyError);
  });
});
