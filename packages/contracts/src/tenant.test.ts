import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  InviteMemberDtoSchema,
  InviteResultDtoSchema,
  TenantDtoSchema,
  TenantQuotaDtoSchema,
  TenantUsageDtoSchema
} from "./tenant.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

const quota = {
  maxAgents: 5,
  maxRunsPerDay: 100,
  maxArtifactsStorageMb: 512,
  maxConcurrentRuns: 4
};
const usage = {
  activeAgents: 1,
  runsToday: 2,
  artifactsStorageMb: 0.5,
  concurrentRuns: 0,
  updatedAt: "2026-01-01T00:00:00.000Z"
};

describe("tenant quota and usage", () => {
  it("accepts a plan that grants none of a resource", () => {
    const none = { maxAgents: 0, maxRunsPerDay: 0, maxArtifactsStorageMb: 0, maxConcurrentRuns: 0 };
    expect(TenantQuotaDtoSchema.parse(none)).toEqual(none);
  });

  it.each(Object.keys(quota))("refuses a negative %s", (field) => {
    expect(issues(TenantQuotaDtoSchema, { ...quota, [field]: -1 })).toEqual([`${field}:too_small`]);
  });

  it("measures stored artifacts in fractional megabytes and counts everything else in whole units", () => {
    expect(TenantUsageDtoSchema.parse(usage).artifactsStorageMb).toBe(0.5);
    expect(issues(TenantUsageDtoSchema, { ...usage, artifactsStorageMb: -0.5 })).toEqual([
      "artifactsStorageMb:too_small"
    ]);
    for (const field of ["activeAgents", "runsToday", "concurrentRuns"]) {
      expect(issues(TenantUsageDtoSchema, { ...usage, [field]: 1.5 })).toEqual([
        `${field}:invalid_type`
      ]);
    }
  });
});

describe("tenant plans", () => {
  it.each(["free", "pro", "enterprise"])("accepts the %s plan", (plan) => {
    const tenant = { id: "t", name: "Acme", plan, quota, usage };
    expect(TenantDtoSchema.parse(tenant)).toEqual(tenant);
  });

  it("refuses a plan outside the three", () => {
    expect(issues(TenantDtoSchema, { id: "t", name: "Acme", plan: "team", quota, usage })).toEqual([
      "plan:invalid_enum_value"
    ]);
  });
});

describe("invite result", () => {
  const member = {
    userId: "u",
    email: "a@b.com",
    displayName: null,
    role: "member",
    grantedAt: "2026-01-01"
  };

  it("carries a null link when the invitation was emailed", () => {
    expect(InviteResultDtoSchema.parse({ member, inviteLink: null }).inviteLink).toBeNull();
    expect(InviteResultDtoSchema.parse({ member, inviteLink: "https://x/accept" }).inviteLink).toBe(
      "https://x/accept"
    );
  });

  it("does not let the link go missing", () => {
    expect(issues(InviteResultDtoSchema, { member })).toEqual(["inviteLink:invalid_type"]);
  });
});

describe("invitations", () => {
  it("leaves the display name out or gives it one, never empty", () => {
    expect(InviteMemberDtoSchema.parse({ email: "a@b.com", role: "member" })).toEqual({
      email: "a@b.com",
      role: "member"
    });
    expect(
      issues(InviteMemberDtoSchema, { email: "a@b.com", role: "member", displayName: "" })
    ).toEqual(["displayName:too_small"]);
  });
});
