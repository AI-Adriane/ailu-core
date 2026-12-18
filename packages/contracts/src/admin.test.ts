import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  ConnectorAppCredentialDtoSchema,
  LlmProviderKeyDtoSchema,
  LlmProviderSchema,
  SetConnectorAppCredentialDtoSchema,
  SetLlmProviderKeyDtoSchema
} from "./admin.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("LlmProviderSchema", () => {
  it("includes the keyless local providers", () => {
    expect(() => LlmProviderSchema.parse("ollama")).not.toThrow();
    expect(() => LlmProviderSchema.parse("lmstudio")).not.toThrow();
  });

  it("rejects an unknown provider", () => {
    expect(() => LlmProviderSchema.parse("not-a-provider")).toThrow();
  });
});

describe("SetLlmProviderKeyDtoSchema — keyless local providers", () => {
  it("accepts a body with only a baseUrl (the Ollama case)", () => {
    // A local server needs no credential; requiring apiKey made `ollama` impossible to configure.
    expect(() =>
      SetLlmProviderKeyDtoSchema.parse({ baseUrl: "http://127.0.0.1:11434/v1" })
    ).not.toThrow();
  });

  it("accepts a baseUrl plus a default model", () => {
    expect(() =>
      SetLlmProviderKeyDtoSchema.parse({
        baseUrl: "http://127.0.0.1:11434/v1",
        defaultModel: "llama3.1"
      })
    ).not.toThrow();
  });

  it("still rejects an EMPTY apiKey when one is supplied", () => {
    // Optional must not become "anything goes": a cloud provider can never store an empty secret.
    expect(() => SetLlmProviderKeyDtoSchema.parse({ apiKey: "" })).toThrow();
    expect(() =>
      SetLlmProviderKeyDtoSchema.parse({ apiKey: "", baseUrl: "https://api.openai.com/v1" })
    ).toThrow();
  });

  it("still accepts the cloud-provider shape it always accepted", () => {
    const parsed = SetLlmProviderKeyDtoSchema.parse({
      apiKey: "sk-live-secret",
      baseUrl: "https://openrouter.ai/api/v1",
      defaultModel: "anthropic/claude-3.5-sonnet"
    });
    expect(parsed.apiKey).toBe("sk-live-secret");
    expect(parsed.baseUrl).toBe("https://openrouter.ai/api/v1");
  });

  it("leaves apiKey undefined rather than defaulting it", () => {
    const parsed = SetLlmProviderKeyDtoSchema.parse({ baseUrl: "http://127.0.0.1:11434/v1" });
    expect(parsed.apiKey).toBeUndefined();
  });
});

describe("admin provider vocabulary and credentials", () => {
  it("lists every provider whose key an admin can set", () => {
    expect([...LlmProviderSchema.options].sort()).toEqual(
      [
        "openai",
        "anthropic",
        "mistral",
        "google",
        "openrouter",
        "minimax",
        "huggingface",
        "ollama",
        "lmstudio"
      ].sort()
    );
  });

  it("reports a provider with no key anywhere as not configured, from source none", () => {
    const dto = { provider: "openai", configured: false, source: "none" };
    expect(LlmProviderKeyDtoSchema.parse(dto)).toEqual(dto);
    const app = { provider: "slack", configured: false, source: "none" };
    expect(ConnectorAppCredentialDtoSchema.parse(app)).toEqual(app);
  });

  it("never stores an empty OAuth client id or secret", () => {
    expect(SetConnectorAppCredentialDtoSchema.parse({ clientId: "id", clientSecret: "s" })).toEqual(
      {
        clientId: "id",
        clientSecret: "s"
      }
    );
    expect(issues(SetConnectorAppCredentialDtoSchema, { clientId: "", clientSecret: "s" })).toEqual(
      ["clientId:too_small"]
    );
    expect(
      issues(SetConnectorAppCredentialDtoSchema, { clientId: "id", clientSecret: "" })
    ).toEqual(["clientSecret:too_small"]);
  });
});
