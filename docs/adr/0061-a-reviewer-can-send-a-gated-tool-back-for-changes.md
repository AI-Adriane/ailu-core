# ADR 0061: A reviewer can send a gated tool back for changes

- Status: Proposed. Public API change: maintainer review before release.
- Related: ADR 0045 (catalog approvals decided by the engine), ADR 0046 (each call is its own
  request), ADR 0051 (call keys and grants), ADR 0053 D4 (a rejected tool ends the run).

## Context

A gated tool call ends in one of two ways: a person approves it and the agent runs it on resume,
or a person rejects it and the run ends (ADR 0053 D4). Reviewers often want a third answer: "not
like this, do it again with this change". Today they can only reject, and the agent loses the
run and the reason.

Editing the call in place is not an option: the signed decision would no longer describe what
ran. The change has to go back to the agent, which proposes again, and the new proposal goes
through its own gate.

## Decision

### D1. A third outcome, `changes_requested`

`ApprovalStatus` gains `changes_requested` (Rust `ChangesRequested`, serialized
`"changes_requested"`). `ApprovalRequest` gains an optional `changeRequest` (the comment).
`ApprovalEngine` gains `request_changes(id, resolved_by, comment)` in Rust and an optional
`requestChanges(id, resolvedBy, comment)` in TypeScript (optional so existing engines keep
compiling; an engine without it offers no change requests). Python's `InMemoryApprovalEngine`
gains `request_changes`. The rules are the resolution rules: a pending request, a resolver who is
not the requester, and a comment of 1 to 2,000 characters, checked before the request is
resolved (the request stays pending otherwise). Nothing runs.

### D2. The attestation signs the comment's hash, never the comment

A `changes_requested` record's signed view carries `changeRequestSha256`, the sha256 (hex) of the
comment. The comment is never signed: a chain cannot be erased, and a comment written by a person
may have to be. Records of the other statuses do not carry the field and hash and verify as
before. Rust and TypeScript compute the same hash (shared test value).

### D3. The resume carries the comment; the agent gets it once

A governed resume accepts `changeRequests` (`[{ name, requestedBy, resolvedBy, comment }]`):

1. `resume_problems` accepts a tool request recorded as `changes_requested` only if the resume
   carries that comment from that resolver, and refuses a change request the store does not hold.
   A human gate sent back for changes is refused: it has no agent to send the comment to. A run
   that filed no request refuses every change request.
2. The bridge validates each change request like a grant (a resolver who is not the requester; a
   comment of 1 to 2,000 characters; a tool not granted in the same resume), then writes
   `[{ name, comment }]`, sorted by name, into `__changeRequests`. A resume without change requests
   removes the channel, so a comment reaches one proposal only.
3. `__changeRequests` is engine-owned, like `__approvedTools`: a run's input, a node's update and
   graph defaults cannot write it.
4. In the ReAct loop, the first call of a gated tool named in `__changeRequests` returns
   `tool_error:changes_requested:<comment>` as its observation instead of opening a gate or
   running. The trace records `observation:changes_requested:<tool>`, never the comment. The next
   call of that tool in the same execution is gated as usual, so the agent's new proposal becomes
   a new request (ADR 0046). The seed message's state never shows `__changeRequests`: the comment
   reaches the model only as that observation. The model may repeat it in its own reasoning or
   answer, which the engine does not filter.

### D4. Invariants

The resume restores the latest checkpoint; the agent node runs again as on any resume, with the
comment in an engine-owned channel of the checkpointed state. Nothing new is executed on the
comment itself; the tool runs only after a later approval of a new proposal. Events, checkpoints
and suspension are unchanged: the new proposal suspends the run with `run_suspended` like any gate.

## Consequences

- Rust: `ailu-approval-engine` (status, field, method, error, attestation), `ailu-graph-runtime`
  (`CHANGE_REQUESTS_CHANNEL`, engine-owned), `ailu-agents-core` (observation), `ailu-runtime-bridge`
  (spec, validation, `resume_problems`).
- TypeScript: `@ailu-ai/approval-engine` and `@ailu-ai/graph-sdk` (`changeRequests` on
  `resumeCatalogGraph`, `ChangeRequestWire`). Python: `resume_catalog_graph(change_requests=…)`.
- The Rust `ApprovalEngine` trait gains a required method: an implementation outside this
  repository must add it. The TypeScript interface method is optional.
- Limit: if the agent does not call the tool again, it never sees the comment; the run ends
  without the action, which is the safe outcome.
