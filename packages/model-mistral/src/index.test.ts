import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MissingProviderKeyError } from "@ailu-ai/model-core";

import { mistral, MistralModel } from "./index.js";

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

const SYNTHETIC_KEY = "synthetic-mistral-key-0001";
const CUSTOM_KEY = "synthetic-custom-key-0002";
const CUSTOM_URL = "https://models.synthetic.example/v1";
const RESPONSE = JSON.stringify({
  content: "ok",
  usage: { promptTokens: 1, completionTokens: 1 },
  model: "m",
  provider: "mistral"
});

const wire = (): { request: Record<string, unknown>; keys: Record<string, string> } => {
  const [requestJson, keysJson] = llmComplete.mock.calls[0] as [string, string];
  return { request: JSON.parse(requestJson), keys: JSON.parse(keysJson) };
};

describe("@ailu-ai/model-mistral", () => {
  it("mistral(id) and new MistralModel(id) declare the mistral provider", () => {
    expect(mistral("m").toSpec()).toMatchObject({ provider: "mistral", model: "m" });
    expect(new MistralModel("m").toSpec().provider).toBe("mistral");
  });

  it("tier shortcuts set the tier and leave the model for the engine to resolve", () => {
    const spec = mistral.frontier().toSpec();
    expect(spec).toMatchObject({ provider: "mistral", tier: "frontier" });
    expect(spec.model).toBeUndefined();
  });

  it("a model with no options serializes to the provider and model only", () => {
    const expected = { provider: "mistral", model: "m" };
    expect(JSON.parse(JSON.stringify(mistral("m")))).toStrictEqual(expected);
    expect(JSON.parse(JSON.stringify(new MistralModel("m")))).toStrictEqual(expected);
  });

  it("carries every option onto the spec, each under its own field", () => {
    const opts = { tier: "fast", baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" } as const;
    const expected = { provider: "mistral", model: "m", ...opts };
    expect(mistral("m", opts).toSpec()).toStrictEqual(expected);
    expect(new MistralModel("m", opts).toSpec()).toStrictEqual(expected);
  });

  it.each(["frontier", "balanced", "fast"] as const)(
    "mistral.%s() names its own tier, no model, and forwards the endpoint options",
    (tier) => {
      const opts = { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_KEY_VAR" };
      expect(JSON.parse(JSON.stringify(mistral[tier](opts)))).toStrictEqual({
        provider: "mistral",
        tier,
        ...opts
      });
      expect(JSON.parse(JSON.stringify(mistral[tier]()))).toStrictEqual({
        provider: "mistral",
        tier
      });
    }
  );

  describe("invoke()", () => {
    beforeEach(() => {
      llmComplete.mockReset().mockResolvedValue(RESPONSE);
      vi.stubEnv("AILU_LLM_MOCK", undefined);
      vi.stubEnv("MISTRAL_API_KEY", SYNTHETIC_KEY);
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", CUSTOM_KEY);
      vi.stubEnv("AILU_API_KEY_ENV_ALLOWLIST", "SYNTHETIC_CUSTOM_KEY");
    });
    afterEach(() => vi.unstubAllEnvs());

    it("sends the model to the mistral provider with the MISTRAL_API_KEY key", async () => {
      await mistral("m-test").invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "mistral", model: "m-test" });
      expect(request.baseUrl).toBeUndefined();
      expect(keys).toStrictEqual({ mistral: SYNTHETIC_KEY });
    });

    it("sends a custom endpoint the key named by apiKeyEnv, not MISTRAL_API_KEY", async () => {
      await mistral("m-test", { baseURL: CUSTOM_URL, apiKeyEnv: "SYNTHETIC_CUSTOM_KEY" }).invoke(
        "hi"
      );

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "mistral", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({ mistral: CUSTOM_KEY });
    });

    it("sends no key to a custom endpoint without apiKeyEnv, even with MISTRAL_API_KEY set", async () => {
      await mistral("m-test", { baseURL: CUSTOM_URL }).invoke("hi");

      const { request, keys } = wire();
      expect(request).toMatchObject({ provider: "mistral", baseUrl: CUSTOM_URL });
      expect(keys).toStrictEqual({});
      expect(llmComplete.mock.calls[0]?.join("")).not.toContain(SYNTHETIC_KEY);
    });

    it("fails before any call when the key is missing, naming the variable", async () => {
      vi.stubEnv("MISTRAL_API_KEY", undefined);

      const failure = await mistral("m-test")
        .invoke("hi")
        .catch((error: unknown) => error);

      expect(failure).toBeInstanceOf(MissingProviderKeyError);
      expect((failure as MissingProviderKeyError).envVar).toBe("MISTRAL_API_KEY");
      expect(llmComplete).not.toHaveBeenCalled();
    });

    it("never puts the endpoint or a key value in the error for a missing custom key", async () => {
      vi.stubEnv("SYNTHETIC_CUSTOM_KEY", undefined);

      const failure = await mistral("m-test", {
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
