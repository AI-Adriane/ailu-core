import { afterEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import {
  type AppEnv,
  type AppEnvWithOptionalRedis,
  ConfigValidationError,
  getEnv,
  getEnvWithOptionalRedis,
  parseEnv,
  parseEnvWithOptionalRedis
} from "./index.js";

describe("parseEnv", () => {
  it("parses a valid environment", () => {
    const env = parseEnv({
      NODE_ENV: "local",
      PORT: "4000",
      DATABASE_URL: "postgres://localhost:5432/ailu",
      REDIS_URL: "redis://localhost:6379",
      JWT_SECRET: "super-secret",
      JWT_EXPIRY: "2h",
      LOG_LEVEL: "debug"
    });

    expect(env.PORT).toBe(4000);
    expect(env.NODE_ENV).toBe("local");
    expect(env.REDIS_URL).toBe("redis://localhost:6379");
    expect(env.LOG_LEVEL).toBe("debug");
  });

  it("throws when required variable is missing", () => {
    expect(() =>
      parseEnv({
        NODE_ENV: "local",
        REDIS_URL: "redis://localhost:6379",
        JWT_SECRET: "super-secret",
        LOG_LEVEL: "info"
      })
    ).toThrowError(ConfigValidationError);
  });

  it("applies default values", () => {
    const env = parseEnv({
      NODE_ENV: "staging",
      DATABASE_URL: "postgres://localhost:5432/ailu",
      REDIS_URL: "redis://localhost:6379",
      JWT_SECRET: "super-secret",
      // Required outside NODE_ENV=local by the fail-secure superRefine.
      WORKER_TOKEN: "staging-worker-secret"
    });

    expect(env.PORT).toBe(3000);
    expect(env.JWT_EXPIRY).toBe("1h");
    expect(env.LOG_LEVEL).toBe("info");
  });

  it("allows an absent WORKER_TOKEN in NODE_ENV=local", () => {
    const env = parseEnv({
      NODE_ENV: "local",
      DATABASE_URL: "postgres://localhost:5432/ailu",
      REDIS_URL: "redis://localhost:6379",
      JWT_SECRET: "super-secret"
    });

    expect(env.WORKER_TOKEN).toBeUndefined();
  });

  it("fails secure: rejects a missing WORKER_TOKEN outside NODE_ENV=local", () => {
    expect(() =>
      parseEnv({
        NODE_ENV: "production",
        DATABASE_URL: "postgres://localhost:5432/ailu",
        REDIS_URL: "redis://localhost:6379",
        JWT_SECRET: "super-secret"
      })
    ).toThrowError(ConfigValidationError);
  });

  it("accepts a WORKER_TOKEN outside NODE_ENV=local", () => {
    const env = parseEnv({
      NODE_ENV: "production",
      DATABASE_URL: "postgres://localhost:5432/ailu",
      REDIS_URL: "redis://localhost:6379",
      JWT_SECRET: "super-secret",
      WORKER_TOKEN: "prod-worker-secret"
    });

    expect(env.WORKER_TOKEN).toBe("prod-worker-secret");
  });
});

describe("REDIS_URL", () => {
  const required = {
    NODE_ENV: "local",
    DATABASE_URL: "postgres://db.test/ailu",
    JWT_SECRET: "test-only"
  };

  afterEach(() => vi.unstubAllEnvs());

  it("keeps REDIS_URL required for existing callers", () => {
    expectTypeOf<AppEnv["REDIS_URL"]>().toEqualTypeOf<string>();
    expectTypeOf(parseEnv).toEqualTypeOf<(source?: NodeJS.ProcessEnv) => AppEnv>();
    expectTypeOf(getEnv).toEqualTypeOf<() => AppEnv>();
    expect(() => parseEnv(required)).toThrowError(ConfigValidationError);
  });

  it("allows callers to opt into an environment without Redis", () => {
    expectTypeOf<AppEnvWithOptionalRedis["REDIS_URL"]>().toEqualTypeOf<string | undefined>();
    expectTypeOf(parseEnvWithOptionalRedis).returns.toEqualTypeOf<AppEnvWithOptionalRedis>();
    expectTypeOf(getEnvWithOptionalRedis).returns.toEqualTypeOf<AppEnvWithOptionalRedis>();
    expect(parseEnvWithOptionalRedis(required).REDIS_URL).toBeUndefined();
  });

  it.each(["redis://cache.test", "cache.test:6379", "   "])("preserves %j", (REDIS_URL) => {
    const source = { ...required, REDIS_URL };
    expect(parseEnv(source).REDIS_URL).toBe(REDIS_URL);
    expect(parseEnvWithOptionalRedis(source).REDIS_URL).toBe(REDIS_URL);
  });

  it("rejects an empty REDIS_URL", () => {
    const source = { ...required, REDIS_URL: "" };
    expect(() => parseEnv(source)).toThrowError(ConfigValidationError);
    expect(() => parseEnvWithOptionalRedis(source)).toThrowError(ConfigValidationError);
  });

  it("keeps the Redis address out of validation errors", () => {
    const source = { ...required, REDIS_URL: "redis://cache.test", DATABASE_URL: "" };
    for (const parse of [parseEnv, parseEnvWithOptionalRedis]) {
      expect(() => parse(source)).toThrowError(
        expect.objectContaining({ message: expect.not.stringContaining("cache.test") })
      );
    }
  });

  it.each(["staging", "production"])("enforces authentication without Redis in %s", (NODE_ENV) => {
    const source = { ...required, NODE_ENV, WORKER_TOKEN: "test-only" };
    expect(parseEnvWithOptionalRedis(source).REDIS_URL).toBeUndefined();
    expect(() => parseEnvWithOptionalRedis({ ...source, AUTH_DISABLED: "true" })).toThrowError(
      ConfigValidationError
    );
    expect(() => parseEnvWithOptionalRedis({ ...required, NODE_ENV })).toThrowError(
      ConfigValidationError
    );
  });

  it("caches each getter's first successful read independently", async () => {
    vi.resetModules();
    const config = await import("./index.js");
    for (const [key, value] of Object.entries(required)) {
      vi.stubEnv(key, value);
    }
    vi.stubEnv("REDIS_URL", "");
    expect(config.getEnvWithOptionalRedis).toThrowError(config.ConfigValidationError);

    vi.stubEnv("REDIS_URL", undefined);
    const optional = config.getEnvWithOptionalRedis();
    expect(optional.REDIS_URL).toBeUndefined();
    expect(config.getEnv).toThrowError(config.ConfigValidationError);

    vi.stubEnv("REDIS_URL", "redis://cache.test");
    const strict = config.getEnv();
    expect(strict.REDIS_URL).toBe("redis://cache.test");
    expect(config.getEnvWithOptionalRedis()).toBe(optional);

    vi.stubEnv("REDIS_URL", undefined);
    expect(config.getEnv()).toBe(strict);
  });
});
