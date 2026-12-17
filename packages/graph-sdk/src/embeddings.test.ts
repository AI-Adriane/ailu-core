import { afterEach, describe, expect, it, vi } from "vitest";

import {
  createEmbeddings,
  EmbeddingsResponseError,
  EmbeddingsTransportError,
  MissingEmbeddingsKeyError,
  type EmbeddingsRequestBody
} from "./index.js";

describe("createEmbeddings requests", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("aborts an in-flight fetch with the caller's reason and leaves the client reusable", async () => {
    const controller = new AbortController();
    const reason = new DOMException("Deadline reached", "TimeoutError");
    const onAbort = vi.fn();
    const request = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValue(Response.json({ data: [{ embedding: [2] }] }))
      .mockImplementationOnce((_url, init) => {
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            onAbort();
            reject(new DOMException("Fetch aborted", "AbortError"));
          });
        });
      });
    const client = createEmbeddings({ apiKey: "fixture-key" });

    const first = client.embed(["first"], controller.signal);
    expect(request.mock.calls[0]?.[1]?.signal).toBe(controller.signal);
    controller.abort(reason);
    await expect(first).rejects.toBe(reason);
    expect(onAbort).toHaveBeenCalledOnce();

    await expect(client.embed(["second"])).resolves.toEqual([[2]]);
    expect(request.mock.calls[1]?.[1]?.signal).toBeUndefined();
  });

  it("never dispatches a request for an already aborted signal", async () => {
    const request = vi.spyOn(globalThis, "fetch").mockResolvedValue(Response.json({ data: [] }));
    const signal = AbortSignal.abort();
    const client = createEmbeddings({ apiKey: "fixture-key" });

    await expect(client.embed(["first"], signal)).rejects.toBe(signal.reason);
    expect(request).not.toHaveBeenCalled();
  });

  it("passes a separate signal to an injected transport only when supplied", async () => {
    const transport = vi.fn(() => ({ data: [{ embedding: [1] }] }));
    const signal = new AbortController().signal;
    const client = createEmbeddings({ transport });
    const body = { model: "mistral-embed", input: ["first"] };

    await expect(client.embed(["first"], signal)).resolves.toEqual([[1]]);
    expect(transport).toHaveBeenNthCalledWith(1, body, signal);
    await expect(client.embed(["first"])).resolves.toEqual([[1]]);
    expect(transport).toHaveBeenNthCalledWith(2, body);
  });

  it("refuses redirects and keeps fetch errors out of the transport error", async () => {
    const request = vi
      .spyOn(globalThis, "fetch")
      .mockRejectedValue(new TypeError("redirect refused: Authorization: Bearer fixture-key"));
    const client = createEmbeddings({ apiKey: "fixture-key" });

    const result = client.embed(["fixture-input"]);
    await expect(result).rejects.toBeInstanceOf(EmbeddingsTransportError);
    expect(request.mock.calls[0]?.[1]?.redirect).toBe("error");
    await expect(result).rejects.not.toThrow(/fixture-key|authorization|fixture-input/i);
  });

  it("reports network failures without exposing the URL or original cause", async () => {
    const baseUrl = "https://embeddings.invalid";
    vi.spyOn(globalThis, "fetch").mockRejectedValue(new TypeError(`ENOTFOUND ${baseUrl}`));
    const client = createEmbeddings({ apiKey: "fixture-key", baseUrl });

    const result = client.embed(["fixture-input"]);
    await expect(result).rejects.toBeInstanceOf(EmbeddingsTransportError);
    await expect(result).rejects.toThrow(/network error or refused redirect/i);
    await expect(result).rejects.not.toThrow(/ENOTFOUND|embeddings\.invalid|fixture-key/i);
    await expect(result).rejects.not.toHaveProperty("cause");
  });

  it("reports the HTTP status without echoing credentials or request data", async () => {
    const echoed = 'Authorization: Bearer fixture-key\n{"input":["fixture-input"]}';
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(echoed, { status: 401 }));
    const client = createEmbeddings({ apiKey: "fixture-key" });

    const result = client.embed(["fixture-input"]);
    await expect(result).rejects.toBeInstanceOf(EmbeddingsResponseError);
    await expect(result).rejects.toThrow(/401/);
    await expect(result).rejects.not.toThrow(/fixture-key|authorization|fixture-input/i);
  });

  it("keeps malformed JSON out of the response error", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response("fixture-key"));
    const client = createEmbeddings({ apiKey: "fixture-key" });

    const result = client.embed(["fixture-input"]);
    await expect(result).rejects.toBeInstanceOf(EmbeddingsResponseError);
    await expect(result).rejects.not.toThrow(/fixture-key/);
  });
});

describe("@ailu-ai/graph-sdk — createEmbeddings (injected transport, offline)", () => {
  it("returns the parsed vectors from an injected transport, preserving order", async () => {
    const seen: EmbeddingsRequestBody[] = [];
    const embeddings = createEmbeddings({
      transport: (body) => {
        seen.push(body);
        return {
          data: body.input.map((text, i) => ({ embedding: [text.length, i] }))
        };
      }
    });

    const vectors = await embeddings.embed(["a", "bb", "ccc"]);
    expect(vectors).toEqual([
      [1, 0],
      [2, 1],
      [3, 2]
    ]);
    // Default model + the texts as `input`.
    expect(seen).toEqual([{ model: "mistral-embed", input: ["a", "bb", "ccc"] }]);
  });

  it("honours an injected model and never calls the transport for an empty batch", async () => {
    let called = false;
    const embeddings = createEmbeddings({
      model: "custom-embed",
      transport: (body) => {
        called = true;
        return { data: body.input.map(() => ({ embedding: [0] })) };
      }
    });

    expect(await embeddings.embed([])).toEqual([]);
    expect(called).toBe(false);

    await embeddings.embed(["x"]);
    expect(called).toBe(true);
  });

  it("throws MissingEmbeddingsKeyError when no key and no transport are available", () => {
    const savedKey = process.env.MISTRAL_API_KEY;
    delete process.env.MISTRAL_API_KEY;
    try {
      expect(() => createEmbeddings()).toThrow(MissingEmbeddingsKeyError);
    } finally {
      if (savedKey === undefined) {
        delete process.env.MISTRAL_API_KEY;
      } else {
        process.env.MISTRAL_API_KEY = savedKey;
      }
    }
  });

  it("does not require a key when a transport is injected", () => {
    const savedKey = process.env.MISTRAL_API_KEY;
    delete process.env.MISTRAL_API_KEY;
    try {
      expect(() =>
        createEmbeddings({ transport: () => ({ data: [] }) })
      ).not.toThrow();
    } finally {
      if (savedKey === undefined) {
        delete process.env.MISTRAL_API_KEY;
      } else {
        process.env.MISTRAL_API_KEY = savedKey;
      }
    }
  });

  it("throws EmbeddingsResponseError on a malformed response shape", async () => {
    const embeddings = createEmbeddings({ transport: () => ({ notData: true }) });
    await expect(embeddings.embed(["x"])).rejects.toBeInstanceOf(EmbeddingsResponseError);
  });
});

describe("@ailu-ai/graph-sdk — createEmbeddings multi-provider (issue #541)", () => {
  it("defaults to mistral-embed when no provider is given (unchanged behavior)", async () => {
    const seen: EmbeddingsRequestBody[] = [];
    const embeddings = createEmbeddings({
      transport: (body) => {
        seen.push(body);
        return { data: [{ embedding: [1] }] };
      }
    });
    await embeddings.embed(["x"]);
    expect(seen).toEqual([{ model: "mistral-embed", input: ["x"] }]);
  });

  it("resolves the openai provider's own default model, never sending dimensions unless set", async () => {
    const seen: EmbeddingsRequestBody[] = [];
    const embeddings = createEmbeddings({
      provider: "openai",
      transport: (body) => {
        seen.push(body);
        return { data: [{ embedding: [1] }] };
      }
    });
    await embeddings.embed(["x"]);
    expect(seen).toEqual([{ model: "text-embedding-3-small", input: ["x"] }]);
  });

  it("includes dimensions in the request body only when explicitly set", async () => {
    const seen: EmbeddingsRequestBody[] = [];
    const embeddings = createEmbeddings({
      provider: "openai",
      dimensions: 1024,
      transport: (body) => {
        seen.push(body);
        return { data: [{ embedding: new Array(1024).fill(0) }] };
      }
    });
    await embeddings.embed(["x"]);
    expect(seen).toEqual([{ model: "text-embedding-3-small", input: ["x"], dimensions: 1024 }]);
  });

  it("throws MissingEmbeddingsKeyError naming the OPENAI_API_KEY env var for the openai provider", () => {
    const saved = process.env.OPENAI_API_KEY;
    delete process.env.OPENAI_API_KEY;
    try {
      expect(() => createEmbeddings({ provider: "openai" })).toThrow(MissingEmbeddingsKeyError);
      try {
        createEmbeddings({ provider: "openai" });
      } catch (error) {
        expect((error as Error).message).toContain("OPENAI_API_KEY");
      }
    } finally {
      if (saved === undefined) delete process.env.OPENAI_API_KEY;
      else process.env.OPENAI_API_KEY = saved;
    }
  });

  it("an explicit apiKey/model/baseUrl still overrides the provider's own defaults", async () => {
    const seen: EmbeddingsRequestBody[] = [];
    const embeddings = createEmbeddings({
      provider: "openai",
      model: "custom-model",
      transport: (body) => {
        seen.push(body);
        return { data: [{ embedding: [1] }] };
      }
    });
    await embeddings.embed(["x"]);
    expect(seen).toEqual([{ model: "custom-model", input: ["x"] }]);
  });
});
