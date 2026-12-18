import { describe, expect, it } from "vitest";
import type { ZodTypeAny } from "zod/v3";

import {
  AcceptInviteDtoSchema,
  LoginDtoSchema,
  PrincipalDtoSchema,
  SessionDtoSchema,
  TenantRoleSchema
} from "./principal.js";

/** `path:code` of every issue a parse raised, so a test names the rule that refused the value. */
const issues = (schema: ZodTypeAny, value: unknown): string[] => {
  const result = schema.safeParse(value);
  return result.success
    ? ["accepted"]
    : result.error.issues.map((issue) => `${issue.path.join(".")}:${issue.code}`);
};

describe("principal contracts", () => {
  it("accepts a valid principal", () => {
    const parsed = PrincipalDtoSchema.parse({
      id: "user-1",
      email: "a@b.com",
      displayName: "Alice",
      currentTenantRole: "owner"
    });
    expect(parsed.email).toBe("a@b.com");
    expect(parsed.currentTenantRole).toBe("owner");
  });

  it("allows a null displayName", () => {
    const parsed = PrincipalDtoSchema.parse({
      id: "user-1",
      email: "a@b.com",
      displayName: null,
      currentTenantRole: "viewer"
    });
    expect(parsed.displayName).toBeNull();
  });

  it("requires a current tenant role (resolved server-side) on the principal", () => {
    expect(() =>
      PrincipalDtoSchema.parse({ id: "user-1", email: "a@b.com", displayName: "Alice" })
    ).toThrow();
  });

  it("constrains the tenant role to the RBAC enum", () => {
    expect(TenantRoleSchema.parse("approver")).toBe("approver");
    expect(() => TenantRoleSchema.parse("superuser")).toThrow();
  });

  it("accepts the ADR 0056 P3 org-role vocabulary alongside the pre-P3 one", () => {
    for (const role of ["owner", "approver", "viewer", "admin", "billing", "member"]) {
      expect(TenantRoleSchema.parse(role)).toBe(role);
    }
  });

  it("rejects a malformed email on login", () => {
    expect(() => LoginDtoSchema.parse({ email: "nope", password: "x" })).toThrow();
  });

  it("requires an ISO expiry on a session", () => {
    expect(() => SessionDtoSchema.parse({ token: "t", expiresAt: "not-a-date" })).toThrow();
    const ok = SessionDtoSchema.parse({ token: "t", expiresAt: new Date().toISOString() });
    expect(ok.token).toBe("t");
  });

  it("takes an invite password of 8 characters and refuses 7", () => {
    expect(AcceptInviteDtoSchema.parse({ token: "t", password: "12345678" }).password).toBe(
      "12345678"
    );
    expect(issues(AcceptInviteDtoSchema, { token: "t", password: "1234567" })).toEqual([
      "password:too_small"
    ]);
  });

  it("refuses a principal whose email is not an email", () => {
    expect(
      issues(PrincipalDtoSchema, {
        id: "user-1",
        email: "nope",
        displayName: null,
        currentTenantRole: "owner"
      })
    ).toEqual(["email:invalid_string"]);
  });

  it("refuses an empty login password and an empty invite token", () => {
    expect(issues(LoginDtoSchema, { email: "a@b.com", password: "" })).toEqual([
      "password:too_small"
    ]);
    expect(issues(AcceptInviteDtoSchema, { token: "", password: "12345678" })).toEqual([
      "token:too_small"
    ]);
  });
});

describe("principal display name", () => {
  it("is a real name or null, never an empty string", () => {
    expect(
      issues(PrincipalDtoSchema, {
        id: "user-1",
        email: "a@b.com",
        displayName: "",
        currentTenantRole: "owner"
      })
    ).toEqual(["displayName:too_small"]);
  });
});
