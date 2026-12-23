# ADR 0049 — The host keeps each checkpoint

- Status: **Accepted** — approved by Mathieu 2026-10-08 (« fais tout ça », on the status of this
  ADR after 2.6.0). Shipped in **2.6.0**: D1 (the host keeps each checkpoint) and D3 (a running
  checkpoint resumes by re-running its node). Not yet shipped: D2 (`checkpointId` on each lifecycle
  event) and D4 (an effect key per host-tool call) — D5's « one release » did not hold; they come
  in a later minor, Rust and both SDKs together. **Revision 1: Proposed** — 2026-12-23, see below.
- Date: 2026-10-06
- Deciders: Mathieu (owner)
- Driven by the product repo's ADR 0115 (catalog runs checkpoint every node durably) and its
  Revision 1. On 2026-10-06, asked « Point de reprise durable après chaque nœud (moteur +
  produit) : j'écris l'ADR maintenant ? », the owner answered « Oui, ADR moteur + produit ». This
  is the engine half.
- Relates to: [0044](./0044-cooperative-run-cancellation.md) (a run stops at a node boundary,
  after that node's checkpoint), [0045](./0045-host-nodes-in-rust-and-sdk-parity.md) (Rust first,
  both SDKs in the same release; the effect key of a host node).

## Revision 1 (2026-12-23) — a refused checkpoint ends the call, and the runtime forgets the run

- Status: **Proposed**, for 3.1.0.
- Amends D1: what happens once a `save` has failed.

D1 says that a run never continues past a checkpoint the host could not keep. Up to 3.0.1 this did
not hold everywhere: in a `mapSubgraph`, the refusal became the error of one item, and a runtime
used for several calls still remembered the refused checkpoint. From now on:

1. The refusal ends the call at once, with `CheckpointSaveFailed`. In a `mapSubgraph`, it does so
   even while an earlier item still waits. The items in flight are dropped, as under
   [protected persistence](./0061-protected-persistence.md), and no step starts afterwards.
2. The runtime forgets the run: its checkpoints, the count of its steps and the inputs queued by
   `send`. With it go its subgraph runs, and each run that entered one of them on this runtime,
   such as a fork. Resuming any of them ends with `NoCheckpoint`. An input sent to a subgraph run
   that the run had not reached yet stays queued, because nothing ties the two together so far.
3. The host goes on from what it kept. It saves the last checkpoint it kept of the run into the
   runtime (`runtime.checkpointer().save(..)`) and resumes the run. The rest is what a new runtime
   would do: same steps, same effect keys, same events, same checkpoints. Only the number that ends
   a checkpoint id differs.

Points 2 and 3 concern a host that drives `GraphRuntime` in Rust. The other entry points build a
runtime per call, so their hosts already go on from what they kept. A host that refuses no
checkpoint sees no change.

Limits:

- Queue again the inputs sent since that checkpoint, and make again the changes made with
  `update_state`. A host that sends inputs to subgraph runs resumes on a new runtime instead: an
  input that stayed (point 2) would be queued twice.
- While that checkpoint still waits for what the refused call brought, make the same call again
  (`resume_with_signal`, `resume_for_changes`), not a plain `resume`.
- `resume` behaves as on a new runtime.
- A step that another item was running may still finish at the host, and so may a `save` that had
  started. The resume runs that step again under the same effect key, as after a crash. The tool
  call of an agent has no such key.
- A call that the host drops is not a refusal. Resume its run on a new runtime.
- Make one call at a time on a run and its forks.
- A host added after a first call starts by taking the run's last checkpoint from the runtime
  (`runtime.checkpointer().load(..)`), since a refusal forgets that one too.

## Context

The runtime checkpoints after every node completion and state mutation:
`GraphRuntime::persist_checkpoint` writes a `Checkpoint` before the next node runs. On the catalog
entry points — `runCatalogGraph` / `resumeCatalogGraph` (TypeScript), `run_catalog_graph` /
`resume_catalog_graph` (Python), and their C-API twins — the bridge builds a fresh runtime per call,
whose checkpointer is an `InMemoryCheckpointer`. Every node is checkpointed, but into memory that is
dropped when the call returns. The host only sees the call's outcome.

So a host that runs the engine for hours cannot keep a run durable between two calls. A host
process that dies at node 7 of 9 has nothing past the call's start. The legacy TypeScript
`GraphRuntime` takes a `Checkpointer` and writes every node. The native path, used by every product
run, does not.

Three more gaps follow from the same cause:

- The host cannot resume a run that was **running** when its process died. The checkpoint it would
  resume from never left the engine's memory.
- A `RunEvent` does not name the checkpoint its transition wrote, so a host cannot link its trace
  to the exact checkpoint.
- After a resume, the node in flight runs again. A host node already gets an effect key (ADR 0045
  D1) to act at most once. A host tool gets none.

## Decision

### D1 — The catalog entry points take a checkpointer, and the runtime awaits it

- The TypeScript options `RunCatalogGraphOptions` and `ResumeCatalogGraphOptions` gain
  `checkpointer?: Checkpointer`, the port the package already exports. Python gains
  `checkpointer=`, and the C-API gains `on_checkpoint` in a new callbacks version
  (`AiluCallbacksV3`).
- At every `persist_checkpoint` — node completion, state mutation, suspension, cancellation — the
  runtime hands the checkpoint to the host's `save` **and awaits it** before the next node runs.
  The seam is the same kind as `on_node`: an async callback the Rust side awaits (napi
  `ThreadsafeFunction::call_async`, a Python awaitable, a C completion callback).
- A `save` that fails stops the run with a typed error, `CheckpointSaveFailed`, carrying the
  checkpoint id. A run never continues past a checkpoint the host could not keep (Revision 1).
  Retries are the host's: it knows its store.
- Without a checkpointer, behaviour is unchanged: the in-memory checkpointer, the outcome only.

### D2 — Each lifecycle event names its checkpoint

`RunEvent` gains an additive `checkpointId`: the checkpoint written by the transition the event
reports. An event that writes none (a token delta) carries none.

### D3 — A running checkpoint resumes by re-running its node

`resumeCatalogGraph` accepts a state whose status is `running`, as left by a process that died
mid-run, and re-runs its current node. `resume_with_ctx` already does this for a node that is not
a gate. This ADR makes it a contract with one test per language: a run checkpointed after node 6,
resumed, runs node 7 again and then the rest.

### D4 — A host tool gets an effect key, like a host node

Each host-tool call carries `effectKey`: sha256 of `(runId, nodeId, state version at the node's
entry, tool name, canonical JSON of the call's arguments)`. A call repeated after a resume gets the
same key, so a tool that acts outside the engine can refuse the duplicate. A call with other
arguments gets another key, because it is another effect. The engine cannot make an effect
idempotent; it gives the host the key that makes it possible.

### D5 — One change, three languages, one release

D1–D4 ship together in Rust, TypeScript and Python (and the C-API) in **2.6.0**, after the 2.5.0
tag. The parity rule of ADR 0045 applies: no capability in one SDK only.

## Consequences

- A host can make every native run durable at every node. The product wires its Postgres
  checkpointer (product ADR 0115 D3), resumes a redelivered run from its last checkpoint (Revision 1
  D5), and fences the writes with its own lease (D6).
- One awaited host call per checkpoint: the node latency grows by the host's write time, often
  milliseconds next to a model call of seconds. The product measures it before making it its
  default (ADR 0115 D4).
- The public API grows additively. Existing callers that pass no checkpointer see no change.
- Replay is untouched: it reads the journal, not checkpoints.

## Not decided here

- Durability tiers (for example asynchronous saves for runs without side effects). The product's
  ADR 0115 asks the owner; if tiers come, they arrive as an option of D1, not as a new seam.
- How long a host keeps node checkpoints. That is the host's retention (product ADR 0115 D4).
