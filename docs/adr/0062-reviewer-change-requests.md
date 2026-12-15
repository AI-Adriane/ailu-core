# ADR 0062: Request changes at an approval gate

Proposed for maintainer review.

## Context

A reviewer can approve a proposal or reject it and end the run. A small correction should
leave the original decision intact and put a revised proposal through its own approval.

## Decision

### D1. A third outcome, `changes_requested`

The approval engine resolves a pending request through `requestChanges(id, resolvedBy, comment)`
in TypeScript or `request_changes` in Rust and Python. A different principal must supply a
nonblank comment. Invalid requests stay pending. Human gates accept up to 500 characters and
tool requests up to 2,000. The decision grants no permission to act.

### D2. Attestations

Only a `changes_requested` decision includes `changeRequestSha256`, the hexadecimal SHA-256
digest of the UTF-8 comment. The signed record can still be verified after the host erases
the comment. Earlier decisions retain their original signed representation.

### D3. Gated tools

A governed resume accepts `changeRequests` (`[{ name, requestedBy, resolvedBy, comment }]`):

1. `resume_problems` accepts a tool request recorded as `changes_requested` only if the resume
   carries that comment from that resolver, and refuses a change request the store does not hold.
   A run that filed no request refuses every change request.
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

### D4. Human gates

A top-level catalog gate can name the node that drafts its proposal.

```json
{ "id": "review", "type": "human-gate", "label": "Review", "producer": "draft" }
```

The graph author must keep the producer free of side effects. Put the action after the gate.
The producer must be an action or agent with one direct default edge back to the gate.
The engine withholds this option for fan-out nodes, parallel branches and descendant gates.
This keeps a revision from repeating intervening work.

On governed resume, Rust checks the stored decision against the suspended gate and its producer.
It emits `approval_changes_requested` with the run, gate, producer and approval IDs, timestamp
and zero-based `changeRound`. The event omits the comment. The resume checkpoint contains the
comment in the reserved `humanFeedback` channel before the producer executes. Treat feedback as
untrusted input. The producer's update replaces the previous values and consumes the feedback.
The earlier checkpoint still holds the original proposal.

The gate suspends again with `run_suspended`. Its new request carries `supersedesApprovalId`
and increments `changeRound`. At round three the reviewer can approve or reject. Each successor
ID appends `:revision` to the previous ID. Storage adapters must enforce uniqueness and return
the same request after a retry, even if it has already been resolved. Durable hosts should
commit the gate, checkpoint and events together under the run fence from ADR 0061.

## Consequences

Rust and TypeScript implementations of the approval port must implement the new method.
TypeScript and Python catalog callers use their existing approval store on resume. For human
gates the store provides the decision and feedback. For tools the host also supplies the matching
`changeRequests`. A tool the agent never calls again never runs.
