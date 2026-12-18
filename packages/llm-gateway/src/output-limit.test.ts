import { describe, expect, it } from "vitest";

import { outputLimit } from "./output-limit.js";

describe("outputLimit", () => {
  it.each([
    ["gpt-4", 8192],
    ["gpt-4-0613", 8192],
    ["gpt-4-turbo", 4096],
    ["gpt-3.5-turbo", 4096],
    ["claude-3-haiku-20240307", 4096],
    ["gemini-2.0-flash", 8192],
    ["gemini-2.0-flash-001", 8192]
  ])("caps %s at %i when asked for more", (model, limit) => {
    expect(outputLimit(model, 100_000)).toBe(limit);
  });

  it.each([
    ["openai/gpt-4", 8192],
    ["anthropic/claude-3-haiku-20240307", 4096],
    ["google/gemini-2.0-flash", 8192]
  ])("strips the %s provider prefix before looking the model up", (model, limit) => {
    expect(outputLimit(model, 100_000)).toBe(limit);
  });

  it("strips only a leading provider prefix, and only the three known providers", () => {
    expect(outputLimit("mistral/gpt-4", 100_000)).toBe(100_000);
    expect(outputLimit("my-openai/gpt-4", 100_000)).toBe(100_000);
    expect(outputLimit("openai/openai/gpt-4", 100_000)).toBe(100_000);
    // Removing the prefix from the middle would leave "gpt-4", which is capped.
    expect(outputLimit("gpt-openai/4", 100_000)).toBe(100_000);
  });

  it("keeps a request that is below the cap", () => {
    expect(outputLimit("gpt-4", 100)).toBe(100);
    expect(outputLimit("gpt-4", 8192)).toBe(8192);
  });

  it("defaults to 16000 for an unknown model and caps the default for a known one", () => {
    expect(outputLimit("custom-model")).toBe(16000);
    expect(outputLimit("gpt-4")).toBe(8192);
  });

  it("does not cap an unknown model's explicit budget", () => {
    expect(outputLimit("custom-model", 200_000)).toBe(200_000);
  });

  it("does not read inherited object keys as models", () => {
    expect(outputLimit("constructor", 100_000)).toBe(100_000);
    expect(outputLimit("__proto__", 100_000)).toBe(100_000);
  });
});
