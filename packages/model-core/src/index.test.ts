import { describe, expect, it } from "vitest";

import {
  API_KEY_ENV_ALLOWLIST_ENV,
  ApiKeyEnvNotAllowedError,
  assertKnownProvider,
  DEFAULT_KEY_ENV,
  model,
  models,
  Model,
  MissingProviderKeyError,
  NoProviderInEnvError,
  openaiCompatible,
  parseModelString,
  resolveProviderKeys,
  toModelSpec,
  UnknownProviderError,
  type ModelSpec,
  type ProviderSlug
} from "./index.js";
import * as root from "./index.js";

class TestModel extends Model {
  readonly spec: ModelSpec = { provider: "openai", model: "x" };
}

describe("@ailu-ai/model-core", () => {
  it("toSpec / toJSON return the plain spec", () => {
    const m = new TestModel();
    expect(m.toSpec()).toEqual({ provider: "openai", model: "x" });
    expect(JSON.parse(JSON.stringify(m))).toEqual({ provider: "openai", model: "x" });
  });

  it("toModelSpec normalizes a Model, a bare spec, or a string", () => {
    expect(toModelSpec(new TestModel())).toEqual({ provider: "openai", model: "x" });
    expect(toModelSpec({ provider: "anthropic" })).toEqual({ provider: "anthropic" });
    expect(toModelSpec("openai:gpt-4o")).toEqual({ provider: "openai", model: "gpt-4o" });
    expect(toModelSpec("anthropic:frontier")).toEqual({ provider: "anthropic", tier: "frontier" });
    expect(toModelSpec("mistral")).toEqual({ provider: "mistral" });
  });

  it("parseModelString fails loud on an unknown provider", () => {
    expect(() => parseModelString("cohere:x")).toThrow(UnknownProviderError);
  });

  it("assertKnownProvider fails loudly on an unknown slug", () => {
    expect(() => assertKnownProvider("nope")).toThrow(UnknownProviderError);
    expect(() => assertKnownProvider("openai")).not.toThrow();
  });

  it("openaiCompatible builds an openai-slug spec carrying baseURL", () => {
    const spec = openaiCompatible("llama-3", { baseURL: "http://localhost:1234/v1" }).toSpec();
    expect(spec.provider).toBe("openai");
    expect(spec.model).toBe("llama-3");
    expect(spec.baseURL).toBe("http://localhost:1234/v1");
  });

  describe("the model surface (ADR 0034)", () => {
    it("provider methods build a concrete spec; tiers are model-valued properties", () => {
      expect(model.openai("gpt-4o").toSpec()).toEqual({ provider: "openai", model: "gpt-4o" });
      expect(model.anthropic.frontier.toSpec()).toEqual({ provider: "anthropic", tier: "frontier" });
      expect(model.gemini("gemini-2.5-pro").toSpec().provider).toBe("google"); // gemini → google slug
      expect(model.fast.toSpec()).toEqual({ tier: "fast" }); // provider-less: resolved from env
    });

    it("object form and string form both normalize", () => {
      expect(model({ provider: "openai", tier: "fast" }).toSpec()).toEqual({
        provider: "openai",
        tier: "fast"
      });
      expect(model("openai:fast").toSpec()).toEqual({ provider: "openai", tier: "fast" });
    });

    it("openaiCompatible escape hatch carries the endpoint", () => {
      const spec = model
        .openaiCompatible({ baseURL: "http://localhost:1234/v1", model: "qwen2.5" })
        .toSpec();
      expect(spec).toMatchObject({ provider: "openai", model: "qwen2.5", baseURL: "http://localhost:1234/v1" });
    });

    it("models is an alias of model", () => {
      expect(models).toBe(model);
    });

    it(".output() attaches a schema without mutating the base spec", () => {
      const base = model.openai("gpt-4o");
      const typed = base.output<{ ok: boolean }>({
        jsonSchema: { type: "object", properties: { ok: { type: "boolean" } } },
        parse: (v) => v as { ok: boolean }
      });
      expect(typed.toSpec()).toEqual({ provider: "openai", model: "gpt-4o" }); // spec unchanged
    });
  });

  describe("resolveProviderKeys (ADR 0034, env-injected)", () => {
    it("explicit provider with its key present → that key", () => {
      const r = resolveProviderKeys({ provider: "openai" }, { OPENAI_API_KEY: "sk-x" });
      expect(r).toEqual({ provider: "openai", providerKeys: { openai: "sk-x" } });
    });

    it("explicit provider, key absent → MissingProviderKeyError naming the var", () => {
      expect(() => resolveProviderKeys({ provider: "openai" }, {})).toThrow(MissingProviderKeyError);
      try {
        resolveProviderKeys({ provider: "anthropic" }, {});
      } catch (e) {
        expect((e as MissingProviderKeyError).envVar).toBe("ANTHROPIC_API_KEY");
      }
    });

    it("keyless provider (ollama) needs no key", () => {
      expect(resolveProviderKeys({ provider: "ollama" }, {})).toEqual({
        provider: "ollama",
        providerKeys: {}
      });
    });

    it("provider-less: picks the highest-preference provider whose key is present", () => {
      const r = resolveProviderKeys({ tier: "fast" }, { OPENAI_API_KEY: "sk-x" });
      expect(r.provider).toBe("openai");
      // anthropic outranks openai in preference order when both are present:
      const r2 = resolveProviderKeys({ tier: "fast" }, { OPENAI_API_KEY: "a", ANTHROPIC_API_KEY: "b" });
      expect(r2.provider).toBe("anthropic");
    });

    it("provider-less with no keys → NoProviderInEnvError", () => {
      expect(() => resolveProviderKeys({ tier: "balanced" }, {})).toThrow(NoProviderInEnvError);
    });

    it("a custom baseURL never receives the provider's default key", () => {
      const env = {
        [API_KEY_ENV_ALLOWLIST_ENV]: "VLLM_KEY,MISSING_KEY",
        OPENAI_API_KEY: "sk-public-openai",
        VLLM_KEY: "vllm-secret"
      };
      // keyless endpoint: OPENAI_API_KEY is present but must not be picked up
      expect(
        resolveProviderKeys(
          { provider: "openai", model: "llama", baseURL: "http://vllm.internal/v1" },
          env
        )
      ).toEqual({ provider: "openai", providerKeys: {} });
      // keyed endpoint: only the variable named by apiKeyEnv
      expect(
        resolveProviderKeys(
          { provider: "openai", baseURL: "http://vllm.internal/v1", apiKeyEnv: "VLLM_KEY" },
          env
        )
      ).toEqual({ provider: "openai", providerKeys: { openai: "vllm-secret" } });
      expect(() =>
        resolveProviderKeys({ baseURL: "http://vllm.internal/v1", apiKeyEnv: "MISSING_KEY" }, env)
      ).toThrow(MissingProviderKeyError);
    });

    it("apiKeyEnv overrides the default env var", () => {
      const r = resolveProviderKeys(
        { provider: "openai", apiKeyEnv: "CORP_KEY" },
        { [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_KEY", CORP_KEY: "k" }
      );
      expect(r.providerKeys).toEqual({ openai: "k" });
    });

    it("a named provider's apiKeyEnv is trimmed; a blank one means its default variable", () => {
      const env = { [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_KEY", CORP_KEY: "k", OPENAI_API_KEY: "o" };
      const openai = (apiKeyEnv: string): ModelSpec => ({ provider: "openai", apiKeyEnv });
      expect(resolveProviderKeys(openai(" CORP_KEY "), env).providerKeys).toEqual({ openai: "k" });
      expect(resolveProviderKeys(openai("  "), env).providerKeys).toEqual({ openai: "o" });
    });

    it("reads the same key aliases as the engine (GOOGLE_API_KEY, HUGGINGFACE_API_KEY)", () => {
      expect(resolveProviderKeys({ provider: "google" }, { GOOGLE_API_KEY: "g" }).providerKeys).toEqual({
        google: "g"
      });
      expect(resolveProviderKeys({ provider: "huggingface" }, { HF_TOKEN: "h" }).providerKeys).toEqual({
        huggingface: "h"
      });
      expect(
        resolveProviderKeys({ provider: "huggingface" }, { HUGGINGFACE_API_KEY: "h2" }).providerKeys
      ).toEqual({ huggingface: "h2" });
      expect(resolveProviderKeys({ tier: "fast" }, { GOOGLE_API_KEY: "g" }).provider).toBe("google");
    });

    it("offline mode (AILU_LLM_MOCK=1) turns a missing key into a keyless call", () => {
      const offline = { AILU_LLM_MOCK: "1" };
      expect(resolveProviderKeys({ provider: "openai" }, offline)).toEqual({ provider: "openai", providerKeys: {} });
      expect(resolveProviderKeys({ tier: "fast" }, offline).providerKeys).toEqual({});
      // A key that IS set still wins.
      expect(resolveProviderKeys({ provider: "openai" }, { ...offline, OPENAI_API_KEY: "k" }).providerKeys).toEqual({
        openai: "k"
      });
    });
  });

  // Every provider whose key is read from the environment, in the engine's preference order.
  const KEYED: Array<[ProviderSlug, string]> = [
    ["anthropic", "ANTHROPIC_API_KEY"],
    ["openai", "OPENAI_API_KEY"],
    ["google", "GEMINI_API_KEY"],
    ["mistral", "MISTRAL_API_KEY"],
    ["openrouter", "OPENROUTER_API_KEY"],
    ["minimax", "MINIMAX_API_KEY"],
    ["huggingface", "HF_TOKEN"]
  ];

  describe("known providers and their messages", () => {
    const SLUGS: ProviderSlug[] = [
      "openai",
      "anthropic",
      "google",
      "mistral",
      "openrouter",
      "minimax",
      "huggingface",
      "ollama",
      "lmstudio"
    ];

    it.each(SLUGS)("%s is a known provider", (slug) => {
      expect(() => assertKnownProvider(slug)).not.toThrow();
    });

    it("an unknown provider names itself and lists every known one, in the message and the hint", () => {
      let caught: unknown;
      try {
        assertKnownProvider("cohere");
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(UnknownProviderError);
      const error = caught as UnknownProviderError;
      expect(error.name).toBe("UnknownProviderError");
      expect(error.code).toBe("AILU_UNKNOWN_PROVIDER");
      expect(error.provider).toBe("cohere");
      expect([...error.knownProviders].sort()).toEqual([...SLUGS].sort());
      expect(error.message).toContain('Unknown provider "cohere"');
      expect(error.message).toContain("model.openaiCompatible");
      expect(error.hint).toContain("model.openaiCompatible");
      for (const slug of SLUGS) {
        expect(error.message).toContain(slug);
        expect(error.hint).toContain(slug);
      }
    });
  });

  describe("provider keys by provider", () => {
    const SECRET = "synthetic-secret-0001";

    it.each(KEYED)("%s reads its key from %s", (provider, envVar) => {
      expect(DEFAULT_KEY_ENV[provider]).toBe(envVar);
      expect(resolveProviderKeys({ provider }, { [envVar]: SECRET })).toEqual({
        provider,
        providerKeys: { [provider]: SECRET }
      });
    });

    it.each(KEYED)("%s without a key names %s and no key value", (provider, envVar) => {
      const others = Object.fromEntries(
        KEYED.filter(([other]) => other !== provider).map(([, name]) => [name, SECRET])
      );
      let caught: unknown;
      try {
        resolveProviderKeys({ provider }, others);
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(MissingProviderKeyError);
      const error = caught as MissingProviderKeyError;
      expect(error.name).toBe("MissingProviderKeyError");
      expect(error.code).toBe("AILU_MISSING_PROVIDER_KEY");
      expect(error.provider).toBe(provider);
      expect(error.envVar).toBe(envVar);
      expect(error.message).toContain(provider);
      expect(error.message).toContain(envVar);
      expect(error.hint).toContain(envVar);
      expect(error.hint).toContain("apiKeyEnv");
      expect(error.message).not.toContain(SECRET);
      expect(error.hint).not.toContain(SECRET);
    });

    it.each(["ollama", "lmstudio"] as const)("%s is keyless, whatever else is set", (provider) => {
      const everyKey = Object.fromEntries(KEYED.map(([, name]) => [name, SECRET]));
      expect(resolveProviderKeys({ provider }, {})).toEqual({ provider, providerKeys: {} });
      expect(resolveProviderKeys({ provider }, everyKey)).toEqual({ provider, providerKeys: {} });
    });

    it("an empty key counts as unset, for the variable and for its alias", () => {
      expect(() => resolveProviderKeys({ provider: "openai" }, { OPENAI_API_KEY: "" })).toThrow(
        MissingProviderKeyError
      );
      expect(
        resolveProviderKeys({ provider: "google" }, { GEMINI_API_KEY: "", GOOGLE_API_KEY: "g" })
          .providerKeys
      ).toEqual({ google: "g" });
      expect(
        resolveProviderKeys({ tier: "fast" }, { ANTHROPIC_API_KEY: "", OPENAI_API_KEY: "o" })
      ).toEqual({ provider: "openai", providerKeys: { openai: "o" } });
    });

    it("a named apiKeyEnv is the only variable read: the provider's aliases are not a fallback", () => {
      const env = {
        [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_KEY",
        GEMINI_API_KEY: SECRET,
        GOOGLE_API_KEY: SECRET,
        HF_TOKEN: SECRET,
        HUGGINGFACE_API_KEY: SECRET
      };
      for (const provider of ["google", "huggingface"] as const) {
        let caught: unknown;
        try {
          resolveProviderKeys({ provider, apiKeyEnv: "CORP_KEY" }, env);
        } catch (error) {
          caught = error;
        }
        expect(caught).toBeInstanceOf(MissingProviderKeyError);
        expect((caught as MissingProviderKeyError).envVar).toBe("CORP_KEY");
      }
    });

    it("a blank baseURL is no custom endpoint: the provider's own key is used", () => {
      expect(
        resolveProviderKeys({ provider: "openai", baseURL: "   " }, { OPENAI_API_KEY: SECRET })
      ).toEqual({ provider: "openai", providerKeys: { openai: SECRET } });
    });

    it("a custom endpoint's missing key names the variable, never the endpoint or another key", () => {
      const url = "https://models.synthetic.example/v1";
      const env = { [API_KEY_ENV_ALLOWLIST_ENV]: "ENDPOINT_KEY", OPENAI_API_KEY: SECRET };
      let caught: unknown;
      try {
        resolveProviderKeys({ baseURL: url, apiKeyEnv: "ENDPOINT_KEY" }, env);
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(MissingProviderKeyError);
      const error = caught as MissingProviderKeyError;
      expect(error.envVar).toBe("ENDPOINT_KEY");
      expect(error.provider).toBe("openai");
      for (const text of [error.message, error.hint]) {
        expect(text).not.toContain(url);
        expect(text).not.toContain("synthetic.example");
        expect(text).not.toContain(SECRET);
      }
      // An empty value is as missing as an unset one.
      expect(() =>
        resolveProviderKeys({ baseURL: url, apiKeyEnv: "ENDPOINT_KEY" }, { ...env, ENDPOINT_KEY: "" })
      ).toThrow(MissingProviderKeyError);
    });

    it("a custom endpoint keeps the provider the spec names", () => {
      const env = { [API_KEY_ENV_ALLOWLIST_ENV]: "ENDPOINT_KEY", ENDPOINT_KEY: SECRET };
      expect(
        resolveProviderKeys({ provider: "mistral", baseURL: "http://endpoint.test/v1" }, env)
      ).toEqual({ provider: "mistral", providerKeys: {} });
      expect(
        resolveProviderKeys(
          { provider: "mistral", baseURL: "http://endpoint.test/v1", apiKeyEnv: "ENDPOINT_KEY" },
          env
        )
      ).toEqual({ provider: "mistral", providerKeys: { mistral: SECRET } });
      expect(() =>
        resolveProviderKeys({ provider: "nope" as ProviderSlug, baseURL: "http://endpoint.test/v1" }, env)
      ).toThrow(UnknownProviderError);
    });
  });

  describe("provider-less resolution", () => {

    it("each provider wins over every provider after it, and wins alone", () => {
      KEYED.forEach(([provider], index) => {
        const env = Object.fromEntries(KEYED.slice(index).map(([, name]) => [name, `key-${index}`]));
        expect(resolveProviderKeys({ tier: "fast" }, env)).toEqual({
          provider,
          providerKeys: { [provider]: `key-${index}` }
        });
      });
    });

    it("no key at all lists the variables it looked at, in preference order", () => {
      const names = KEYED.map(([, name]) => name);
      let caught: unknown;
      try {
        resolveProviderKeys({ tier: "balanced" }, { OLLAMA_API_KEY: "ignored" });
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(NoProviderInEnvError);
      const error = caught as NoProviderInEnvError;
      expect(error.name).toBe("NoProviderInEnvError");
      expect(error.code).toBe("AILU_NO_PROVIDER_IN_ENV");
      expect(error.checkedVars).toEqual(names);
      expect(error.message).toContain(names.join(", "));
      expect(error.hint).toContain(names.join(", "));
      expect(error.hint).toContain("model.openai");
    });

    it("offline mode with no key falls back to the first provider of the order, keyless", () => {
      expect(resolveProviderKeys({ tier: "fast" }, { AILU_LLM_MOCK: "1" })).toEqual({
        provider: "anthropic",
        providerKeys: {}
      });
    });

    it("only AILU_LLM_MOCK=1 turns offline mode on", () => {
      for (const value of ["0", "true", "yes", ""]) {
        const env = { AILU_LLM_MOCK: value };
        expect(() => resolveProviderKeys({ provider: "openai" }, env)).toThrow(
          MissingProviderKeyError
        );
        expect(() => resolveProviderKeys({ tier: "fast" }, env)).toThrow(NoProviderInEnvError);
      }
    });
  });

  describe("model strings and declarations", () => {
    it("splits a model string on its first colon: a model id keeps its own colons", () => {
      expect(parseModelString("ollama:llama3:8b")).toEqual({ provider: "ollama", model: "llama3:8b" });
      expect(parseModelString("openai:ft:gpt-4o:org::abc")).toEqual({
        provider: "openai",
        model: "ft:gpt-4o:org::abc"
      });
      expect(parseModelString("openai:")).toEqual({ provider: "openai" });
    });

    it.each(["fast", "balanced", "frontier", "creative"] as const)(
      "%s after the colon is a tier, not a model id",
      (tier) => {
        expect(parseModelString(`anthropic:${tier}`)).toEqual({ provider: "anthropic", tier });
      }
    );

    it("a model wraps a copy of its spec and freezes it", () => {
      const input: ModelSpec = { provider: "openai", model: "gpt-4o" };
      const wrapped = model(input);
      input.model = "changed-later";
      expect(wrapped.toSpec()).toEqual({ provider: "openai", model: "gpt-4o" });
      expect(Object.isFrozen(wrapped.toSpec())).toBe(true);
    });

    it.each([
      ["openai", "openai"],
      ["anthropic", "anthropic"],
      ["gemini", "google"],
      ["mistral", "mistral"],
      ["ollama", "ollama"],
      ["openrouter", "openrouter"],
      ["minimax", "minimax"],
      ["huggingface", "huggingface"],
      ["lmstudio", "lmstudio"]
    ] as const)("model.%s declares the %s provider, with its four tiers", (name, slug) => {
      const entry = model[name];
      expect(entry("id").toSpec()).toEqual({ provider: slug, model: "id" });
      expect(entry().toSpec()).toEqual({ provider: slug });
      expect(entry.fast.toSpec()).toEqual({ provider: slug, tier: "fast" });
      expect(entry.balanced.toSpec()).toEqual({ provider: slug, tier: "balanced" });
      expect(entry.frontier.toSpec()).toEqual({ provider: slug, tier: "frontier" });
      expect(entry.creative.toSpec()).toEqual({ provider: slug, tier: "creative" });
    });

    it("provider-less tier handles carry only their tier", () => {
      expect(model.fast.toSpec()).toEqual({ tier: "fast" });
      expect(model.balanced.toSpec()).toEqual({ tier: "balanced" });
      expect(model.frontier.toSpec()).toEqual({ tier: "frontier" });
      expect(model.creative.toSpec()).toEqual({ tier: "creative" });
    });

    it("a provider call forwards both endpoint options", () => {
      expect(
        model.openai("gpt-4o", { baseURL: "http://endpoint.test/v1", apiKeyEnv: "ENDPOINT_KEY" }).toSpec()
      ).toEqual({
        provider: "openai",
        model: "gpt-4o",
        baseURL: "http://endpoint.test/v1",
        apiKeyEnv: "ENDPOINT_KEY"
      });
    });

    it("openaiCompatible forwards its key variable and tier, and adds nothing else", () => {
      expect(
        openaiCompatible("m", { baseURL: "http://endpoint.test/v1", apiKeyEnv: "ENDPOINT_KEY", tier: "fast" })
          .toSpec()
      ).toEqual({
        provider: "openai",
        model: "m",
        baseURL: "http://endpoint.test/v1",
        apiKeyEnv: "ENDPOINT_KEY",
        tier: "fast"
      });
      expect(openaiCompatible("m").toSpec()).toEqual({ provider: "openai", model: "m" });
      expect(
        model
          .openaiCompatible({ baseURL: "http://endpoint.test/v1", model: "m", apiKeyEnv: "ENDPOINT_KEY" })
          .toSpec()
      ).toEqual({
        provider: "openai",
        model: "m",
        baseURL: "http://endpoint.test/v1",
        apiKeyEnv: "ENDPOINT_KEY"
      });
    });
  });

  describe("the apiKeyEnv allow-list (AILU_API_KEY_ENV_ALLOWLIST)", () => {
    it("keeps the matcher off the package root", () => {
      const exported: Record<string, unknown> = root;
      expect(exported.parseApiKeyEnvAllowlist).toBeUndefined();
      expect(exported.apiKeyEnvAllowed).toBeUndefined();
      expect(exported.assertApiKeyEnvAllowed).toBeUndefined();
      expect(exported.namedApiKeyEnv).toBeUndefined();
    });

    it("unset: explicit names are refused before reading, including padded names", () => {
      const reads: string[] = [];
      const env = new Proxy<Record<string, string | undefined>>(
        {},
        {
          get(_target, name: string) {
            reads.push(name);
            if (name !== API_KEY_ENV_ALLOWLIST_ENV) throw new Error("host secret read");
            return undefined;
          }
        }
      );
      for (const apiKeyEnv of ["DATABASE_URL", " OPENAI_API_KEY ", "MISSING_KEY"]) {
        for (const spec of [
          { baseURL: "http://endpoint.test/v1", apiKeyEnv },
          { provider: "openai" as const, apiKeyEnv }
        ]) {
          expect(() => resolveProviderKeys(spec, env)).toThrow(ApiKeyEnvNotAllowedError);
        }
      }
      expect(reads).toEqual(Array<string>(6).fill(API_KEY_ENV_ALLOWLIST_ENV));
      expect(resolveProviderKeys({ baseURL: "http://endpoint.test/v1" }, env).providerKeys).toEqual(
        {}
      );
      expect(
        resolveProviderKeys({ baseURL: "http://endpoint.test/v1", apiKeyEnv: "  " }, env)
          .providerKeys
      ).toEqual({});
    });

    it("set: a custom endpoint's apiKeyEnv outside the list is refused, set or not", () => {
      const env = {
        [API_KEY_ENV_ALLOWLIST_ENV]: "AILU_ENDPOINT_*",
        DATABASE_URL: "postgres://user:hunter2@db",
        AILU_ENDPOINT_VLLM: "vllm-secret"
      };
      const refuse = (apiKeyEnv: string): ApiKeyEnvNotAllowedError => {
        try {
          resolveProviderKeys({ baseURL: "http://vllm.internal/v1", apiKeyEnv }, env);
        } catch (error) {
          if (error instanceof ApiKeyEnvNotAllowedError) return error;
          throw error;
        }
        throw new Error(`expected ${apiKeyEnv} to be refused`);
      };
      const refused = refuse("DATABASE_URL");
      expect(refused.code).toBe("AILU_API_KEY_ENV_NOT_ALLOWED");
      expect(refused.envVar).toBe("DATABASE_URL");
      expect(refused.message).toContain("DATABASE_URL");
      expect(refused.message).toContain("AILU_API_KEY_ENV_ALLOWLIST");
      expect(refused.message).not.toContain("hunter2");
      expect(refused.message).not.toContain("AILU_ENDPOINT_*");
      expect(refuse("AILU_TEST_NOT_SET").envVar).toBe("AILU_TEST_NOT_SET");
      // An allowed name is read; a keyless endpoint needs no entry.
      const endpoint = (apiKeyEnv?: string): ModelSpec => ({
        baseURL: "http://vllm.internal/v1",
        apiKeyEnv
      });
      expect(resolveProviderKeys(endpoint("AILU_ENDPOINT_VLLM"), env).providerKeys).toEqual({
        openai: "vllm-secret"
      });
      expect(resolveProviderKeys(endpoint(), env).providerKeys).toEqual({});
      // Allowed but missing is still a missing key.
      expect(() => resolveProviderKeys(endpoint("AILU_ENDPOINT_NONE"), env)).toThrow(
        MissingProviderKeyError
      );
    });

    it("set to empty: no apiKeyEnv is allowed", () => {
      expect(() =>
        resolveProviderKeys(
          { baseURL: "http://vllm.internal/v1", apiKeyEnv: "VLLM_KEY" },
          { [API_KEY_ENV_ALLOWLIST_ENV]: "", VLLM_KEY: "v" }
        )
      ).toThrow(ApiKeyEnvNotAllowedError);
    });

    it("set: a named provider's apiKeyEnv follows the rule; its default variable does not", () => {
      const env = {
        [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_*",
        CORP_KEY: "k",
        HOST_SECRET: "s",
        OPENAI_API_KEY: "o"
      };
      const openai = (apiKeyEnv?: string): ModelSpec => ({ provider: "openai", apiKeyEnv });
      expect(resolveProviderKeys(openai("CORP_KEY"), env).providerKeys).toEqual({ openai: "k" });
      expect(() => resolveProviderKeys(openai("HOST_SECRET"), env)).toThrow(
        ApiKeyEnvNotAllowedError
      );
      // The provider's own variable is not an apiKeyEnv: the list does not apply to it.
      expect(resolveProviderKeys(openai(), env).providerKeys).toEqual({ openai: "o" });
    });
  });
});
