import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import { RunEventDtoSchema, StreamEventDtoSchema, StreamModeDtoSchema } from "./events.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

const timestamp = "2026-01-01T00:00:00.000Z";
const state = {
  runId: "r",
  graphId: "g",
  currentNodeId: "n",
  status: "completed",
  channels: {},
  version: 1,
  createdAt: timestamp,
  updatedAt: timestamp
};

describe("RunEventDtoSchema", () => {
  const changesRequested = {
    type: "approval_changes_requested",
    runId: "r",
    nodeId: "review",
    approvalId: "g1",
    producer: "draft",
    timestamp
  };

  it.each([0, 1, 2])("accepts a changes request for round %i", (changeRound) => {
    expect(RunEventDtoSchema.parse({ ...changesRequested, changeRound })).toEqual({
      ...changesRequested,
      changeRound
    });
  });

  it("refuses a changes request for a round outside 0 to 2", () => {
    // The engine refuses a request once an approval is at round 3, so an event carries 0 to 2.
    expect(issues(RunEventDtoSchema, { ...changesRequested, changeRound: 3 })).toEqual([
      "changeRound:too_big"
    ]);
    expect(issues(RunEventDtoSchema, { ...changesRequested, changeRound: -1 })).toEqual([
      "changeRound:too_small"
    ]);
  });

  it("counts node attempts from 1", () => {
    const failed = { type: "node_failed", runId: "r", nodeId: "n", error: "boom", timestamp };
    expect(RunEventDtoSchema.parse({ ...failed, attempt: 1 })).toEqual({ ...failed, attempt: 1 });
    expect(issues(RunEventDtoSchema, { ...failed, attempt: 0 })).toEqual(["attempt:too_small"]);
  });

  it("accepts a cancelled run event, which carries the node that never ran", () => {
    const cancelled = { type: "run_cancelled", runId: "r", nodeId: "next", timestamp };
    expect(RunEventDtoSchema.parse(cancelled)).toEqual(cancelled);
  });

  it("accepts a run completed in the cancelled state and refuses the control-plane-only rejected one", () => {
    const completed = (status: string) => ({
      type: "run_completed",
      runId: "r",
      timestamp,
      finalState: { ...state, status }
    });
    expect(RunEventDtoSchema.parse(completed("cancelled")).type).toBe("run_completed");
    expect(issues(RunEventDtoSchema, completed("rejected"))).toEqual([
      "finalState.status:invalid_enum_value"
    ]);
  });

  describe("token_delta", () => {
    const delta = { type: "token_delta", runId: "r", nodeId: "n", messageId: "m", delta: "he" };

    it("takes the engine's epoch-millisecond timestamp, which the other events do not", () => {
      const millis = { ...delta, timestamp: "1767225600000" };
      expect(RunEventDtoSchema.parse(millis)).toEqual(millis);
      expect(
        issues(RunEventDtoSchema, {
          type: "node_started",
          runId: "r",
          nodeId: "n",
          timestamp: "1767225600000"
        })
      ).toEqual(["timestamp:invalid_string"]);
    });

    it("numbers sub-agent spawns from 0", () => {
      const first = { ...delta, timestamp: "1", parentRunId: "p", spawnId: 0 };
      expect(RunEventDtoSchema.parse(first)).toEqual(first);
      expect(issues(RunEventDtoSchema, { ...first, spawnId: -1 })).toEqual(["spawnId:too_small"]);
    });
  });
});

describe("stream contracts", () => {
  it("names the four stream modes", () => {
    expect(StreamModeDtoSchema.options).toEqual(["values", "updates", "debug", "messages"]);
  });

  it("accepts a debug event and a state value of a cancelled run", () => {
    const debug = { type: "debug", payload: { any: "thing" }, nodeId: "n" };
    expect(StreamEventDtoSchema.parse(debug)).toEqual(debug);
    const value = { type: "state_value", state: { ...state, status: "cancelled" } };
    expect(StreamEventDtoSchema.parse(value)).toEqual(value);
  });
});

describe("terminal and suspended events say why", () => {
  it("refuses a failed run with an empty error and a suspended run with an empty reason", () => {
    expect(
      issues(RunEventDtoSchema, { type: "run_failed", runId: "r", error: "", timestamp })
    ).toEqual(["error:too_small"]);
    expect(
      issues(RunEventDtoSchema, {
        type: "run_suspended",
        runId: "r",
        nodeId: "n",
        reason: "",
        timestamp
      })
    ).toEqual(["reason:too_small"]);
  });
});
