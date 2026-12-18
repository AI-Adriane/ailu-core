import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import {
  Ed25519Attestor,
  InMemoryApprovalEngine,
  exampleGraphs,
  runCatalogGraph,
  resumeCatalogGraph,
  replayCatalogGraph,
  rustEngineAvailable,
  type ApprovalRequest,
  type AttestationRecord,
  type GraphDefinition,
  type RunId
} from "@ailu-ai/graph-sdk";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { verifyCapsule, type Capsule } from "./verify.js";

// A spy on the replay that still runs the real one: it proves when verifyCapsule does NOT replay
// (AILU_FS_BACKEND_URL set). verify.js imports the same mocked module.
vi.mock("@ailu-ai/graph-sdk", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  const replay = actual.replayCatalogGraph as (...args: unknown[]) => unknown;
  return { ...actual, replayCatalogGraph: vi.fn((...args: unknown[]) => replay(...args)) };
});

/** How the signer's decisions are attested in a capsule. */
type Attesting = {
  /** Sign each decision's call key (ADR 0051 D2); off = a record attested before ADR 0051. */
  signCallKey: boolean;
  /** Change the request before it is signed — to sign another call than the one the run asked. */
  alter?: (request: ApprovalRequest) => ApprovalRequest;
  /** Leave the capsule's unsigned decision summary (`replay.decisions.attested`) empty. */
  emptySummary?: boolean;
};

/**
 * The issuer's key: the control plane signs its attestation chain and the bundle with the same key
 * (the one its JWKS publishes), which the verifier requires (G2).
 */
const ISSUER = generateKeyPairSync("ed25519");

/** Ed25519-sign a capsule body the way the control plane does: sha256(bundle-minus-signature). */
/** The issuer's key as `--key` takes it: what a verifier obtains out of band (the JWKS). */
const PINNED = {
  expectedPublicKey: ISSUER.publicKey.export({ type: "spki", format: "der" }).toString("base64")
};

/** A forger's key: they sign the bundle AND the chain with it. */
const FORGER = generateKeyPairSync("ed25519");

const signBody = (body: Record<string, unknown>, keys = ISSUER): Capsule => {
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
  } as Capsule;
};

/**
 * Every variable the engine reads to reach a model: the provider keys, the local-server flags,
 * offline mode (`AILU_LLM_MOCK`) and record mode (`AILU_LLM_RECORD`).
 */
const MODEL_ENV = [
  "ANTHROPIC_API_KEY",
  "OPENAI_API_KEY",
  "GEMINI_API_KEY",
  "GOOGLE_API_KEY",
  "MISTRAL_API_KEY",
  "OPENROUTER_API_KEY",
  "MINIMAX_API_KEY",
  "HF_TOKEN",
  "HUGGINGFACE_API_KEY",
  "AILU_USE_OLLAMA",
  "AILU_USE_LMSTUDIO",
  "AILU_LLM_MOCK",
  "AILU_LLM_RECORD",
  "AILU_PII_REDACTOR_URL",
  "AILU_SECRETS_REDACTOR_URL",
  "AILU_LLMLINGUA_URL",
  "AILU_RERANK_ENDPOINT",
  "AILU_FS_BACKEND_URL"
] as const;

/**
 * Unset every model variable — the list above plus ANY `AILU_*` or `*_API_KEY` the host (a
 * developer's shell, the CI) happens to carry — and return what restores them all.
 */
const stripModelEnv = (): (() => void) => {
  const names = new Set<string>([
    ...MODEL_ENV,
    ...Object.keys(process.env).filter((name) => /^AILU_|_API_KEY$/.test(name))
  ]);
  const saved = [...names].map((name) => [name, process.env[name]] as const);
  for (const name of names) delete process.env[name];
  return () => {
    for (const [name, value] of saved) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  };
};

/** Run `fn` with `values` set and every other model variable unset, then restore them all. */
const withModelEnv = async <T>(
  values: Partial<Record<(typeof MODEL_ENV)[number], string>>,
  fn: () => Promise<T>
): Promise<T> => {
  const restore = stripModelEnv();
  Object.assign(process.env, values);
  try {
    return await fn();
  } finally {
    restore();
  }
};

// Every case runs in a bare model environment, whatever the CI or the shell sets: a verdict must
// not depend on the host (a provider key, offline mode, or a service such as AILU_FS_BACKEND_URL,
// which makes the verifier refuse to replay). The cases that need a variable set it themselves.
let restoreHostEnv: (() => void) | undefined;
beforeEach(() => {
  restoreHostEnv = stripModelEnv();
  // Each case reads the replay spy from a clean slate.
  vi.mocked(replayCatalogGraph).mockClear();
});
afterEach(() => {
  restoreHostEnv?.();
  restoreHostEnv = undefined;
});

/**
 * Record a run the way a fixture needs it: journaled, and offline (the deterministic mock stands in
 * for the provider). The offline flag lives only while recording — never while verifying.
 */
const record = <T>(fn: () => Promise<T>): Promise<T> =>
  withModelEnv({ AILU_LLM_RECORD: "1", AILU_LLM_MOCK: "1" }, fn);

/** The recorded journal as a capsule carries it: the LLM calls among the rest. */
type Journal = { decisions?: { calls?: unknown[] } } & Record<string, unknown>;

/**
 * Build a genuine capsule the way the control plane does: run the demo graph, approve and attest
 * what it filed, then Ed25519-sign the bundle.
 */
const buildCapsule = async (
  attesting: Attesting = { signCallKey: true },
  /** Change the recorded journal before the issuer signs the capsule. */
  alterJournal: (journal: Journal) => Journal = (journal) => journal
): Promise<Capsule> => {
  const def = exampleGraphs().find((g) => g.slug === "approval-demo")?.definition;
  if (def === undefined) throw new Error("approval-demo example graph not found");
  if (!def.nodes.some((node) => node.type === "agent")) {
    throw new Error("approval-demo has no agent node");
  }
  const engine = new InMemoryApprovalEngine();
  const outcome = await record(() =>
    runCatalogGraph(def, {
      initialData: { input: "Refund ORD-8830 (duplicate charge)." },
      onEvent: () => {},
      providerKeys: {},
      approvalEngine: engine
    })
  );
  const attestor = new Ed25519Attestor(ISSUER, { signCallKey: attesting.signCallKey });
  const records: AttestationRecord[] = [];
  for (const pending of await engine.getPending()) {
    const approved = await engine.approve(pending.id, "alice");
    const signed = attesting.alter === undefined ? approved : attesting.alter(approved);
    records.push(attestor.attest(signed, records.at(-1)?.payloadHash ?? null));
  }
  const body = {
    schemaVersion: "1",
    reproduction: {
      entryCheckpointId: "verify-test-run:entry",
      entryState: outcome.entryState,
      journal: alterJournal(JSON.parse(outcome.replayJournal ?? "{}") as Journal),
      graphDefinition: def
    },
    attestation: { records },
    replay: {
      decisions: {
        attested: attesting.emptySummary
          ? []
          : (outcome.pendingApprovals ?? []).map((p) => ({ subject: p.subject }))
      }
    }
  };
  return signBody(body);
};

/** A component assembles a draft, then a human gate approves it: the control plane's content flow. */
const GATED_DRAFT = {
  id: "gated-draft",
  version: "0.0.0",
  name: "gated-draft",
  channels: {
    docType: { type: "string", reducer: "replace", default: "" },
    body: { type: "string", reducer: "replace", default: "" }
  },
  nodes: [
    {
      id: "assemble",
      type: "action",
      label: "assemble",
      metadata: {
        component: { kind: "promptBuilder", params: { into: "body", template: "{{body}}" } }
      }
    },
    { id: "approve", type: "human-gate", label: "Approve the draft", producer: "assemble" }
  ],
  edges: [{ id: "e_assemble_approve", from: "assemble", to: "approve", type: "default" }],
  entryNodeId: "assemble"
} as unknown as GraphDefinition;

/** Two human gates in a row: `assemble → approve → approve2`. */
const GATED_TWICE = {
  ...GATED_DRAFT,
  id: "gated-twice",
  name: "gated-twice",
  nodes: [...GATED_DRAFT.nodes, { id: "approve2", type: "human-gate", label: "Approve again" }],
  edges: [
    ...GATED_DRAFT.edges,
    { id: "e_approve_approve2", from: "approve", to: "approve2", type: "default" }
  ]
} as unknown as GraphDefinition;

/**
 * A capsule of a run that stops at a human gate (`assemble → approve`): a member approves or
 * rejects the gate's request and the decision is attested. `wrong-gate` honestly signs a decision
 * on a gate the run never reaches — the negative control. `p1` and `p2` put, before the gate's
 * genuine link, a link of the SAME request id that signs another decision (a tool call, another
 * gate): forged evidence a quorum must not hide. `p4` and `p9` move the entry state onto a gate
 * so the replay skips the path to it (P4: the gate the run reached, with an empty journal; P9: the
 * second of two gates, attesting only that one) — what the entry-state guard (G1) refuses.
 */
const buildGateCapsule = async (
  decision:
    | "approved"
    | "rejected"
    | "changes_requested"
    | "wrong-gate"
    | "quorum"
    | "quorum-twice"
    | "quorum-mixed"
    | "p1"
    | "p2"
    | "p4"
    | "p9"
    | "foreign-chain"
    | "forged"
): Promise<Capsule> => {
  const runId = `verify-gate-${decision}` as RunId;
  const engine = new InMemoryApprovalEngine();
  const graph = decision === "p9" ? GATED_TWICE : GATED_DRAFT;
  const outcome = await record(() =>
    runCatalogGraph(graph, {
      runId,
      initialData: { body: "The draft.", docType: "memo" },
      approvalEngine: engine
    })
  );
  const [filed] = await engine.getPending(runId);
  if (filed === undefined) throw new Error("the gate filed no request");
  const resolved =
    decision === "changes_requested"
      ? await engine.requestChanges(filed.id, "member", "shorter")
      : decision === "rejected"
        ? await engine.reject(filed.id, "member", "not this one")
        : await engine.approve(filed.id, "member");
  const signed =
    decision === "wrong-gate"
      ? { ...resolved, subject: { description: "gate:some-other-gate" } }
      : decision === "p9"
        ? { ...resolved, subject: { description: "gate:approve2" } }
        : resolved;
  const entryState =
    decision === "p4"
      ? { ...outcome.entryState, status: "suspended", currentNodeId: "approve" }
      : decision === "p9"
        ? { ...outcome.entryState, currentNodeId: "approve2" }
        : outcome.entryState;
  // `foreign-chain`: the bundle is the issuer's, the chain is signed by another key.
  // `forged`: a forger signs the chain and the bundle with their own key — every check holds.
  const keys = decision === "forged" ? FORGER : ISSUER;
  const attestor = new Ed25519Attestor(decision === "foreign-chain" ? undefined : keys, {
    signCallKey: true
  });
  // A quorum (two signatures): the signature given before the last, then the resolution — two
  // links of the same request. P1/P2: a link of the same id that signs another decision.
  const firstSigned =
    decision === "quorum"
      ? { ...signed, resolvedBy: "first-member" }
      : decision === "quorum-twice"
        ? { ...signed }
        : decision === "quorum-mixed"
          ? { ...signed, resolvedBy: "first-member", status: "rejected" as const }
          : decision === "p1"
            ? {
                ...signed,
                subject: {
                  description: "tool:wire_transfer",
                  callKey: `wire_transfer#${"b".repeat(64)}`
                }
              }
            : decision === "p2"
              ? { ...signed, subject: { description: "gate:legal" } }
              : undefined;
  const first = firstSigned === undefined ? [] : [attestor.attest(firstSigned, null)];
  const records = [...first, attestor.attest(signed, first.at(-1)?.payloadHash ?? null)];
  return signBody(
    {
      schemaVersion: "1",
      run: { status: decision === "rejected" ? "rejected" : "completed" },
      reproduction: {
        entryCheckpointId: `${runId}:entry`,
        entryState,
        journal: decision === "p4" ? {} : JSON.parse(outcome.replayJournal ?? "{}"),
        graphDefinition: graph
      },
      attestation: { records },
      replay: { decisions: { attested: records.map((record) => ({ subject: record.subject })) } }
    },
    keys
  );
};

/**
 * Every case builds its capsule by running a graph, and checks the replay, on the native engine.
 * Without `@ailu-ai/napi` they are SKIPPED — explicitly, and counted by the reporter — never passed
 * in silence. With `AILU_REQUIRE_NATIVE=1` (CI), a missing engine fails the suite instead.
 */
const NATIVE = rustEngineAvailable();

it.runIf(process.env.AILU_REQUIRE_NATIVE === "1")(
  "runs on the native engine (AILU_REQUIRE_NATIVE=1)",
  () => {
    expect(NATIVE).toBe(true);
  }
);

describe.skipIf(!NATIVE)("verifyCapsule", () => {
  it("verifies a genuine capsule — signature holds, and replay reproduces the attested decisions", async () => {
    const capsule = await buildCapsule();
    const unpinned = await verifyCapsule(capsule);
    expect(unpinned.signatureValid).toBe(true);
    expect(unpinned.chainValid).toBe(true);
    expect(unpinned.issuerTrusted).toBe(false);
    expect(unpinned.ok).toBe(false);
    const result = await verifyCapsule(capsule, PINNED);
    expect(result.issuerTrusted).toBe(true);
    expect(result.signatureValid).toBe(true);
    expect(result.chainValid).toBe(true); // empty chain is vacuously valid
    expect(unpinned.replayValid).toBe(true);
    // The load-bearing claim: re-derivation reproduces the attested decision (needs the native engine).
    expect(result.reproducible).toBe(true);
    expect(result.replayValid).toBe(true);
    expect(result.verdict).toBe("verified");
    expect(result.ok).toBe(true);
  });

  it("verifies a run with an agent node with no provider key and no AILU_LLM_MOCK (replay needs neither)", async () => {
    const capsule = await buildCapsule();
    // The verifier's environment: no key, no offline mode, no record mode — `npx` on a bare machine.
    const result = await withModelEnv({}, () => {
      // Assert the environment really is bare, whatever the CI or the shell set.
      const leaked = Object.keys(process.env).filter((name) =>
        /^AILU_|_API_KEY$|^HF_TOKEN$/.test(name)
      );
      expect(leaked).toEqual([]);
      return verifyCapsule(capsule, PINNED);
    });
    expect(result.notes).toEqual([]);
    expect(result.reproducible).toBe(true);
    expect(result.replayValid).toBe(true);
    expect(result.ok).toBe(true);
  });

  it("fails the same agent-node capsule with one byte altered, with no key and no AILU_LLM_MOCK", async () => {
    // Negative control of the demonstration, NOT a test of the 2.7.4 fix: the altered byte breaks
    // the signature before any replay runs, so this reads NOT VERIFIED with or without the fix (as
    // does the gate case « fails a capsule with one byte altered » below). It shows that the
    // keyless VERIFIED above is not a verifier that accepts anything in a bare environment.
    const capsule = await buildCapsule();
    const text = JSON.stringify(capsule);
    const altered = text.replace("ORD-8830", "ORD-8831");
    expect(altered.length).toBe(text.length);
    expect(altered).not.toBe(text);
    const result = await withModelEnv({}, () =>
      verifyCapsule(JSON.parse(altered) as Capsule, PINNED)
    );
    expect(result.signatureValid).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("fails an issuer-signed agent-node capsule whose LLM journal is incomplete, with no key and no AILU_LLM_MOCK", async () => {
    // The issuer signs a journal missing the agent's last recorded LLM call: the signature, the
    // pinned key and the chain all hold, but the replay meets a call the journal does not hold
    // (a journal gap, never a live call) and cannot re-derive the attested decision.
    let recordedCalls = 0;
    const capsule = await buildCapsule({ signCallKey: true }, (journal) => {
      const calls = journal.decisions?.calls ?? [];
      recordedCalls = calls.length;
      return { ...journal, decisions: { ...journal.decisions, calls: calls.slice(0, -1) } };
    });
    expect(recordedCalls).toBeGreaterThan(0);
    const result = await withModelEnv({}, () => {
      const leaked = Object.keys(process.env).filter((name) =>
        /^AILU_|_API_KEY$|^HF_TOKEN$/.test(name)
      );
      expect(leaked).toEqual([]);
      return verifyCapsule(capsule, PINNED);
    });
    expect(result.signatureValid).toBe(true);
    expect(result.keyPinned).toBe(true);
    expect(result.chainValid).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.ok).toBe(false);
    // The replay RAN and diverged at the journal gap — not a replay that could not start (a missing
    // key, before 2.7.4, also read NOT VERIFIED; this tells the two apart).
    expect(result.notes.some((note) => note.includes("did NOT reproduce"))).toBe(true);
    expect(result.notes.some((note) => note.includes("could not run"))).toBe(false);
  });

  /** The services a replay may reach when the environment sets them (2.7.4, review VS-003 R1). */
  const REACHABLE = [
    "AILU_PII_REDACTOR_URL",
    "AILU_SECRETS_REDACTOR_URL",
    "AILU_LLMLINGUA_URL",
    "AILU_RERANK_ENDPOINT"
  ] as const;

  /** Verify pinned in a bare environment plus `values`, capturing what goes to stderr. */
  const verifyCapturingStderr = async (
    capsule: Capsule,
    values: Partial<Record<(typeof MODEL_ENV)[number], string>>
  ) => {
    const written: string[] = [];
    const spy = vi.spyOn(process.stderr, "write").mockImplementation((chunk: unknown) => {
      written.push(String(chunk));
      return true;
    });
    try {
      const result = await withModelEnv(values, () => verifyCapsule(capsule, PINNED));
      return { result, stderr: written.join("") };
    } finally {
      spy.mockRestore();
    }
  };

  for (const name of REACHABLE) {
    it(`qualifies the verdict when ${name} is set: a stderr warning and « replay may reach: ${name} »`, async () => {
      const capsule = await buildCapsule();
      // A closed local port: nothing leaves the machine, whatever the engine does with the URL.
      const { result, stderr } = await verifyCapturingStderr(capsule, {
        [name]: "http://127.0.0.1:9"
      });
      expect(result.notes).toContain(`replay may reach: ${name}`);
      expect(result.notes.filter((note) => note.startsWith("replay may reach:"))).toEqual([
        `replay may reach: ${name}`
      ]);
      expect(stderr).toContain(`ailu-verify: warning: ${name} is set`);
    });
  }

  it("counts a variable set to whitespace only as set, as the engine does: note and warning", async () => {
    // The engine builds a client on any value but "" (`!value.is_empty()`), so a blank URL is used.
    const capsule = await buildCapsule();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_PII_REDACTOR_URL: "   ",
      AILU_RERANK_ENDPOINT: " "
    });
    expect(result.notes).toContain("replay may reach: AILU_PII_REDACTOR_URL");
    expect(result.notes).toContain("replay may reach: AILU_RERANK_ENDPOINT");
    expect(stderr).toContain("ailu-verify: warning: AILU_PII_REDACTOR_URL is set");
  });

  it("counts a variable set to the empty string as unset: no note, no warning", async () => {
    const capsule = await buildCapsule();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_PII_REDACTOR_URL: "",
      AILU_FS_BACKEND_URL: ""
    });
    expect(result.notes.some((note) => /^replay may reach:|^refused:/.test(note))).toBe(false);
    expect(stderr).not.toContain("ailu-verify: warning");
    expect(result.ok).toBe(true);
  });

  it("refuses to replay while AILU_FS_BACKEND_URL is set: NOT VERIFIED, named reason, no replay call", async () => {
    // The fs tools are native — the journal does not serve them — so a replay would WRITE the
    // capsule's content to that backend. The verifier must not replay at all.
    const capsule = await buildCapsule();
    vi.mocked(replayCatalogGraph).mockClear();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_FS_BACKEND_URL: "http://127.0.0.1:9"
    });
    expect(vi.mocked(replayCatalogGraph)).not.toHaveBeenCalled();
    // Signature, key and chain are still checked and reported.
    expect(result.signatureValid).toBe(true);
    expect(result.keyPinned).toBe(true);
    expect(result.chainValid).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.ok).toBe(false);
    expect(result.notes).toContain(
      "refused: AILU_FS_BACKEND_URL is set — unset it (env -i) for an offline verification"
    );
    // No replay note of any kind: the replay leg never started.
    expect(result.notes.some((note) => /^Replay|^replay may reach/.test(note))).toBe(false);
    expect(stderr).toContain("ailu-verify: warning: AILU_FS_BACKEND_URL is set");
  });

  it("refuses to replay when AILU_FS_BACKEND_URL holds whitespace only, as the engine would use it", async () => {
    const capsule = await buildCapsule();
    vi.mocked(replayCatalogGraph).mockClear();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_FS_BACKEND_URL: "   "
    });
    expect(vi.mocked(replayCatalogGraph)).not.toHaveBeenCalled();
    expect(result.notes).toContain(
      "refused: AILU_FS_BACKEND_URL is set — unset it (env -i) for an offline verification"
    );
    expect(stderr).toContain("ailu-verify: warning: AILU_FS_BACKEND_URL is set");
    expect(result.ok).toBe(false);
  });

  it("ignores AILU_FS_BACKEND_URL when no replay is planned: no decision, no reproduction → INTACT", async () => {
    const capsule = signBody({
      schemaVersion: "1",
      attestation: { records: [] },
      reproduction: null
    });
    vi.mocked(replayCatalogGraph).mockClear();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_FS_BACKEND_URL: "http://127.0.0.1:9"
    });
    expect(vi.mocked(replayCatalogGraph)).not.toHaveBeenCalled();
    expect(result.notes.some((note) => note.startsWith("refused:"))).toBe(false);
    expect(stderr).not.toContain("ailu-verify: warning");
    expect(result.issuerTrusted).toBe(true);
    expect(result.verdict).toBe("intact");
    expect(result.ok).toBe(false);
  });

  it("ignores AILU_FS_BACKEND_URL when no replay is planned: decisions, no reproduction → NOT VERIFIED (replay missing)", async () => {
    const genuine = await buildGateCapsule("approved");
    const body: Record<string, unknown> = { ...genuine, reproduction: null };
    delete body.signature;
    const capsule = signBody(body);
    vi.mocked(replayCatalogGraph).mockClear();
    const { result, stderr } = await verifyCapturingStderr(capsule, {
      AILU_FS_BACKEND_URL: "http://127.0.0.1:9"
    });
    expect(vi.mocked(replayCatalogGraph)).not.toHaveBeenCalled();
    expect(result.notes.join(" ")).toMatch(/Replay missing/);
    expect(result.notes.some((note) => note.startsWith("refused:"))).toBe(false);
    expect(stderr).not.toContain("ailu-verify: warning");
    expect(result.reproducible).toBe(false);
    expect(result.verdict).toBe("not-verified");
    expect(result.ok).toBe(false);
  });

  it("adds no « replay may reach » note and writes no warning in a bare environment", async () => {
    const capsule = await buildCapsule();
    const { result, stderr } = await verifyCapturingStderr(capsule, {});
    expect(result.notes.some((note) => note.startsWith("replay may reach:"))).toBe(false);
    expect(stderr).not.toContain("ailu-verify: warning");
    expect(result.ok).toBe(true);
  });

  it("the replay spy sees the call when one happens: a capsule with a reproduction, no AILU_FS_BACKEND_URL", async () => {
    // Positive control of the spy the refusal cases rely on: their `not.toHaveBeenCalled()` only
    // proves something if the same spy records a replay that does run.
    const capsule = await buildCapsule();
    vi.mocked(replayCatalogGraph).mockClear();
    const { result } = await verifyCapturingStderr(capsule, {});
    expect(vi.mocked(replayCatalogGraph)).toHaveBeenCalled();
    expect(vi.mocked(replayCatalogGraph)).toHaveBeenCalledTimes(1);
    expect(result.reproducible).toBe(true);
    expect(result.ok).toBe(true);
  });

  it("fails a tampered capsule — the signature breaks", async () => {
    const capsule = await buildCapsule();
    if (capsule.reproduction != null) {
      capsule.reproduction.entryState = { tampered: true };
    }
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.signatureValid).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("fails a replay of another call than the one signed (ADR 0051 D3)", async () => {
    // The attested record signs a different refund than the run asks for: the chain and the
    // capsule signature hold, the replay does not reproduce the signed call.
    const capsule = await buildCapsule({
      signCallKey: true,
      alter: (request) => ({
        ...request,
        subject: { ...request.subject, callKey: `refund#${"0".repeat(64)}` } as never
      })
    });
    const result = await verifyCapsule(capsule, { expectedPublicKey: capsule.signature.publicKey });
    expect(result.signatureValid).toBe(true);
    expect(result.chainValid).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("verifies evidence attested before call keys, by its subjects", async () => {
    const capsule = await buildCapsule({ signCallKey: false });
    expect(capsule.attestation?.records?.every((record) => record.callKey === undefined)).toBe(
      true
    );
    const result = await verifyCapsule(capsule, PINNED);
    expect(result.replayValid).toBe(true);
    expect(result.ok).toBe(true);
  });

  it("reads the attested decisions from the verified records, not the unsigned summary", async () => {
    // The capsule's unsigned `replay.decisions.attested` says nothing was decided; the signed
    // records say the refund was. The verdict follows the records (ADR 0051 D3, R8).
    const capsule = await buildCapsule({ signCallKey: true, emptySummary: true });
    const records = capsule.attestation?.records ?? [];
    expect(records.length).toBeGreaterThan(0);
    const result = await verifyCapsule(capsule);
    expect(result.replayValid).toBe(true);
  });

  it("rejects when the signing key does not match the pinned key", async () => {
    const capsule = await buildCapsule();
    const result = await verifyCapsule(capsule, { expectedPublicKey: "a-different-known-key" });
    expect(result.keyPinned).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("detects an altered change request digest after approval", async () => {
    const approvalEngine = new InMemoryApprovalEngine();
    const first = await record(() =>
      runCatalogGraph(GATED_DRAFT, {
        initialData: { body: "The draft.", docType: "memo" },
        approvalEngine
      })
    );
    expect(first.status).toBe("suspended");
    const { runId } = first.state;
    const [original] = await approvalEngine.getPending(runId);
    const changes = await approvalEngine.requestChanges(original!.id, "member", "shorter");
    const revised = await record(() =>
      resumeCatalogGraph(GATED_DRAFT, first.state, { approvalEngine })
    );
    expect(revised.status).toBe("suspended");
    const [successor] = await approvalEngine.getPending(runId);
    expect(successor).toMatchObject({ supersedesApprovalId: changes.id, changeRound: 1 });
    const approved = await approvalEngine.approve(successor!.id, "member");
    const done = await record(() =>
      resumeCatalogGraph(GATED_DRAFT, revised.state, { approvalEngine })
    );
    expect(done.status).toBe("completed");

    const attestor = new Ed25519Attestor(ISSUER, { signCallKey: true });
    const request = attestor.attest(changes);
    const approval = attestor.attest(approved, request.payloadHash);
    expect(request.changeRequestSha256).toBe(createHash("sha256").update("shorter").digest("hex"));
    // This graph has no model, tool or host calls. Only the clock spans the three segments.
    const journals = [first, revised, done].map(
      (run) => JSON.parse(run.replayJournal!) as Journal & { clock: string[] }
    );
    const body = {
      schemaVersion: "1",
      run: { status: done.status },
      reproduction: {
        entryCheckpointId: `${runId}:entry`,
        entryState: first.entryState,
        journal: { ...journals[0], clock: journals.flatMap((journal) => journal.clock) },
        graphDefinition: GATED_DRAFT
      },
      attestation: { records: [request, approval] }
    };
    expect(await verifyCapsule(signBody(body), PINNED)).toMatchObject({
      signatureValid: true,
      chainValid: true
    });

    // Re-sign the bundle to isolate the attestation chain's check of the digest.
    const altered = { ...request, changeRequestSha256: "0".repeat(64) };
    const tampered = signBody({ ...body, attestation: { records: [altered, approval] } });
    expect(await verifyCapsule(tampered, PINNED)).toMatchObject({
      signatureValid: true,
      chainValid: false,
      ok: false
    });
  });
});

describe.skipIf(!NATIVE)("verifyCapsule on a run that stops at a human gate", () => {
  for (const decision of ["approved", "rejected", "changes_requested"] as const) {
    it(`verifies a genuine capsule whose gate was ${decision}: the replay re-derives the gate`, async () => {
      const result = await verifyCapsule(await buildGateCapsule(decision), PINNED);
      expect(result.signatureValid).toBe(true);
      expect(result.chainValid).toBe(true);
      expect(result.reproducible).toBe(true);
      expect(result.replayValid).toBe(true);
      expect(result.ok).toBe(true);
    });
  }

  for (const [variant, what] of [
    ["quorum-twice", "a signer who signed twice"],
    ["quorum-mixed", "a signature that decided otherwise"]
  ] as const) {
    it(`fails a quorum that hides ${what} behind its last link`, async () => {
      const capsule = await buildGateCapsule(variant);
      expect(capsule.attestation?.records?.length).toBe(2);
      const result = await verifyCapsule(capsule, PINNED);
      expect(result.chainValid).toBe(true);
      expect(result.replayValid).toBe(false);
      expect(result.ok).toBe(false);
    });
  }

  it("verifies a gate signed by a quorum: its signatures are one decision", async () => {
    const capsule = await buildGateCapsule("quorum");
    expect(capsule.attestation?.records?.length).toBe(2);
    const result = await verifyCapsule(capsule, PINNED);
    expect(result.chainValid).toBe(true);
    expect(result.replayValid).toBe(true);
    expect(result.ok).toBe(true);
  });

  for (const [forged, what] of [
    ["p1", "a signed tool call"],
    ["p2", "another gate"]
  ] as const) {
    it(`fails a chain where a link of the gate's id signs ${what} (${forged.toUpperCase()})`, async () => {
      const capsule = await buildGateCapsule(forged);
      const records = capsule.attestation?.records ?? [];
      expect(records.map((record) => record.approvalId)).toEqual([
        records[1]?.approvalId,
        records[1]?.approvalId
      ]);
      const result = await verifyCapsule(capsule, {
        expectedPublicKey: capsule.signature.publicKey
      });
      expect(result.signatureValid).toBe(true);
      expect(result.keyPinned).toBe(true);
      expect(result.chainValid).toBe(true);
      expect(result.replayValid).toBe(false);
      expect(result.ok).toBe(false);
    });
  }

  for (const [forged, what] of [
    ["p4", "on the gate it reached, with an empty journal"],
    ["p9", "on a second gate, skipping the first"]
  ] as const) {
    it(`fails an entry state moved ${what} (${forged.toUpperCase()}, G1)`, async () => {
      const capsule = await buildGateCapsule(forged);
      const result = await verifyCapsule(capsule, {
        expectedPublicKey: capsule.signature.publicKey
      });
      expect(result.signatureValid).toBe(true);
      expect(result.chainValid).toBe(true);
      expect(result.replayValid).toBe(false);
      expect(result.ok).toBe(false);
      expect(result.notes.join(" ")).toMatch(/entry node/);
    });
  }

  it("fails a chain that signs a gate the run never reaches", async () => {
    const result = await verifyCapsule(await buildGateCapsule("wrong-gate"));
    expect(result.signatureValid).toBe(true);
    expect(result.chainValid).toBe(true);
    expect(result.replayValid).toBe(false);
    expect(result.ok).toBe(false);
    expect(result.notes).toContain(
      "Replay did NOT reproduce the attested decisions (1 mismatch(es))."
    );
  });

  it("fails a capsule with one byte altered", async () => {
    const capsule = await buildGateCapsule("approved");
    const text = JSON.stringify(capsule);
    const altered = JSON.parse(
      text.replace('"status":"completed"', '"status":"completeD"')
    ) as Capsule;
    expect(JSON.stringify(altered)).not.toBe(text);
    const result = await verifyCapsule(altered);
    expect(result.signatureValid).toBe(false);
    expect(result.ok).toBe(false);
  });

  it("never reads VERIFIED without a pinned key: a genuine capsule is INTACT, origin not proven", async () => {
    const result = await verifyCapsule(await buildGateCapsule("approved"));
    expect(result.keyPinned).toBeNull();
    expect(result.signatureValid && result.chainValid && result.replayValid).toBe(true);
    expect(result.issuerTrusted).toBe(false);
    expect(result.verdict).toBe("intact");
    expect(result.ok).toBe(false);
  });

  it("never reads VERIFIED for a forger who signs the bundle and the chain with their own key", async () => {
    const capsule = await buildGateCapsule("forged");
    const unpinned = await verifyCapsule(capsule);
    expect(unpinned.signatureValid && unpinned.chainValid && unpinned.replayValid).toBe(true);
    expect(unpinned.issuerTrusted).toBe(false);
    expect(unpinned.verdict).toBe("intact");
    expect(unpinned.ok).toBe(false);
    const pinned = await verifyCapsule(capsule, PINNED);
    expect(pinned.keyPinned).toBe(false);
    expect(pinned.verdict).toBe("not-verified");
    expect(pinned.ok).toBe(false);
  });

  it("fails a capsule that attests decisions but carries no reproduction (replay missing)", async () => {
    const capsule = await buildGateCapsule("approved");
    for (const reproduction of [null, undefined]) {
      const body: Record<string, unknown> = { ...capsule, reproduction };
      delete body.signature;
      const stripped = signBody(body);
      const result = await verifyCapsule(stripped, PINNED);
      expect(result.signatureValid && result.chainValid && result.issuerTrusted).toBe(true);
      expect(result.reproducible).toBe(false);
      expect(result.verdict).toBe("not-verified");
      expect(result.ok).toBe(false);
      expect(result.notes.join(" ")).toMatch(/Replay missing/);
    }
  });

  it.each(["graphDefinition", "entryState"] as const)(
    "fails a capsule that attests decisions but whose reproduction has no %s (replay missing)",
    async (field) => {
      const capsule = await buildGateCapsule("approved");
      const reproduction: Record<string, unknown> = { ...capsule.reproduction };
      delete reproduction[field];
      const body: Record<string, unknown> = { ...capsule, reproduction };
      delete body.signature;
      const result = await verifyCapsule(signBody(body), PINNED);
      expect(result.signatureValid && result.chainValid && result.issuerTrusted).toBe(true);
      expect(result.reproducible).toBe(false);
      expect(vi.mocked(replayCatalogGraph)).not.toHaveBeenCalled();
      expect(result.verdict).toBe("not-verified");
      expect(result.ok).toBe(false);
      expect(result.notes.join(" ")).toMatch(/Replay missing/);
    }
  );

  it("reads INTACT, not VERIFIED, a capsule with no decision and no reproduction", async () => {
    const capsule = signBody({
      schemaVersion: "1",
      attestation: { records: [] },
      reproduction: null
    });
    const result = await verifyCapsule(capsule, PINNED);
    expect(result.keyPinned).toBe(true);
    expect(result.issuerTrusted).toBe(true);
    expect(result.reproducible).toBe(false);
    expect(result.verdict).toBe("intact");
    expect(result.ok).toBe(false);
  });

  it("fails a chain signed by another key than the bundle's (G2)", async () => {
    const capsule = await buildGateCapsule("foreign-chain");
    expect(capsule.attestation?.records?.[0]?.publicKey).not.toBe(capsule.signature.publicKey);
    const unpinned = await verifyCapsule(capsule);
    expect(unpinned.signatureValid).toBe(true);
    expect(unpinned.chainValid).toBe(false);
    expect(unpinned.verdict).toBe("not-verified");
    expect(unpinned.ok).toBe(false);
    expect(unpinned.notes.join(" ")).toMatch(/another key than the capsule's key/);
    // The issuer is pinned and its signature holds: the chain is still refused — a record signed by
    // a key the verifier does not anchor (a retired key, a third party) is not the issuer's.
    const pinned = await verifyCapsule(capsule, PINNED);
    expect(pinned.issuerTrusted).toBe(true);
    expect(pinned.chainValid).toBe(false);
    expect(pinned.verdict).toBe("not-verified");
    expect(pinned.ok).toBe(false);
    expect(pinned.notes.join(" ")).toMatch(/another key than the pinned key/);
  });

  it("fails a chain signed by a retired issuer key once the issuer rotated (G2)", async () => {
    // The chain and the bundle were signed by a key the issuer has since retired; the capsule was
    // re-signed by the current key, the one the verifier pins. The retired key anchors nothing.
    const retired = await buildGateCapsule("approved");
    const CURRENT = generateKeyPairSync("ed25519");
    const body: Record<string, unknown> = { ...retired };
    delete body.signature;
    const rotated = signBody(body, CURRENT);
    const result = await verifyCapsule(rotated, {
      expectedPublicKey: CURRENT.publicKey
        .export({ type: "spki", format: "der" })
        .toString("base64")
    });
    expect(result.issuerTrusted).toBe(true);
    expect(result.replayValid).toBe(true);
    expect(result.chainValid).toBe(false);
    expect(result.verdict).toBe("not-verified");
    expect(result.ok).toBe(false);
  });

  it("fails a capsule whose signed link was altered", async () => {
    const capsule = await buildGateCapsule("approved");
    const [record] = capsule.attestation?.records ?? [];
    if (record === undefined) throw new Error("no record");
    record.subject = "gate:some-other-gate";
    const result = await verifyCapsule(capsule);
    expect(result.signatureValid).toBe(false);
    expect(result.chainValid).toBe(false);
    expect(result.ok).toBe(false);
  });
});

describe.skipIf(!NATIVE)("ailu-verify CLI on a genuine capsule", () => {
  let directory: string | undefined;
  afterEach(() => {
    vi.restoreAllMocks();
    if (directory !== undefined) rmSync(directory, { recursive: true, force: true });
    directory = undefined;
  });

  const runCli = async (capsule: Capsule, args: string[]) => {
    directory = mkdtempSync(join(process.cwd(), ".verify-cli-"));
    const file = join(directory, "capsule.json");
    writeFileSync(file, JSON.stringify(capsule));
    const argv = process.argv;
    process.argv = [process.execPath, "ailu-verify", file, ...args];
    const log = vi.spyOn(console, "log").mockImplementation(() => {});
    const exit = vi.spyOn(process, "exit").mockImplementation(() => {
      throw new Error("CLI exit");
    });
    vi.resetModules();
    try {
      await expect(import("./cli.js")).rejects.toThrow("CLI exit");
    } finally {
      process.argv = argv;
    }
    return { output: log.mock.calls.flat().join("\n"), exit };
  };

  it("exits 0 and prints VERIFIED when the key is pinned and the replay reproduces the gate", async () => {
    const { output, exit } = await runCli(await buildGateCapsule("approved"), [
      "--key",
      PINNED.expectedPublicKey
    ]);
    expect(exit).toHaveBeenCalledWith(0);
    expect(output).toContain("  chain        ✓ PASS");
    expect(output).toContain("  replay       ✓ PASS");
    expect(output).toContain(
      "✓ VERIFIED — trusted issuer; every check passed and the run was re-derived."
    );
  });

  it("exits 1 and prints the replay as failed when it does not reproduce the signed gate", async () => {
    const { output, exit } = await runCli(await buildGateCapsule("wrong-gate"), [
      "--key",
      PINNED.expectedPublicKey
    ]);
    expect(exit).toHaveBeenCalledWith(1);
    expect(output).toContain("  replay       ✗ FAIL");
    expect(output).toContain("✗ NOT VERIFIED.");
  });
});
