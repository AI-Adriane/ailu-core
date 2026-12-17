import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

const manifest = (path: string): Record<string, unknown> =>
  JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8")) as Record<string, unknown>;

// 0.56.0 is the first @anthropic-ai/sdk whose `Stream.fromSSEResponse` takes the client. Older
// versions write a stream event that is not JSON to the console, whatever `logLevel` says.
// 1.x sends the API key as a bearer token and has not been tried against the API.
describe("@anthropic-ai/sdk range", () => {
  const range = { "@anthropic-ai/sdk": ">=0.56.0 <1.0.0" };

  it("is declared by llm-gateway as an optional dependency", () => {
    expect(manifest("../package.json").optionalDependencies).toMatchObject(range);
  });

  it("is declared by graph-sdk, which bundles the adapter, as an optional peer", () => {
    const graphSdk = manifest("../../graph-sdk/package.json");

    expect(graphSdk.peerDependencies).toEqual(range);
    expect(graphSdk.peerDependenciesMeta).toEqual({ "@anthropic-ai/sdk": { optional: true } });
    expect(graphSdk.dependencies).not.toHaveProperty(["@anthropic-ai/sdk"]);
  });
});
