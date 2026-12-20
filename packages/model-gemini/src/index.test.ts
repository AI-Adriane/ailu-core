import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MissingProviderKeyError, Model } from "@ailu-ai/model-core";

import { gemini, GeminiModel } from "./index.js";

// The only mocked seam is the native engine (the napi addon `Model.invoke()` loads): nothing
// leaves the process, and the test reads the request and provider keys the overlay produces.
const { llmComplete } = vi.hoisted(() => ({ llmComplete: vi.fn() }));
vi.mock("node:module", async (importOriginal) => ({
  ...(await importOriginal<typeof import("node:module")>()),
  createRequire: () => (id: string) => {
    if (id === "@ailu-ai/napi") return { llmComplete };
    throw new Error(`unexpected require: ${id}`);
  }
}));

const SYNTHETIC_KEY = "synthetic-gemini-key-0001";
const ALIAS_KEY = "synthetic-google-key-0002";
const CUSTOM_KEY = "synthetic-custom-key-0003";
const CUSTOM_URL = "https://models.synthetic.example/v1";
const RESPONSE = JSON.stringify({
  content: "ok",
  usage: { promptTokens: 1, completionTokens: 1 },
  model: "m",
  provider: "google"
});

const wire = (): { request: Record<string, unknown>; keys: Record<string, string> } => {
  const [requestJson, keysJson] = llmComplete.mock.calls[0] as [string, string];
  return { request: JSON.parse(requestJson), keys: JSON.parse(keysJson) };
};

describe("@ailu-ai/model-gemini", () => {
  it("gemini(id) and new GeminiModel(id) declare the google provider", () => {
    expect(gemini("m").toSpec()).toMatchObject({ provider: "google", model: "m" });
    expect(new GeminiModel("m").toSpec().provider).toBe("google");
  });

  it("tier shortcuts set the tier and leave the model for the engine to resolve", () => {
    const spec = gemini.frontier().toSpec();
    expect(spec).toMatchObject({ provider: "google", tier: "frontier" });
    expect(spec.model).toBeUndefined();
  });

  it("builds Model instances from the factory and from every tier shortcut", () => {
    for (const model of [
      gemini("m"),
      gemini.frontier(),
      gemini.balanced(),
      gemini.fast(),
      new GeminiModel("m")
    ]) {
      expect(model).toBeInstanceOf(GeminiModel);
      expect(model).toBeInstanceOf(Model);
    }
  });

  it("a model with no options serializes to the provider and model only", () => {
    const expected = { provider: "google", model: "m" };
    expect(JSON.parse(JSON.stringify(gemini("m")))).toStrictEqual(expected);
    expect(JSON.parse(JSON.stringify(new GeminiModel("m")))).toStrictEqual(expected);
  });

  it("carries every option onto the spec, each under its own field", () => {
    const opts = { tier: "fast", baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" } as const;
    const expected = { provider: "google", model: "m", ...opts };
    expect(gemini("m", opts).toSpec()).toStrictEqual(expected);
    expect(new GeminiModel("m", opts).toSpec()).toStrictEqual(expected);
  });

  it("gives each model its own spec, whatever was built before it", () => {
    const first = gemini("a", { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" });
    const second = gemini("b");

    expect(JSON.parse(JSON.stringify(first))).toStrictEqual({
      provider: "google",
      model: "a",
      baseURL: CUSTOM_URL,
      apiKeyEnv: "SYNTHETIC_KEY_VAR"
    });
    expect(JSON.parse(JSON.stringify(second))).toStrictEqual({ provider: "google", model: "b" });
  });

  it.each(["frontier", "balanced", "fast"] as const)(
    "gemini.%s() names its own tier, no model, and forwards the endpoint options",
    (tier) => {
      const opts = { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" };
      expect(JSON.parse(JSON.stringify(gemini[tier](opts)))).toStrictEqual({
        provider: "google",
        tier,
        ...opts
      });
      expect(JSON.parse(JSON.stringify(gemini[tier]()))).toStrictEqual({
        provider: "google",
        tier
      });
    }
  );

  it("a tier shortcut leaves the caller's options object untouched", () => {
    const opts = { baseURL: CUSTOM_URL };

    gemini.frontier(opts);
    gemini.balanced(opts);
    gemini.fast(opts);

    expect(opts).toStrictEqual({ baseURL: CUSTOM_URL });
    expect(JSON.parse(JSON.stringify(gemini.balanced(opts)))).toStrictEqual({
      provider: "google",
      tier: "balanced",
      baseURL: CUSTOM_URL
    });
  });

  describe("invoke()", () => {
    beforeEach(() => {
      llmComplete.mockReset().mockResolvedValue(RESPONSE);
      vi.stubEnv("AILU_LLM_MOCK", undefined);
      vi.stubEnv("GEMINI_API_KEY", SYNTHETIC_KEY);
      vi.stubEnv("GOOGLE_API_KEY", undefined);
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", CUSTOM_KEY);
      vi.stubEnv("AILU_API_KEY_ENV_ALLOWLIST", "SYNTHETIC_CUSTOM_KEY");
    });
    afterEach(() => vi.unstubAllEnvs());

    it("sends the model to the google provider with the GEMINI_API_KEY key", async () => {
      await gemini("m-test").invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "google", model: "m-test" });
      expect(request.baseUrl).toBeUndefined();
      expect(keys).toStrictEqual({ google: SYNTHETIC_KEY });
    });

    it("falls back to GOOGLE_API_KEY when GEMINI_API_KEY is not set", async () => {
      vi.stubEnv("GEMINI_API_KEY", undefined);
      vi.stubEnv("GOOGLE_API_KEY", ALIAS_KEY);

      await gemini("m-test").invoke("hi");

      expect(wire().keys).toStrictEqual({ google: ALIAS_KEY });
    });

    it("prefers GEMINI_API_KEY over GOOGLE_API_KEY when both are set", async () => {
      vi.stubEnv("GOOGLE_API_KEY", ALIAS_KEY);

      await gemini("m-test").invoke("hi");

      expect(wire().keys).toStrictEqual({ google: SYNTHETIC_KEY });
    });

    it("sends a custom endpoint the key named by apiKeyEnv, not GEMINI_API_KEY", async () => {
      await gemini("m-test", { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_CUSTOM_KEY" }).invoke(
        "hi"
      );

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "google", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({ google: CUSTOM_KEY });
    });

    it("sends no key to a custom endpoint without apiKeyEnv, even with GEMINI_API_KEY set", async () => {
      await gemini("m-test", { baseURL: CUSTOM_URL }).invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "google", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({});
      expect(llmComplete.mock.calls[0]?.join("")).not.toContain(SYNTHETIC_KEY);
    });

    it("fails before any call when the key is missing, naming the variable", async () => {
      vi.stubEnv("GEMINI_API_KEY", undefined);

      const failure = await gemini("m-test")
        .invoke("hi")
        .catch((error: unknown) => error);

      expect(failure).toBeInstanceOf(MissingProviderKeyError);
      expect((failure as MissingProviderKeyError).envVar).toBe("GEMINI_API_KEY");
      expect(llmComplete).not.toHaveBeenCalled();
    });

    it("never puts the endpoint or a key value in the error for a missing custom key", async () => {
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", undefined);

      const failure = await gemini("m-test", {
        baseURL: CUSTOM_URL,
        apiKeyEnv: "SYNTHETIC_CUSTOM_KEY"
      })
        .invoke("hi")
        .catch((error: unknown) => error);

      expect(failure).toBeInstanceOf(MissingProviderKeyError);
      const text = JSON.stringify(failure, Object.getOwnPropertyNames(failure));
      expect(text).toContain("SYNTHETIC_CUSTOM_KEY");
      for (const secret of [CUSTOM_URL, SYNTHETIC_KEY]) {
        expect(text).not.toContain(secret);
      }
      expect(llmComplete).not.toHaveBeenCalled();
    });
  });
});
