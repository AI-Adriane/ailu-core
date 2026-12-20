import { describe, expect, it } from "vitest";

import { InMemoryToolRegistry } from "./tools.js";
import type { ToolId } from "./tools.js";

describe("InMemoryToolRegistry", () => {
  it("registers resolves and lists tools", async () => {
    const registry = new InMemoryToolRegistry();
    const definition = {
      id: "tool-1" as ToolId,
      name: "echo",
      description: "Echo tool",
      inputSchema: { parse: (input: unknown) => input as { text: string } },
      outputSchema: { parse: (output: unknown) => output as { text: string } },
      permissions: ["read"]
    };

    registry.register(definition, async (input) => ({ text: (input as { text: string }).text }));

    const resolved = registry.resolve("tool-1" as ToolId);
    expect(resolved?.definition.name).toBe("echo");
    expect(registry.list()).toHaveLength(1);
    const output = await resolved!.handler({ text: "hello" });
    expect(output).toEqual({ text: "hello" });
  });

  const toolWith = (id: string, name: string) => ({
    id: id as ToolId,
    name,
    description: `${name} tool`,
    inputSchema: { parse: (input: unknown) => input },
    outputSchema: { parse: (output: unknown) => output },
    permissions: []
  });

  it("resolves nothing for an id that was never registered", () => {
    const registry = new InMemoryToolRegistry();
    expect(registry.resolve("missing" as ToolId)).toBeUndefined();

    registry.register(toolWith("a", "a"), async () => "a");
    expect(registry.resolve("missing" as ToolId)).toBeUndefined();
  });

  it("replaces both the definition and the handler when an id is registered again", async () => {
    const registry = new InMemoryToolRegistry();
    registry.register({ ...toolWith("a", "a"), description: "first" }, async () => "first");
    registry.register({ ...toolWith("a", "a"), description: "second" }, async () => "second");

    const resolved = registry.resolve("a" as ToolId);
    expect(registry.list().map((definition) => definition.description)).toEqual(["second"]);
    expect(resolved?.definition.description).toBe("second");
    expect(await resolved?.handler(undefined)).toBe("second");
  });
});
