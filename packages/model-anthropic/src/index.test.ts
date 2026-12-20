import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MissingProviderKeyError } from "@ailu-ai/model-core";

import { anthropic, AnthropicModel } from "./index.js";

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

const SYNTHETIC_KEY = "synthetic-anthropic-key-0001";
const CUSTOM_KEY = "synthetic-custom-key-0002";
const CUSTOM_URL = "https://models.synthetic.example/v1";
const RESPONSE = JSON.stringify({
  content: "ok",
  usage: { promptTokens: 1, completionTokens: 1 },
  model: "m",
  provider: "anthropic"
});

const wire = (): { request: Record<string, unknown>; keys: Record<string, string> } => {
  const [requestJson, keysJson] = llmComplete.mock.calls[0] as [string, string];
  return { request: JSON.parse(requestJson), keys: JSON.parse(keysJson) };
};

describe("@ailu-ai/model-anthropic", () => {
  it("anthropic(id) and new AnthropicModel(id) declare the anthropic provider", () => {
    expect(anthropic("m").toSpec()).toMatchObject({ provider: "anthropic", model: "m" });
    expect(new AnthropicModel("m").toSpec().provider).toBe("anthropic");
  });

  it("tier shortcuts set the tier and leave the model for the engine to resolve", () => {
    const spec = anthropic.frontier().toSpec();
    expect(spec).toMatchObject({ provider: "anthropic", tier: "frontier" });
    expect(spec.model).toBeUndefined();
  });

  it("a model with no options serializes to the provider and model only", () => {
    const expected = { provider: "anthropic", model: "m" };
    expect(JSON.parse(JSON.stringify(anthropic("m")))).toStrictEqual(expected);
    expect(JSON.parse(JSON.stringify(new AnthropicModel("m")))).toStrictEqual(expected);
  });

  it("carries every option onto the spec, each under its own field", () => {
    const opts = { tier: "fast", baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" } as const;
    const expected = { provider: "anthropic", model: "m", ...opts };
    expect(anthropic("m", opts).toSpec()).toStrictEqual(expected);
    expect(new AnthropicModel("m", opts).toSpec()).toStrictEqual(expected);
  });

  it.each(["frontier", "balanced", "fast"] as const)(
    "anthropic.%s() names its own tier, no model, and forwards the endpoint options",
    (tier) => {
      const opts = { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" };
      expect(JSON.parse(JSON.stringify(anthropic[tier](opts)))).toStrictEqual({
        provider: "anthropic",
        tier,
        ...opts
      });
      expect(JSON.parse(JSON.stringify(anthropic[tier]()))).toStrictEqual({
        provider: "anthropic",
        tier
      });
    }
  );

  describe("invoke()", () => {
    beforeEach(() => {
      llmComplete.mockReset().mockResolvedValue(RESPONSE);
      vi.stubEnv("AILU_LLM_MOCK", undefined);
      vi.stubEnv("ANTHROPIC_API_KEY", SYNTHETIC_KEY);
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", CUSTOM_KEY);
      vi.stubEnv("AILU_API_KEY_ENV_ALLOWLIST", "SYNTHETIC_CUSTOM_KEY");
    });
    afterEach(() => vi.unstubAllEnvs());

    it("sends the model to the anthropic provider with the ANTHROPIC_API_KEY key", async () => {
      await anthropic("m-test").invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "anthropic", model: "m-test" });
      expect(request.baseUrl).toBeUndefined();
      expect(keys).toStrictEqual({ anthropic: SYNTHETIC_KEY });
    });

    // The engine itself refuses a baseURL on Anthropic (it is not an OpenAI-wire provider). The
    // three tests below only pin what the overlay hands to the native seam for a spec that has
    // one: which key travels with it, and what the error leaks. They do not show the call succeeds.
    it("hands the native seam the key named by apiKeyEnv, not ANTHROPIC_API_KEY, for a spec with a baseURL", async () => {
      await anthropic("m-test", { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_CUSTOM_KEY" }).invoke(
        "hi"
      );

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "anthropic", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({ anthropic: CUSTOM_KEY });
    });

    it("hands the native seam no key for a spec with a baseURL and no apiKeyEnv, even with ANTHROPIC_API_KEY set", async () => {
      await anthropic("m-test", { baseURL: CUSTOM_URL }).invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "anthropic", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({});
      expect(llmComplete.mock.calls[0]?.join("")).not.toContain(SYNTHETIC_KEY);
    });

    it("fails before any call when the key is missing, naming the variable", async () => {
      vi.stubEnv("ANTHROPIC_API_KEY", undefined);

      const failure = await anthropic("m-test")
        .invoke("hi")
        .catch((error: unknown) => error);

      expect(failure).toBeInstanceOf(MissingProviderKeyError);
      expect((failure as MissingProviderKeyError).envVar).toBe("ANTHROPIC_API_KEY");
      expect(llmComplete).not.toHaveBeenCalled();
    });

    it("never puts the baseURL or a key value in the error when the apiKeyEnv variable is unset", async () => {
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", undefined);

      const failure = await anthropic("m-test", {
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
