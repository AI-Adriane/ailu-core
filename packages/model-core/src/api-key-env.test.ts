import { describe, expect, it } from "vitest";

import {
  API_KEY_ENV_ALLOWLIST_ENV,
  ApiKeyEnvNotAllowedError,
  apiKeyEnvAllowed,
  assertApiKeyEnvAllowed,
  namedApiKeyEnv,
  parseApiKeyEnvAllowlist
} from "./api-key-env.js";

describe("the apiKeyEnv allow-list matcher", () => {
  it("is read from AILU_API_KEY_ENV_ALLOWLIST, the variable the engine reads", () => {
    expect(API_KEY_ENV_ALLOWLIST_ENV).toBe("AILU_API_KEY_ENV_ALLOWLIST");
  });

  const allowed = (raw: string, name: string): boolean =>
    apiKeyEnvAllowed(parseApiKeyEnvAllowlist(raw), name);

  it("matches exact names, case-sensitively", () => {
    expect(allowed("GATEWAY_KEY,VLLM_KEY", "GATEWAY_KEY")).toBe(true);
    expect(allowed("GATEWAY_KEY,VLLM_KEY", "VLLM_KEY")).toBe(true);
    expect(allowed("GATEWAY_KEY", "GATEWAY_KEY_2")).toBe(false);
    expect(allowed("GATEWAY_KEY", "GATEWAY")).toBe(false);
    expect(allowed("GATEWAY_KEY", "gateway_key")).toBe(false);
  });

  it("treats a trailing * as a prefix, and only a trailing one", () => {
    expect(allowed("AILU_ENDPOINT_*", "AILU_ENDPOINT_VLLM")).toBe(true);
    expect(allowed("AILU_ENDPOINT_*", "AILU_ENDPOINT_")).toBe(true);
    expect(allowed("AILU_ENDPOINT_*", "AILU_ENDPOINT")).toBe(false);
    expect(allowed("AILU_ENDPOINT_*", "OPENAI_API_KEY")).toBe(false);
    expect(allowed("AILU_*_KEY", "AILU_VLLM_KEY")).toBe(false);
  });

  it("trims entries and ignores blank ones; an empty list allows none", () => {
    expect(allowed(" GATEWAY_KEY , ,AILU_ENDPOINT_* ,", "GATEWAY_KEY")).toBe(true);
    expect(allowed(" GATEWAY_KEY , ,AILU_ENDPOINT_* ,", "AILU_ENDPOINT_X")).toBe(true);
    for (const raw of ["", "   ", ",", " , "]) {
      expect(allowed(raw, "GATEWAY_KEY")).toBe(false);
      expect(allowed(raw, "")).toBe(false);
    }
  });
});

describe("the apiKeyEnv error and guard", () => {
  it("names the variable and the operator variable, in the message and the hint", () => {
    const error = new ApiKeyEnvNotAllowedError("HOST_SECRET");
    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("ApiKeyEnvNotAllowedError");
    expect(error.code).toBe("AILU_API_KEY_ENV_NOT_ALLOWED");
    expect(error.envVar).toBe("HOST_SECRET");
    expect(error.message).toContain('"HOST_SECRET"');
    expect(error.message).toContain(API_KEY_ENV_ALLOWLIST_ENV);
    expect(error.hint).toContain(API_KEY_ENV_ALLOWLIST_ENV);
    expect(error.hint).toContain('"HOST_SECRET"');
    expect(error.cause).toBeUndefined();
    expect("cause" in error).toBe(false);
  });

  it("keeps the engine's own wording and its error as the cause", () => {
    const engine = new Error("engine refusal");
    const error = new ApiKeyEnvNotAllowedError("HOST_SECRET", {
      message: "node 'writer' names HOST_SECRET",
      cause: engine
    });
    expect(error.message).toBe("node 'writer' names HOST_SECRET");
    expect(error.cause).toBe(engine);
    expect(error.hint).toContain('"HOST_SECRET"');
  });

  it("namedApiKeyEnv trims, and treats absent or blank as no name", () => {
    expect(namedApiKeyEnv(" CORP_KEY\t")).toBe("CORP_KEY");
    expect(namedApiKeyEnv(undefined)).toBeUndefined();
    expect(namedApiKeyEnv("")).toBeUndefined();
    expect(namedApiKeyEnv(" \t ")).toBeUndefined();
  });

  it("assertApiKeyEnvAllowed reads the operator variable and refuses an unlisted name", () => {
    expect(() =>
      assertApiKeyEnvAllowed("CORP_KEY", { [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_KEY" })
    ).not.toThrow();
    expect(() =>
      assertApiKeyEnvAllowed("OTHER", { [API_KEY_ENV_ALLOWLIST_ENV]: "CORP_KEY" })
    ).toThrow(ApiKeyEnvNotAllowedError);
    expect(() => assertApiKeyEnvAllowed("CORP_KEY", {})).toThrow(ApiKeyEnvNotAllowedError);
  });
});
