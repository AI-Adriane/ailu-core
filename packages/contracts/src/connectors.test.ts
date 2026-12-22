import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  ConnectConnectorDtoSchema,
  ConnectionDtoSchema,
  ConnectorAuthKindSchema,
  ConnectorProviderDtoSchema
} from "./connectors.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("connector contracts", () => {
  it("lists a provider with no scopes and no connect-time fields when the catalogue omits them", () => {
    const parsed = ConnectorProviderDtoSchema.parse({
      id: "mcp",
      label: "MCP",
      authKind: "mcp",
      available: true
    });
    expect(parsed.scopes).toEqual([]);
    expect(parsed.configFields).toEqual([]);
  });

  it("knows the mcp and oauth2 auth kinds", () => {
    expect([...ConnectorAuthKindSchema.options].sort()).toEqual(["mcp", "oauth2"].sort());
  });

  it("only connects an MCP server by URL", () => {
    expect(
      ConnectConnectorDtoSchema.parse({ namespace: "n", mcpUrl: "https://x.test/mcp" }).mcpUrl
    ).toBe("https://x.test/mcp");
    expect(issues(ConnectConnectorDtoSchema, { namespace: "n", mcpUrl: "not a url" })).toEqual([
      "mcpUrl:invalid_string"
    ]);
  });

  it("describes a connection that has never synced with a null date", () => {
    const connection = {
      id: "c",
      namespace: "n",
      provider: "slack",
      authKind: "oauth2",
      status: "active",
      scopes: [],
      createdBy: "u",
      lastSyncAt: null,
      createdAt: "2026-01-01"
    };
    expect(ConnectionDtoSchema.parse(connection)).toEqual(connection);
  });
});

describe("connect body", () => {
  it("refuses a connection to no namespace", () => {
    expect(issues(ConnectConnectorDtoSchema, { namespace: "" })).toEqual(["namespace:too_small"]);
  });
});
