import { createHash, generateKeyPairSync, sign, type KeyObject } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { Ed25519Attestor, type ApprovalRequest } from "@ailu-ai/graph-sdk";
import { afterEach, describe, expect, it, vi } from "vitest";

import { verifyCapsule, type Capsule } from "./verify.js";

type Keys = { publicKey: KeyObject; privateKey: KeyObject };

const signedCapsule = (
  body: Record<string, unknown> = {},
  keys: Keys = generateKeyPairSync("ed25519")
): Capsule => {
  const { privateKey, publicKey } = keys;
  const digest = createHash("sha256").update(JSON.stringify(body)).digest();
  return {
    ...body,
    signature: {
      algorithm: "ed25519",
      publicKey: publicKey.export({ type: "spki", format: "der" }).toString("base64"),
      contentHash: `sha256:${digest.toString("hex")}`,
      signature: sign(null, digest, privateKey).toString("base64")
    }
  };
};

const gateRecord = (keys?: Keys) =>
  new Ed25519Attestor(keys).attest({
    id: "approval-1" as ApprovalRequest["id"],
    runId: "run-1" as ApprovalRequest["runId"],
    nodeId: "assistant" as ApprovalRequest["nodeId"],
    requestedBy: "assistant",
    subject: { description: "tool:refund" },
    status: "approved",
    resolvedBy: "alice",
    resolvedAt: new Date("2026-10-29T12:00:00.000Z"),
    createdAt: new Date("2026-10-29T11:59:00.000Z")
  });

describe("capsule issuer trust", () => {
  it.each([{}, { attestation: { records: [] }, reproduction: null }])(
    "rejects self-signed evidence without a trust anchor: %j",
    async (body) => {
      const capsule = JSON.parse(JSON.stringify(signedCapsule(body))) as Capsule;
      const result = await verifyCapsule(capsule);
      expect(result.signatureValid).toBe(true);
      expect(result.chainValid).toBe(true);
      expect(result.keyPinned).toBeNull();
      expect(result.issuerTrusted).toBe(false);
      expect(result.verdict).toBe("intact");
      expect(result.ok).toBe(false);
    }
  );

  it("reads an authentic pinned capsule with nothing to replay as INTACT, never VERIFIED", async () => {
    const capsule = signedCapsule({ attestation: { records: [] } });
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.keyPinned).toBe(true);
    expect(result.signatureValid).toBe(true);
    expect(result.issuerTrusted).toBe(true);
    expect(result.reproducible).toBe(false);
    expect(result.replayValid).toBe(false);
    expect(result.verdict).toBe("intact");
    expect(result.ok).toBe(false);
  });

  it.each(["", signedCapsule().signature.publicKey])("rejects a different pin: %s", async (key) => {
    const result = await verifyCapsule(signedCapsule(), { expectedPublicKey: key });
    expect(result.signatureValid).toBe(true);
    expect(result.keyPinned).toBe(false);
    expect(result.issuerTrusted).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("rejects tampering even when the embedded key matches the pin", async () => {
    const capsule = signedCapsule({ claim: "original" });
    capsule.claim = "forged";
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.keyPinned).toBe(true);
    expect(result.signatureValid).toBe(false);
    expect(result.issuerTrusted).toBe(false);
    expect(result.ok).toBe(false);
  });
});

describe("capsule signature", () => {
  it("rejects a capsule whose contentHash is not the digest of its body, whatever the signature says", async () => {
    // The Ed25519 signature is genuine over the real digest; only the declared hash is wrong.
    const capsule = signedCapsule({ claim: "original" });
    capsule.signature.contentHash = `sha256:${"0".repeat(64)}`;
    const result = await verifyCapsule(capsule);
    expect(result.signatureValid).toBe(false);
    expect(result.notes).toContain(
      "Signature does NOT verify — the capsule was altered or is malformed."
    );
  });

  it("rejects a signature made by another key than the embedded one, even when the hash matches", async () => {
    const capsule = signedCapsule({ claim: "original" });
    const other = signedCapsule({ claim: "original" });
    capsule.signature.signature = other.signature.signature;
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.signatureValid).toBe(false);
    expect(result.issuerTrusted).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("rejects a malformed public key without throwing, even when the hash matches", async () => {
    const capsule = signedCapsule({ claim: "original" });
    capsule.signature.publicKey = "not-a-spki-key";
    const result = await verifyCapsule(capsule);
    expect(result.signatureValid).toBe(false);
    expect(result.publicKey).toBe("not-a-spki-key");
  });

  it("reads a capsule with no signature at all as unsigned, with an empty key", async () => {
    const result = await verifyCapsule({ claim: "unsigned" } as unknown as Capsule);
    expect(result.signatureValid).toBe(false);
    expect(result.publicKey).toBe("");
    expect(result.verdict).toBe("not-verified");
  });

  it("reports the signing key it checked", async () => {
    const capsule = signedCapsule();
    expect((await verifyCapsule(capsule)).publicKey).toBe(capsule.signature.publicKey);
  });

  it("notes the missing trust anchor only when no key is pinned", async () => {
    const capsule = signedCapsule();
    const unpinned = await verifyCapsule(capsule);
    expect(unpinned.notes.some((note) => note.startsWith("UNTRUSTED:"))).toBe(true);
    const pinned = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(pinned.notes.some((note) => note.startsWith("UNTRUSTED:"))).toBe(false);
    expect(pinned.notes).not.toContain(
      "Signature does NOT verify — the capsule was altered or is malformed."
    );
  });
});

describe("capsule attestation chain", () => {
  const ISSUER = generateKeyPairSync("ed25519");
  const pin = (keys: Keys): string =>
    keys.publicKey.export({ type: "spki", format: "der" }).toString("base64");

  it("says so when the run had no governed approval", async () => {
    const result = await verifyCapsule(signedCapsule({ attestation: { records: [] } }));
    expect(result.chainValid).toBe(true);
    expect(result.notes).toContain("No attestation records (the run had no governed approvals).");
  });

  it("anchors every record on the pinned key, not on the key the bundle embeds", async () => {
    // A forger signs the bundle AND the chain with their own key. The verifier pins the issuer's:
    // the chain is the forger's, so it is refused with the pinned key named, not the bundle's.
    const capsule = signedCapsule({ attestation: { records: [gateRecord(ISSUER)] } }, ISSUER);
    const issuer = generateKeyPairSync("ed25519");
    const result = await verifyCapsule(capsule, { expectedPublicKey: pin(issuer) });
    expect(result.keyPinned).toBe(false);
    expect(result.chainValid).toBe(false);
    expect(result.notes).toContain(
      "1 attestation record(s) signed by another key than the pinned key."
    );
  });

  it("anchors every record on the bundle's own key when none is pinned", async () => {
    const capsule = signedCapsule({ attestation: { records: [gateRecord(ISSUER)] } }, ISSUER);
    const result = await verifyCapsule(capsule);
    expect(result.chainValid).toBe(true);
    expect(result.notes.some((note) => note.includes("another key"))).toBe(false);
    expect(result.notes.some((note) => note.includes("chain is broken"))).toBe(false);
  });

  it("names a broken chain: a record altered after it was signed", async () => {
    const record = gateRecord(ISSUER);
    record.resolvedBy = "mallory";
    const result = await verifyCapsule(
      signedCapsule({ attestation: { records: [record] } }, ISSUER)
    );
    expect(result.signatureValid).toBe(true);
    expect(result.chainValid).toBe(false);
    expect(result.notes).toContain(
      "Attestation chain is broken — records altered, dropped, or reordered."
    );
    expect(result.notes.some((note) => note.includes("another key"))).toBe(false);
  });
});

describe("capsule reproduction data", () => {
  const ENTRY = { id: "g", version: "0.0.0", name: "g", nodes: [], edges: [], entryNodeId: "a" };
  const reproduction = (overrides: Record<string, unknown>) => ({
    entryCheckpointId: "run:entry",
    entryState: { currentNodeId: "a" },
    journal: {},
    graphDefinition: ENTRY,
    ...overrides
  });
  const verifyReproduction = (overrides: Record<string, unknown>) =>
    verifyCapsule(
      signedCapsule({ attestation: { records: [] }, reproduction: reproduction(overrides) })
    );

  it("reads a null graphDefinition as no reproduction: nothing re-derived, INTACT at best", async () => {
    const capsule = signedCapsule({
      attestation: { records: [] },
      reproduction: reproduction({ graphDefinition: null })
    });
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.reproducible).toBe(false);
    expect(result.verdict).toBe("intact");
    expect(result.notes).toContain(
      "No reproduction data (graph + entry state) in the capsule — nothing was re-derived."
    );
    expect(result.notes.some((note) => note.startsWith("Replay missing"))).toBe(false);
  });

  it("refuses a replay of a graph that names no entry node, even from an entry state that names none", async () => {
    // `undefined === undefined`: without the type guard the two would agree and the replay run.
    const result = await verifyReproduction({
      graphDefinition: { ...ENTRY, entryNodeId: undefined },
      entryState: {}
    });
    expect(result.reproducible).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.verdict).toBe("not-verified");
    expect(result.notes.join(" ")).toMatch(
      /Replay refused: the entry state does not start at the graph's entry node/
    );
  });

  it("names a replay that could not run, and reads NOT VERIFIED", async () => {
    // A graph the engine cannot execute (or no engine at all): the replay throws, the note says so.
    const result = await verifyReproduction({});
    expect(result.reproducible).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.verdict).toBe("not-verified");
    expect(result.notes.some((note) => note.startsWith("Replay could not run:"))).toBe(true);
  });
});

describe("CLI trust verdict", () => {
  const originalArgv = process.argv;
  let directory: string | undefined;

  /** Run the CLI with these arguments (after the program name) and capture what it prints. */
  const runCliArgs = async (args: string[]) => {
    process.argv = [process.execPath, "ailu-verify", ...args];
    const log = vi.spyOn(console, "log").mockImplementation(() => {});
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    const exit = vi.spyOn(process, "exit").mockImplementation(() => {
      throw new Error("CLI exit");
    });
    vi.resetModules();
    await expect(import("./cli.js")).rejects.toThrow("CLI exit");
    return {
      output: log.mock.calls.flat().join("\n"),
      errors: error.mock.calls.flat().join("\n"),
      exit
    };
  };

  const writeCapsule = (capsule: Capsule): string => {
    directory = mkdtempSync(join(process.cwd(), ".verify-cli-"));
    const file = join(directory, "capsule.json");
    writeFileSync(file, JSON.stringify(capsule));
    return file;
  };

  const runCli = (capsule: Capsule, keyArgs: string[]) =>
    runCliArgs([writeCapsule(capsule), ...keyArgs]);

  afterEach(() => {
    process.argv = originalArgv;
    vi.restoreAllMocks();
    if (directory !== undefined) rmSync(directory, { recursive: true, force: true });
  });

  it("exits 2 on `--key` without a value: a pin was asked for, none was given", async () => {
    const { exit } = await runCli(signedCapsule({ attestation: { records: [] } }), ["--key"]);
    expect(exit).toHaveBeenCalledWith(2);
  });

  // Exit codes: 0 VERIFIED, 1 NOT VERIFIED, 2 usage, 3 INTACT (integrity holds, not proven).
  it.each([
    ["absent", 3, "◐ INTACT — origin not proven"],
    ["empty", 1, "✗ NOT VERIFIED"],
    ["wrong", 1, "✗ NOT VERIFIED"],
    ["trusted", 3, "◐ INTACT — run not re-derived"]
  ] as const)("uses the trust anchor for its verdict and exit status (%s)", async (mode, code, verdict) => {
    const capsule = signedCapsule({ attestation: { records: [] } });
    const keyArgs =
      mode === "absent"
        ? []
        : [
            "--key",
            mode === "trusted"
              ? capsule.signature.publicKey
              : mode === "empty"
                ? ""
                : signedCapsule().signature.publicKey
          ];
    const { output, exit } = await runCli(capsule, keyArgs);
    expect(exit).toHaveBeenCalledWith(code);
    expect(output).toContain(verdict);
    expect(output).not.toContain("✓ VERIFIED");
    expect(output).toContain(mode === "trusted" ? "✓ TRUSTED" : "✗ UNTRUSTED");
    expect(output).toContain("  chain        — not applicable (no records)");
  });

  it("reads an unpinned capsule that attests decisions without reproduction as NOT VERIFIED", async () => {
    const capsule = signedCapsule({ attestation: { records: [gateRecord()] }, reproduction: null });
    const { output, exit } = await runCli(capsule, []);
    expect(exit).toHaveBeenCalledWith(1);
    expect(output).toContain("✗ FAIL — replay missing");
  });

  it.each(["absent", "valid", "broken"])("reports the applicable chain check (%s)", async (mode) => {
    const record = gateRecord();
    if (mode === "broken") record.resolvedBy = "mallory";
    const capsule = signedCapsule(mode === "absent" ? {} : { attestation: { records: [record] } });
    const { output, exit } = await runCli(capsule, ["--key", capsule.signature.publicKey]);
    // The record is signed by its own key, not the issuer's (G2): the chain fails.
    expect(output).toContain(`  chain        ${mode === "absent" ? "— not applicable (no records)" : "✗ FAIL"}`);
    // Nothing to re-derive: INTACT with no record; a record without reproduction is NOT VERIFIED.
    expect(exit).toHaveBeenCalledWith(mode === "absent" ? 3 : 1);
  });

  it("takes the capsule wherever it stands relative to --key", async () => {
    const capsule = signedCapsule({ attestation: { records: [] } });
    const file = writeCapsule(capsule);
    const { output, exit } = await runCliArgs(["--key", capsule.signature.publicKey, file]);
    expect(exit).toHaveBeenCalledWith(3);
    expect(output).toContain("✓ TRUSTED");
  });

  it("exits 2 with the usage when no capsule is given", async () => {
    const { errors, exit } = await runCliArgs([]);
    expect(exit).toHaveBeenCalledWith(2);
    expect(errors).toBe("Usage: ailu-verify <capsule.json> [--key <base64-spki-public-key>]");
  });

  it("exits 2 with the usage when --key is followed by a flag, not a key", async () => {
    const file = writeCapsule(signedCapsule({ attestation: { records: [] } }));
    const { errors, exit } = await runCliArgs([file, "--key", "--other"]);
    expect(exit).toHaveBeenCalledWith(2);
    expect(errors).toContain("Usage: ailu-verify");
  });

  it("exits 2 naming the file when the capsule cannot be read or parsed", async () => {
    const missing = join(process.cwd(), ".verify-cli-missing.json");
    const unreadable = await runCliArgs([missing]);
    expect(unreadable.exit).toHaveBeenCalledWith(2);
    expect(unreadable.errors).toContain(`Cannot read capsule '${missing}': `);
    vi.restoreAllMocks();
    directory = mkdtempSync(join(process.cwd(), ".verify-cli-"));
    const garbage = join(directory, "capsule.json");
    writeFileSync(garbage, "not json");
    const unparsable = await runCliArgs([garbage]);
    expect(unparsable.exit).toHaveBeenCalledWith(2);
    expect(unparsable.errors).toContain(`Cannot read capsule '${garbage}': `);
  });

  it("prints each check on its own line, the signing key, and the notes", async () => {
    const capsule = signedCapsule({ attestation: { records: [] } });
    const { output } = await runCli(capsule, ["--key", capsule.signature.publicKey]);
    expect(output).toContain("  signature    ✓ PASS");
    expect(output).toContain("  key pinned   ✓ PASS");
    expect(output).toContain("  issuer       ✓ TRUSTED");
    expect(output).toContain("  replay       — no reproduction data");
    expect(output).toContain(`  signing key  ${capsule.signature.publicKey}`);
    expect(output).toContain("  • No attestation records (the run had no governed approvals).");
  });

  it("fails the signature and key lines of a tampered capsule pinned to another key", async () => {
    const capsule = signedCapsule({ claim: "original" });
    capsule.claim = "forged";
    const { output, exit } = await runCli(capsule, ["--key", signedCapsule().signature.publicKey]);
    expect(exit).toHaveBeenCalledWith(1);
    expect(output).toContain("  signature    ✗ FAIL");
    expect(output).toContain("  key pinned   ✗ FAIL");
  });

  it("states every reason an unpinned capsule without reproduction is only INTACT", async () => {
    const { output, exit } = await runCli(signedCapsule({ attestation: { records: [] } }), []);
    expect(exit).toHaveBeenCalledWith(3);
    expect(output).toContain("  key pinned   — not pinned");
    expect(output).toContain(
      "◐ INTACT — origin not proven: pass --key to pin the issuer; run not re-derived: the capsule carries no reproduction data."
    );
  });

  it("prints the replay line of a capsule whose reproduction was refused as a failure", async () => {
    const capsule = signedCapsule({
      attestation: { records: [] },
      reproduction: {
        entryCheckpointId: "run:entry",
        entryState: {},
        journal: {},
        graphDefinition: { entryNodeId: "a" }
      }
    });
    const { output, exit } = await runCli(capsule, ["--key", capsule.signature.publicKey]);
    expect(exit).toHaveBeenCalledWith(1);
    expect(output).toContain("  replay       ✗ FAIL");
    expect(output).toContain("✗ NOT VERIFIED.");
  });
});
