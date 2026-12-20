import { describe, expect, it } from "vitest";

import { normalizeTodos, writeTodosTool, TODOS_CHANNEL, WRITE_TODOS_TOOL_NAME } from "./todos.js";

// Behaviour parity with the Rust `agents-core` `todos.rs` tests — the SAME fixtures
// must produce the SAME ids / statuses / order on both engines (the one-engine
// invariant; the SDK runs Rust-only but these shapes must agree).

describe("normalizeTodos", () => {
  it("mints 1-based ids for missing or blank ids", () => {
    const todos = normalizeTodos({
      todos: [
        { text: "first", status: "pending" },
        { id: "  ", text: "second", status: "in_progress" },
        { id: "keep", text: "third", status: "completed" }
      ]
    });
    expect(todos).toHaveLength(3);
    expect(todos[0]?.id).toBe("todo-1");
    expect(todos[1]?.id).toBe("todo-2");
    expect(todos[2]?.id).toBe("keep");
  });

  it("drops blank-text rows but keeps the 1-based incoming position", () => {
    const todos = normalizeTodos({
      todos: [
        { text: "first", status: "pending" },
        { text: "   ", status: "pending" },
        { text: "third", status: "pending" }
      ]
    });
    expect(todos).toHaveLength(2);
    expect(todos[0]?.id).toBe("todo-1");
    expect(todos[1]?.id).toBe("todo-3");
  });

  it("coerces an unknown or absent status to pending", () => {
    const todos = normalizeTodos({
      todos: [
        { text: "a", status: "bogus" },
        { text: "b" }
      ]
    });
    expect(todos[0]?.status).toBe("pending");
    expect(todos[1]?.status).toBe("pending");
  });

  it("keeps a given id and the status of each row exactly as written", () => {
    const todos = normalizeTodos({
      todos: [
        { id: " keep ", text: "a", status: "in_progress" },
        { id: "two", text: "b", status: "completed" }
      ]
    });
    expect(todos).toEqual([
      { id: " keep ", text: "a", status: "in_progress" },
      { id: "two", text: "b", status: "completed" }
    ]);
  });

  it("stores the trimmed text", () => {
    expect(normalizeTodos({ todos: [{ id: "a", text: "  padded  ", status: "pending" }] })[0]?.text).toBe(
      "padded"
    );
  });

  it("treats a non-string id as missing and a null row as a blank one", () => {
    const todos = normalizeTodos({
      todos: [{ id: 7, text: "numeric id", status: "pending" }, null, { text: "last" }]
    });
    expect(todos).toEqual([
      { id: "todo-1", text: "numeric id", status: "pending" },
      { id: "todo-3", text: "last", status: "pending" }
    ]);
  });

  it("yields an empty list for a missing or non-array todos field", () => {
    expect(normalizeTodos({})).toEqual([]);
    expect(normalizeTodos({ todos: "nope" })).toEqual([]);
    expect(normalizeTodos(null)).toEqual([]);
    expect(normalizeTodos(undefined)).toEqual([]);
  });
});

describe("writeTodosTool", () => {
  it("is named writeTodos, is never gated, and advertises a JSON schema", () => {
    expect(writeTodosTool.definition.name).toBe(WRITE_TODOS_TOOL_NAME);
    expect(writeTodosTool.definition.requiresApproval).toBe(false);
    expect(writeTodosTool.definition.jsonSchema).toBeDefined();
    expect(writeTodosTool.definition.permissions).toEqual([]);
  });

  it("keeps the wire name and the JSON schema the Rust engine advertises", () => {
    expect(writeTodosTool.definition.name).toBe("writeTodos");
    expect(writeTodosTool.definition.jsonSchema).toEqual({
      type: "object",
      properties: {
        todos: {
          type: "array",
          items: {
            type: "object",
            properties: {
              id: { type: "string" },
              text: { type: "string" },
              status: { type: "string", enum: ["pending", "in_progress", "completed"] }
            },
            required: ["text", "status"]
          }
        }
      },
      required: ["todos"],
      additionalProperties: false
    });
  });

  it("normalizes its input through the handler", async () => {
    const out = await writeTodosTool.handler({
      todos: [{ text: "do thing", status: "pending" }]
    });
    expect(out).toHaveLength(1);
    expect(out[0]?.id).toBe("todo-1");
    expect(out[0]?.status).toBe("pending");
  });

  it("exposes the reserved durable channel name", () => {
    expect(TODOS_CHANNEL).toBe("__todos");
  });
});
