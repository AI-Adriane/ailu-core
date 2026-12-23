import { createServer, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";

import { ApiKeyEnvNotAllowedError, createGraph, model, rustEngineAvailable } from "./index.js";

/**
 * `model.openaiCompatible({ baseURL })` must reach THAT endpoint — on the graph path (agent node
 * in the Rust engine) and on `invoke()` — with the key named by `apiKeyEnv` only, never the
 * provider's public-API key.
 */

type SeenRequest = { url: string | undefined; authorization: string | undefined };

const readBody = (request: IncomingMessage): Promise<string> =>
  new Promise((resolve, reject) => {
    let body = "";
    request.on("data", (chunk: Buffer) => {
      body += chunk.toString("utf8");
    });
    request.on("end", () => resolve(body));
    request.on("error", reject);
  });

const describeIfRust = rustEngineAvailable() ? describe : describe.skip;

describeIfRust("custom OpenAI-compatible endpoint (baseURL)", () => {
  const seen: SeenRequest[] = [];
  const bodies: string[] = [];
  let server: Server;
  let baseURL = "";
  let redirectTo: string | undefined;
  const savedEnv: Record<string, string | undefined> = {};

  beforeAll(async () => {
    server = createServer((request, response) => {
      void readBody(request).then((body) => {
        bodies.push(body);
        seen.push({ url: request.url, authorization: request.headers.authorization });
        if (redirectTo !== undefined) {
          response.writeHead(307, { location: redirectTo });
          response.end();
          return;
        }
        response.setHeader("content-type", "application/json");
        response.end(
          JSON.stringify({
            model: "llama-3",
            choices: [
              {
                message: { role: "assistant", content: "served by the custom endpoint" },
                finish_reason: "stop"
              }
            ],
            usage: { prompt_tokens: 1, completion_tokens: 1 }
          })
        );
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    baseURL = `http://127.0.0.1:${(server.address() as AddressInfo).port}/v1`;
  });

  afterAll(async () => {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  });

  beforeEach(() => {
    bodies.length = 0;
    seen.length = 0;
    redirectTo = undefined;
    for (const key of [
      "OPENAI_API_KEY",
      "AILU_TEST_ENDPOINT_KEY",
      "AILU_API_KEY_ENV_ALLOWLIST",
      "AILU_MODEL_ENDPOINT_ALLOWLIST"
    ]) {
      savedEnv[key] = process.env[key];
    }
    // A public OpenAI key is present: it must never be sent to the custom endpoint.
    process.env.OPENAI_API_KEY = "sk-public-openai";
    process.env.AILU_TEST_ENDPOINT_KEY = "endpoint-secret";
    process.env.AILU_MODEL_ENDPOINT_ALLOWLIST = baseURL;
    process.env.AILU_API_KEY_ENV_ALLOWLIST = "AILU_TEST_ENDPOINT_KEY";
  });

  afterEach(() => {
    for (const [key, value] of Object.entries(savedEnv)) {
      if (value === undefined) {
        delete process.env[key];
      } else {
        process.env[key] = value;
      }
    }
  });

  const endpoint = () => model.openaiCompatible({ baseURL, model: "llama-3" });
  const agent = async (media: unknown) => {
    const app = createGraph({ name: "media" })
      .channel("media", { type: "json" })
      .agentNode("read", {
        model: endpoint(),
        inputBlocksChannel: "media",
        prompt: { system: "" },
        maxIterations: 1
      })
      .compile();
    const outputs: unknown[] = [];
    app.onEvent((event) => {
      if (event.type === "node_completed" && event.nodeId === "read") outputs.push(event.output);
    });
    const result = await app.run({ media });
    expect(result.status).toBe("completed");
    expect(result.checkpointId).toBeTruthy();
    expect(outputs).toEqual([{ agentResult: result.channels.agentResult }]);
    return result.channels.agentResult;
  };
  const invoke = (contentBlocks?: unknown[]) => {
    const message = { role: "user" as const, content: "read", contentBlocks };
    return endpoint().invoke([message]);
  };
  // Full request bytes from 3.0.1, including the state left after excluding the bound channel.
  const wire = (content: unknown) =>
    JSON.stringify({
      max_tokens: 16000,
      messages: [{ content, role: "user" }],
      model: "llama-3"
    });
  const seed = 'Input: null\nState: {"__approvalIds":[],"__approvedTools":null,"agentResult":null}';
  const record = { id: "doc", content: "bulky", embedding: [1, 0] };
  it.each([
    { media: null },
    { media: "bulky" },
    { media: [record] },
    { media: [{ ...record, type: "file" }] },
    { media: [{ ...record, type: "file", source: "notion" }] },
    { media: [{ ...record, type: "file", source: { provider: "drive", page: 3 } }] },
    { media: [{ ...record, type: "file", source: { kind: 1, type: null } }] },
    { media: [{ ...record, type: "file", data: "Zg==", mimeType: "text/plain" }] },
    { media: [{ ...record, type: "image_url" }] }
  ])("keeps a non-media channel out of the request: $media", async ({ media }) => {
    await agent(media);
    expect(bodies).toEqual([wire(seed)]);
  });

  it.each([
    ...["image", "audio", "file"].map((type) => ({ type, source: { kind: "unknown" } })),
    { type: "file", source: { type: "unknown" } },
    { type: "image", data: "iVBORw==", mimeType: "image/png" },
    { type: "image", data: "iVBORw==", mediaType: "image/png" },
    { type: "audio", data: "UklGRg==", mimeType: "audio/wav" },
    { type: "audio", data: "UklGRg==", mediaType: "audio/wav" },
    { type: "image", image: "data:image/png;base64,iVBORw==" },
    { type: "image_url", image_url: { url: "https://example.invalid/image" } },
    { type: "input_image", image_url: "https://example.invalid/image" }
  ])("rejects unreadable $type after a valid text block before HTTP", async (block) => {
    const blocks = [{ type: "text", text: "read" }, block];
    expect(await agent(blocks)).toMatchObject({
      error: expect.stringMatching(/invalid input blocks/)
    });
    await expect(invoke(blocks)).rejects.toThrow(/invalid LLM request/);
    expect(bodies).toEqual([]);
  });

  it("refuses a missing artifact with and without a resolver before HTTP", async () => {
    const source = { kind: "artifact", artifactId: "missing", mediaType: "image/png" };
    const blocks = [
      { type: "text", text: "read" },
      { type: "image", source }
    ];
    expect(await agent(blocks)).toMatchObject({
      error: expect.stringMatching(/artifact .*not found/)
    });
    await expect(invoke(blocks)).rejects.toThrow(/artifact .*not found/);
    expect(bodies).toEqual([]);
  });

  it.each([
    { kind: "url", mediaType: "image/x-local", url: "https://example.invalid/image" },
    { kind: "base64", mediaType: "image/bmp", data: "Qk0=" },
    { kind: "base64", mediaType: "image/jpg", data: "/9j/2Q==" },
    {
      kind: "base64",
      mediaType: "image/png",
      data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    }
  ])("preserves $mediaType request bytes at both entry points", async (source) => {
    const blocks = [{ type: "image", source }];
    const url = source.url ?? `data:${source.mediaType};base64,${source.data}`;
    const part = { image_url: { url }, type: "image_url" };
    await agent(blocks);
    await invoke(blocks);
    expect(bodies).toEqual([wire([{ text: seed, type: "text" }, part]), wire([part])]);
  });

  it("keeps text and a 5 MiB inline PDF unchanged on the standalone path", async () => {
    const bytes = Buffer.alloc(5 * 1024 * 1024);
    bytes.write("%PDF-1.7\n");
    const data = bytes.toString("base64");
    await invoke();
    await invoke([
      { type: "file", source: { kind: "base64", mediaType: "application/pdf", data } }
    ]);
    expect(bodies).toEqual([
      wire("read"),
      wire([{ file: { file_data: "data:application/pdf;base64," + data }, type: "file" }])
    ]);
  });

  it("an agent node sends its request to the baseURL with the apiKeyEnv key", async () => {
    const app = createGraph({ name: "custom-endpoint-agent" })
      .agentNode("reply", {
        model: model.openaiCompatible({
          baseURL,
          model: "llama-3",
          apiKeyEnv: "AILU_TEST_ENDPOINT_KEY"
        }),
        prompt: { system: "Be brief." },
        maxIterations: 1
      })
      .compile();

    const result = await app.run({ question: "hi" });

    expect(result.status).toBe("completed");
    expect(seen).toEqual([
      { url: "/v1/chat/completions", authorization: "Bearer endpoint-secret" }
    ]);
  });

  it("an agent whose apiKeyEnv is refused throws ApiKeyEnvNotAllowedError", async () => {
    process.env.AILU_API_KEY_ENV_ALLOWLIST = "AILU_TEST_ALLOWED_*";
    const app = createGraph({ name: "custom-endpoint-refused" })
      .agentNode("reply", {
        model: model.openaiCompatible({
          baseURL,
          model: "llama-3",
          apiKeyEnv: "AILU_TEST_ENDPOINT_KEY"
        }),
        prompt: { system: "Be brief." },
        maxIterations: 1
      })
      .compile();

    const failure: unknown = await app.run({ question: "hi" }).then(
      () => undefined,
      (error: unknown) => error
    );

    expect(failure).toBeInstanceOf(ApiKeyEnvNotAllowedError);
    const refused = failure as ApiKeyEnvNotAllowedError;
    expect(refused.code).toBe("AILU_API_KEY_ENV_NOT_ALLOWED");
    expect(refused.envVar).toBe("AILU_TEST_ENDPOINT_KEY");
    expect(refused.message).toContain("agent node 'reply'");
    expect(refused.message).not.toContain("endpoint-secret");
    expect(seen).toEqual([]);
  });

  it.each([undefined, "", " , "])(
    "denies graph and invoke() named secrets with policy %s before HTTP",
    async (policy) => {
      if (policy === undefined) delete process.env.AILU_API_KEY_ENV_ALLOWLIST;
      else process.env.AILU_API_KEY_ENV_ALLOWLIST = policy;
      for (const apiKeyEnv of ["OPENAI_API_KEY", " AILU_TEST_ENDPOINT_KEY "]) {
        const endpoint = model.openaiCompatible({ baseURL, model: "llama-3", apiKeyEnv });
        const app = createGraph({ name: "custom-endpoint-default-deny" })
          .agentNode("reply", {
            model: endpoint,
            prompt: { system: "Be brief." },
            maxIterations: 1
          })
          .compile();
        await expect(app.run({ question: "hi" })).rejects.toBeInstanceOf(ApiKeyEnvNotAllowedError);
        await expect(endpoint.invoke("hi")).rejects.toBeInstanceOf(ApiKeyEnvNotAllowedError);
      }
      expect(seen).toEqual([]);
    }
  );

  it("invoke() sends an explicitly allowed key", async () => {
    const response = await model
      .openaiCompatible({
        baseURL,
        model: "llama-3",
        apiKeyEnv: "AILU_TEST_ENDPOINT_KEY"
      })
      .invoke("hi");
    expect(response.content).toBe("served by the custom endpoint");
    expect(seen).toEqual([
      { url: "/v1/chat/completions", authorization: "Bearer endpoint-secret" }
    ]);
  });

  it("invoke() sends its request to the baseURL, keyless when no apiKeyEnv is named", async () => {
    const response = await model.openaiCompatible({ baseURL, model: "llama-3" }).invoke("hi");

    expect(response.content).toBe("served by the custom endpoint");
    expect(seen).toEqual([{ url: "/v1/chat/completions", authorization: undefined }]);
  });

  it("denies graph and standalone custom destinations before sending a request", async () => {
    delete process.env.AILU_MODEL_ENDPOINT_ALLOWLIST;
    const endpoint = model.openaiCompatible({ baseURL, model: "llama-3" });
    const app = createGraph({ name: "custom-endpoint-denied" })
      .agentNode("reply", { model: endpoint, prompt: { system: "Be brief." }, maxIterations: 1 })
      .compile();

    await expect(app.run({ question: "hi" })).rejects.toThrow("AILU_MODEL_ENDPOINT_NOT_ALLOWED");
    await expect(endpoint.invoke("hi")).rejects.toThrow("AILU_MODEL_ENDPOINT_NOT_ALLOWED");
    expect(seen).toEqual([]);
  });

  it("does not follow an authorized endpoint's redirect to an unauthorized path", async () => {
    redirectTo = `${baseURL}/forbidden`;
    await expect(
      model.openaiCompatible({ baseURL, model: "llama-3" }).invoke("hi")
    ).rejects.toThrow("307");
    expect(seen).toEqual([{ url: "/v1/chat/completions", authorization: undefined }]);
  });
});
