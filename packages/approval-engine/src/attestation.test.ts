import type { ArtifactRef } from "@ailu-ai/artifact-store";
import type { NodeId, RunId } from "@ailu-ai/graph-core";
import { describe, expect, it } from "vitest";

import {
  Ed25519Attestor,
  canonicalJson,
  verifyAttestation,
  verifyChain,
  type AttestationRecord
} from "./attestation.js";
import type { ApprovalId, ApprovalRequest } from "./types.js";

const resolved = (over?: Partial<ApprovalRequest>): ApprovalRequest => ({
  id: "approval-1" as ApprovalId,
  runId: "run-1" as RunId,
  nodeId: "assistant" as NodeId,
  requestedBy: "assistant",
  subject: { description: "tool:refund" },
  status: "approved",
  resolvedBy: "alice",
  resolvedAt: new Date("2026-06-10T12:00:00.000Z"),
  createdAt: new Date("2026-06-10T11:59:00.000Z"),
  ...over
});

describe("approval attestation", () => {
  it("canonicalJson is stable regardless of key order", () => {
    expect(canonicalJson({ b: 1, a: 2 })).toBe(canonicalJson({ a: 2, b: 1 }));
    expect(canonicalJson({ a: [3, { y: 1, x: 2 }] })).toBe('{"a":[3,{"x":2,"y":1}]}');
  });

  it("signs a decision and verifies it", () => {
    const attestor = new Ed25519Attestor();
    const record = attestor.attest(resolved());

    expect(record.algorithm).toBe("ed25519");
    expect(record.status).toBe("approved");
    expect(record.subject).toBe("tool:refund");
    expect(verifyAttestation(record)).toBe(true);
  });

  it("fails verification if any attested field is altered", () => {
    const attestor = new Ed25519Attestor();
    const record = attestor.attest(resolved());

    expect(verifyAttestation({ ...record, resolvedBy: "mallory" })).toBe(false);
    expect(verifyAttestation({ ...record, status: "rejected" })).toBe(false);
    expect(verifyAttestation({ ...record, payloadHash: "deadbeef" })).toBe(false);
  });

  it("signs the call and its grant when asked (ADR 0051 D2), and only then", () => {
    const callKey = `refund#${"a".repeat(64)}`;
    const byName = resolved({
      subject: { description: "tool:refund", callKey, input: { amount: 40 } } as never
    });
    const byCall = resolved({
      subject: {
        description: "tool:refund",
        callKey,
        approvalKey: callKey,
        input: { amount: 40 }
      } as never
    });
    // By default the record is the one an earlier attestor wrote: no call key, no grant.
    const plainRecord = new Ed25519Attestor().attest(byName);
    expect("callKey" in plainRecord || "grant" in plainRecord).toBe(false);

    const attestor = new Ed25519Attestor(undefined, { signCallKey: true });
    const named = attestor.attest(byName);
    expect(named.subject).toBe("tool:refund");
    expect(named.callKey).toBe(callKey);
    expect(named.grant).toBe("refund");
    expect(verifyAttestation(named)).toBe(true);
    const pinned = attestor.attest(byCall);
    expect(pinned.grant).toBe(callKey);
    expect(verifyAttestation(pinned)).toBe(true);

    // Both are signed: another call, another grant, or none, breaks the record.
    expect(verifyAttestation({ ...named, callKey: `refund#${"b".repeat(64)}` })).toBe(false);
    expect(verifyAttestation({ ...pinned, grant: "refund" })).toBe(false);
    const withoutCall: AttestationRecord = { ...named };
    delete withoutCall.callKey;
    expect(verifyAttestation(withoutCall)).toBe(false);
    const withoutGrant: AttestationRecord = { ...pinned };
    delete withoutGrant.grant;
    expect(verifyAttestation(withoutGrant)).toBe(false);

    // A request without a call key (a human gate, a request filed before 2.7) is attested
    // exactly as before.
    const gate = attestor.attest(resolved());
    expect("callKey" in gate || "grant" in gate).toBe(false);
  });

  it("fails verification if the signature is tampered", () => {
    const attestor = new Ed25519Attestor();
    const record = attestor.attest(resolved());
    const flipped = Buffer.from(record.signature, "base64");
    flipped[0] = (flipped[0] ?? 0) ^ 0xff;
    expect(verifyAttestation({ ...record, signature: flipped.toString("base64") })).toBe(false);
  });

  it("chains records and verifies linkage", () => {
    const attestor = new Ed25519Attestor();
    const first = attestor.attest(resolved({ id: "approval-1" as ApprovalId }));
    const second = attestor.attest(
      resolved({ id: "approval-2" as ApprovalId, subject: { description: "tool:wire_transfer" } }),
      first.payloadHash
    );

    expect(second.prevHash).toBe(first.payloadHash);
    expect(verifyChain([first, second])).toBe(true);
  });

  it("rejects a reordered or broken chain", () => {
    const attestor = new Ed25519Attestor();
    const first = attestor.attest(resolved({ id: "approval-1" as ApprovalId }));
    const second = attestor.attest(resolved({ id: "approval-2" as ApprovalId }), first.payloadHash);

    // Swapped order breaks the prevHash linkage.
    expect(verifyChain([second, first])).toBe(false);
    // A record spliced out breaks the chain too.
    const orphan: AttestationRecord = { ...second, prevHash: "deadbeef" };
    expect(verifyChain([first, orphan])).toBe(false);
  });

  it("signs a change request by the hash of its comment only (ADR 0062)", () => {
    const attestor = new Ed25519Attestor();
    const record = attestor.attest(
      resolved({
        subject: { description: "gate:assistant" },
        producer: "draft" as NodeId,
        status: "changes_requested",
        changeRequest: "Refund 40, not 400."
      })
    );

    expect(record.status).toBe("changes_requested");
    expect(record.changeRequestSha256).toBe(
      "e81871c6626bb79d03caaebe0323e313c2a75f686521044890a277110184d9cc"
    );
    expect(JSON.stringify(record)).not.toContain("Refund 40");
    expect(verifyAttestation(record)).toBe(true);
    expect(verifyAttestation({ ...record, changeRequestSha256: "0".repeat(64) })).toBe(false);
    expect(attestor.attest(resolved())).not.toHaveProperty("changeRequestSha256");
  });

  it("signs a decision without a resolver as unknown", () => {
    const record = new Ed25519Attestor().attest(resolved({ resolvedBy: undefined }));

    expect(record.resolvedBy).toBe("unknown");
    expect(verifyAttestation(record)).toBe(true);
  });

  it("dates a decision when it was resolved, else when it was requested", () => {
    const attestor = new Ed25519Attestor();

    expect(attestor.attest(resolved()).decidedAt).toBe("2026-06-10T12:00:00.000Z");
    expect(attestor.attest(resolved({ resolvedAt: undefined })).decidedAt).toBe(
      "2026-06-10T11:59:00.000Z"
    );
  });

  it("writes an artifact subject as canonical JSON", () => {
    const record = new Ed25519Attestor().attest(
      resolved({ subject: { version: 2, id: "artifact-1" } as ArtifactRef })
    );

    expect(record.subject).toBe('{"id":"artifact-1","version":2}');
    expect(verifyAttestation(record)).toBe(true);
  });

  it("signs a record's position in the chain", () => {
    const attestor = new Ed25519Attestor();
    const first = attestor.attest(resolved({ id: "approval-1" as ApprovalId }));
    const second = attestor.attest(resolved({ id: "approval-2" as ApprovalId }), first.payloadHash);

    expect(verifyAttestation({ ...second, prevHash: "deadbeef" })).toBe(false);
    // Dropping the head of the chain does not make the next record a valid first one.
    expect(verifyChain([{ ...second, prevHash: null }])).toBe(false);
  });

  it("rejects a linked chain with an altered record", () => {
    const attestor = new Ed25519Attestor();
    const first = attestor.attest(resolved({ id: "approval-1" as ApprovalId }));
    const second = attestor.attest(resolved({ id: "approval-2" as ApprovalId }), first.payloadHash);

    expect(verifyChain([first, { ...second, resolvedBy: "mallory" }])).toBe(false);
  });

  it("refuses to attest a pending approval", () => {
    const attestor = new Ed25519Attestor();
    expect(() => attestor.attest(resolved({ status: "pending", resolvedBy: undefined }))).toThrow();
  });
});
