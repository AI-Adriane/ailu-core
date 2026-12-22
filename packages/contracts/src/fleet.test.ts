import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  QueueDepthDtoSchema,
  WorkerHeartbeatDtoSchema,
  WorkerInfoDtoSchema,
  WorkerRegisterDtoSchema,
  WorkerStatusSchema
} from "./fleet.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("fleet contracts", () => {
  it("counts a queue's delayed and failed jobs as 0 when the report omits them", () => {
    expect(QueueDepthDtoSchema.parse({ queueName: "runs", depth: 3 })).toEqual({
      queueName: "runs",
      depth: 3,
      delayed: 0,
      failed: 0
    });
  });

  it("names the three worker states", () => {
    expect([...WorkerStatusSchema.options].sort()).toEqual(["active", "draining", "dead"].sort());
  });

  it("needs a capacity of 1 or more to register and to heartbeat", () => {
    const worker = { workerId: "w", status: "active" };
    expect(WorkerRegisterDtoSchema.parse({ ...worker, capacity: 1 }).capacity).toBe(1);
    expect(issues(WorkerRegisterDtoSchema, { ...worker, capacity: 0 })).toEqual([
      "capacity:too_small"
    ]);
    expect(issues(WorkerHeartbeatDtoSchema, { ...worker, capacity: 0, activeJobs: 0 })).toEqual([
      "capacity:too_small"
    ]);
  });

  it("lets an idle worker heartbeat with 0 active jobs", () => {
    const heartbeat = { workerId: "w", status: "active", capacity: 2, activeJobs: 0 };
    expect(WorkerHeartbeatDtoSchema.parse(heartbeat)).toEqual(heartbeat);
    const info = {
      id: "w",
      hostname: "h",
      status: "dead",
      lastHeartbeatAt: "2026-01-01T00:00:00.000Z",
      currentJobs: 0
    };
    expect(WorkerInfoDtoSchema.parse(info)).toEqual(info);
  });
});
