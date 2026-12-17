import { mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";

import { runCommand } from "./run.js";

describe("run command", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("exits non-zero and prints the diagnostics when compilation rejects the file", async () => {
    const dir = await mkdtemp(join(tmpdir(), "ailu-cli-"));
    const file = join(dir, "loop.graph.yaml");
    await writeFile(
      file,
      `id: loop
version: 1.0.0
name: Loop
entryNodeId: a
channels: {}
nodes:
  - { id: a, type: action, label: A }
  - { id: b, type: action, label: B }
edges:
  - { id: e1, from: a, to: b, type: default }
  - { id: e2, from: b, to: a, type: default }
`,
      "utf8"
    );
    const stderr = vi.spyOn(process.stderr, "write").mockImplementation(() => true);

    const code = await runCommand(file, undefined, false);

    expect(code).toBe(1);
    expect(stderr.mock.calls.map(([chunk]) => String(chunk)).join("")).toContain("CYCLE_DETECTED");
  });
});
