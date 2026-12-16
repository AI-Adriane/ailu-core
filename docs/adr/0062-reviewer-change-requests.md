# ADR 0062: Request changes at an approval gate

Proposed for maintainer review.

## Context

A reviewer can approve a proposal or reject it and end the run. A small correction should
leave the original decision intact and put a revised proposal through its own approval.

## Decision

### D1. A third outcome, `changes_requested`

The approval engine resolves a pending request through `requestChanges(id, resolvedBy, comment)`
in TypeScript or `request_changes` in Rust and Python. A different principal must supply a
nonblank comment of at most 500 characters. Only a human gate with an eligible producer can
accept a change request. Invalid requests leave the approval pending. The decision grants no
permission to act.

### D2. Attestations

Only a `changes_requested` decision includes `changeRequestSha256`, the hexadecimal SHA-256
digest of the UTF-8 comment. The signed record can still be verified after the host erases
the comment. Earlier decisions retain their original signed representation.

### D3. Human gates

A top-level catalog gate can name the node that drafts its proposal.

```json
{ "id": "review", "type": "human-gate", "label": "Review", "producer": "draft" }
```

The graph author must keep the producer free of side effects. Put the action after the gate.
The producer must be an action or agent in the same graph. Its only outgoing edge must be a
default edge to the gate. It cannot start a fan-out or be a parallel target. Graph validation
reports `INVALID_REVISION_PRODUCER` if a declared producer fails any of these checks.

Parent graph validation cannot check a subgraph gate whose producer is known only at runtime.
The catalog runtime files every descendant gate's approval without a producer. A reviewer can
approve or reject it. A call to `requestChanges` fails and leaves the approval pending.

On governed resume, Rust checks the stored decision against the suspended gate and its producer.
It emits `approval_changes_requested` with the run, gate, producer and approval IDs, timestamp
and zero-based `changeRound`. The event omits the comment. The resume checkpoint contains the
comment in the reserved `humanFeedback` channel before the producer executes. Treat feedback as
untrusted input. The producer consumes the feedback and replaces the values of all channels it
writes, including append and merge channels. Use dedicated channels for the proposal to avoid
overwriting shared history. The earlier checkpoint still holds the original proposal.

If an agent pauses for tool approval while revising a proposal, the suspended state returned
to the host is a checkpoint that still contains `humanFeedback`. The host must not treat the
comment as output. Lifecycle events, including `run_suspended`, omit it. When the producer
completes, the runtime removes `humanFeedback` from the current state before the gate runs again.

The gate suspends again with `run_suspended`. Its new request carries `supersedesApprovalId`
and increments `changeRound`. At round three the reviewer can approve or reject. Successor IDs
are opaque and must differ from the parent ID. Storage adapters must persist the parent and
round and return the same successor on retry, even after resolution. Rust checks the stored
lineage against the checkpoint. For initial approvals, an omitted or null round means zero.
Successors must include the round. Durable hosts should commit the gate, checkpoint and
events together under the run fence from ADR 0061.

## Consequences

Existing approval adapters can continue to approve and reject. In TypeScript, use
`requestChanges(engine, id, resolvedBy, comment)` from `@ailu-ai/graph-sdk`. If the adapter
omits the optional method, the helper throws `ApprovalChangesUnsupportedError`. The Rust trait
defaults to `ApprovalError::ChangesUnsupported`. Either refusal leaves the gate pending.

TypeScript and Python catalog callers use their existing approval store on resume. It provides
the decision and feedback for the human gate. Tool approvals still require approval or rejection.
