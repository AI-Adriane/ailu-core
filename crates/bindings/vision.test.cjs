"use strict";

// Run with node --test crates/bindings/vision.test.cjs after building the local addon.
const assert = require("node:assert/strict");
const { once } = require("node:events");
const { createServer } = require("node:http");
const { text } = require("node:stream/consumers");
const test = require("node:test");
const addon = require("./index.js");

const png = {
  kind: "base64",
  mediaType: "image/png",
  data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
};
const graph = {
  id: "g",
  name: "g",
  version: "0.0.0",
  channels: {},
  entryNodeId: "read",
  nodes: [
    { id: "read", type: "agent", label: "Read" },
    { id: "review", type: "human-gate", label: "Review" }
  ],
  edges: [{ id: "next", type: "default", from: "read", to: "review" }]
};

async function runAgent(model, media) {
  const events = [];
  const callbacks = [async () => "{}", async () => "false", (s) => events.push(JSON.parse(s))];
  const spec = {
    graph,
    runId: "vision",
    initialData: { media },
    agents: { read: { ...model, inputBlocksChannel: "media" } }
  };
  const { state } = JSON.parse(await addon.engineRun(JSON.stringify(spec), ...callbacks));
  const result = state.channels.agentResult;
  if (result.error) {
    // Gateway errors are channel data. The review gate must still be resumable.
    assert.equal(state.status, "suspended");
    assert.equal(state.currentNodeId, "review");
    assert.ok(state.checkpointId);
    const resumed = JSON.parse(
      await addon.engineResume(JSON.stringify({ ...spec, state }), ...callbacks)
    );
    assert.equal(resumed.status, "completed");
    assert.deepEqual(resumed.state.channels.agentResult, result);
    assert.deepEqual(
      events
        .filter((e) => e.type === "node_completed" && e.nodeId === "read")
        .map((e) => e.output.agentResult),
      [result]
    );
    throw new Error(result.error);
  }
  assert.match(result.reasoning, /OK/);
}

async function invoke(model, media) {
  const messages = [
    { role: "user", content: "read", contentBlocks: media.length ? media : undefined }
  ];
  const raw = await addon.llmComplete(JSON.stringify({ ...model, messages }), "{}");
  assert.equal(JSON.parse(raw).content, "OK");
}

test("image inputs at the two native entry points", async (t) => {
  const bodies = [];
  const server = createServer(async (req, res) => {
    bodies.push(await text(req));
    res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content: "OK" } }] }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const baseUrl = "http://127.0.0.1:" + server.address().port + "/v1";
  const previous = process.env.AILU_MODEL_ENDPOINT_ALLOWLIST;
  process.env.AILU_MODEL_ENDPOINT_ALLOWLIST = baseUrl;
  t.after(() => {
    server.close();
    if (previous === undefined) delete process.env.AILU_MODEL_ENDPOINT_ALLOWLIST;
    else process.env.AILU_MODEL_ENDPOINT_ALLOWLIST = previous;
  });
  const vision = { provider: "mistral", model: "mistral-small-latest", baseUrl };
  // Some callers bind a channel to exclude bulky data from the serialized state.
  for (const [name, value] of [
    ["records", [{ id: "doc", content: "bulky", embedding: [1, 0] }]],
    ["null", null],
    ["string", "bulky"]
  ]) {
    await t.test("non-media channel keeps the original text request: " + name, async () => {
      bodies.length = 0;
      await runAgent(vision, value);
      assert.deepEqual(bodies, [
        JSON.stringify({
          max_tokens: 16000,
          messages: [{ content: "Input: null\nState: {}", role: "user" }],
          model: vision.model
        })
      ]);
    });
  }
  await t.test("accepts the image/jpg alias", async () => {
    bodies.length = 0;
    const source = { kind: "base64", mediaType: "image/jpg", data: "/9j/2Q==" };
    await invoke(vision, [{ type: "image", source }]);
    const [part] = JSON.parse(bodies[0]).messages[0].content;
    assert.equal(part.image_url.url, "data:image/jpg;base64," + source.data);
  });
  for (const send of [runAgent, invoke]) {
    for (const [cause, source] of [
      [/invalid input blocks/, { kind: "unknown" }],
      [/artifact .*not found/, { kind: "artifact", artifactId: "missing", mediaType: "image/png" }],
      [/image format/, { ...png, mediaType: "image/x-unknown" }],
      [/exceeds the .*cap/, { ...png, data: "A".repeat(6 * 1024 * 1024 + 4) }]
    ]) {
      await t.test(send.name + " rejects " + cause.source, async () => {
        bodies.length = 0;
        await assert.rejects(
          send(vision, [
            { type: "text", text: "read" },
            { type: "image", source }
          ]),
          cause
        );
        assert.equal(bodies.length, 0);
      });
    }
    await t.test(send.name + " preserves images and text-only wire bytes", async () => {
      bodies.length = 0;
      await send(vision, [{ type: "image", source: png }]);
      await send(vision, []);
      assert.equal(bodies.length, 2);
      const parts = JSON.parse(bodies[0]).messages[0].content;
      assert.equal(parts.at(-1).image_url.url, "data:image/png;base64," + png.data);
      const content = send === runAgent ? "Input: null\nState: {}" : "read";
      assert.equal(
        bodies[1],
        JSON.stringify({
          max_tokens: 16000,
          messages: [{ content, role: "user" }],
          model: vision.model
        })
      );
    });
  }
});
