import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// The native addon is the one seam mocked here: `require` either throws or hands back a module
// shaped as the test says. The module is reloaded for each case, since it caches what it found.
const { loaded } = vi.hoisted(() => ({
  loaded: { value: undefined as unknown, fail: false }
}));
vi.mock("node:module", async (importOriginal) => ({
  ...(await importOriginal<typeof import("node:module")>()),
  createRequire: () => () => {
    if (loaded.fail) throw new Error("module not found");
    return loaded.value;
  }
}));

const invokeWithKey = async (): Promise<unknown> => {
  vi.resetModules();
  const { model } = await import("./index.js");
  return model.openai("gpt-4o").invoke("hello");
};

describe("Model.invoke() without a usable native engine", () => {
  beforeEach(() => {
    loaded.fail = false;
    loaded.value = {};
    vi.stubEnv("OPENAI_API_KEY", "synthetic-openai-key-0001");
  });
  afterEach(() => vi.unstubAllEnvs());

  it("says the Rust engine is not available when the addon cannot be loaded", async () => {
    loaded.fail = true;
    await expect(invokeWithKey()).rejects.toThrow(/@ailu-ai\/napi.*not available/);
  });

  it("says the same when the addon has no llmComplete", async () => {
    loaded.value = { somethingElse: () => "x" };
    await expect(invokeWithKey()).rejects.toThrow(/@ailu-ai\/napi.*not available/);
  });

  it("calls the addon once it exposes llmComplete", async () => {
    const response = {
      content: "ok",
      usage: { promptTokens: 1, completionTokens: 1 },
      model: "m",
      provider: "openai"
    };
    loaded.value = { llmComplete: async () => JSON.stringify(response) };
    await expect(invokeWithKey()).resolves.toEqual(response);
  });
});
