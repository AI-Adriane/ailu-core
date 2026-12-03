# ADR 0061 — Protected persistence for native catalog runs

**Status** — Accepted
**Date** — 2026-12-03

## Context

A native catalog run can wait for the host to save its checkpoint before Rust schedules the next
node. The save callback receives a checkpoint and returns no state. Lifecycle events travel
through a separate callback. When a catalog run suspends for approval, the TypeScript SDK asks
the Rust planner which requests to file, files them individually, and adds their IDs to the state
it returns. A host may therefore expose a suspended checkpoint before it can expose the gates
that allow it to resume. A successful save also cannot tell the engine whether another writer won
a cancellation or whether the lease or checkpoint changed while a write waited.
[ADR 0049](./0049-the-host-keeps-each-checkpoint.md)

## Decision

Add an opt-in persistence option to the TypeScript native catalog start and resume entry points.
Rust waits for one atomic host decision at each selected checkpoint boundary. The acknowledged
checkpoint controls what the engine runs, returns and reports to observers.

### Public TypeScript contract

~~~ts
export interface RunFence {
  readonly rootRunId: RunId;
  readonly epoch: number;
}

export interface TransitionCursor {
  readonly rootControlRevision: string;
  readonly targetRevision: string | null;
}

export interface NativeTransition {
  readonly fence: RunFence;
  readonly targetRunId: RunId;
  readonly expectedRevision: TransitionCursor;
  readonly transitionId: string;
  readonly checkpoint: Checkpoint;
  readonly events: readonly RunEvent[];
  readonly gates: readonly {
    readonly id: ApprovalId;
    readonly request: RequestApprovalParams;
  }[];
}

export type TransitionResult =
  | {
      readonly kind: "committed" | "alreadyCommitted";
      readonly cursor: TransitionCursor;
      readonly checkpoint: Checkpoint;
    }
  | {
      readonly kind: "superseded";
      readonly reason: "epoch" | "deadline" | "revision" | "status";
    };

export interface FencedCheckpointer {
  commitTransition(change: NativeTransition): Promise<TransitionResult>;
}

export interface NativePersistence {
  readonly fence: RunFence;
  readonly rootCursor: TransitionCursor;
  readonly childCursors: Readonly<Record<string, TransitionCursor>>;
  readonly checkpoints: "perNode" | "entryAndOutcome";
  readonly store: FencedCheckpointer;
}
~~~

Export the types from the SDK entry point. Make the persistence and legacy checkpointer options
mutually exclusive in the types and at runtime. Match the root ID in the fence to the explicit
start ID, when supplied, or to the resumed state's run ID. Require a nonnegative safe integer
epoch. If no start ID is supplied, use the fence root ID. Protected runs are always governed.
The protected resume options require a read-only approvalEngine of type
Pick<ApprovalEngine, "getById">. A missing or invalid reader fails closed before any callback.
The legacy option still accepts the full ApprovalEngine. Reject an invalid option combination or an incapable native addon before any node, tool,
approval, event or persistence callback. An older native function accepting an extra argument
cannot advertise support. Existing unprotected paths retain their checkpoint, event and approval
behavior. Protected execution requires the new native path and the protected store.

### Authority and checkpoint boundaries

| Value | Meaning at the write boundary |
| --- | --- |
| Epoch | Identifies the root's lease generation. Takeover changes it. Renewal can extend the deadline within the same epoch. |
| Root control revision | Identifies the root control decision on which the proposal depends. Any command that invalidates the run's current authority changes this revision. Routine renewal preserves it. |
| Target revision | Identifies the exact root or child checkpoint being advanced. Null asserts that no target checkpoint exists. Each accepted target write produces a fresh immutable revision, including an edit retaining the same checkpoint ID. |
| Transition ID | Identifies one immutable proposal across attempts. It is independent of checkpoint ID, graph-state version and lease epoch. |

The host supplies resume state and its cursor from the same authorized read. Capture the input
before asynchronous approval reads. Never combine previously read state with a refreshed cursor
during a race. Start and resume commit the entry before any node runs. A protected resume stages
its resume event for that boundary and publishes it only after the commit is accepted.

In perNode mode, each runtime checkpoint has an awaited host commit. Child runs share the root's
fence and have independent target revisions. Advancing one child leaves its siblings valid. A root
control change invalidates every outstanding child proposal. The host checks real target membership
in the root's storage scope. A child ID prefix cannot prove membership. The host supplies
childCursors keyed by exact child run ID for all existing descendants, including map items,
from the same read as the root cursor. Every child cursor supplied with a root must carry that
root control revision. If the root state contains a resumable child snapshot, restore it. If
the root has no child snapshot and would normally start the child again, the existing target
revision authorizes replacing the prior checkpoint at that explicit entry boundary. A
checkpoint without a matching cursor cannot authorize such a replacement. This is the existing
redrive interval from a root checkpoint. Hosts must make side effects safe to repeat across it.
The rule also applies on a cyclic visit to the same run ID and after a checkpoint mode change.

In entryAndOutcome mode the protected store receives only the root entry and root outcome.
Intermediate checkpoints, including child checkpoints, remain in memory. Information needed to
resume suspended children is part of the root checkpoint and the existing approval plan. The
root receives the durable lifecycle events collected through the selected boundaries. Work since
the entry can rerun after process loss. External effects need their own idempotency discipline.

The host checks epoch, both revisions and allowed status in the same operation as the write.
Where leases expire, it checks the deadline with authoritative store time after waiting for any
lock. All writes that can edit, cancel, release or replace protected state must observe the same
revision discipline. An old suspended checkpoint gains its first immutable cursor under the
host's lock. A host must route protected executions away from older workers that cannot check it.

### Commit the complete suspension

Prepare the runtime's checkpoint and suspension event at the existing boundary, preserving their
logical clock order. Use the existing Rust planner to determine the requests, including their
order, exact subjects and any refusal. Assign stable IDs before the store call. Put those IDs in
the checkpoint's __approvalIds and the matching gate entries in the proposal. A new gate visit
gets new IDs. An unchanged approved wait follows the existing planner's rules. A refused plan
opens no gates. For a root waiting on a child, retain the exact child request subject and avoid
filing the same request at both boundaries. Only the root publishes the approval wait.
Checkpoint a per-node child's parked state as internal recovery data. Carry its deferred
suspension event into the root commit with the root event and the complete planner result,
in causal order. A standalone child checkpoint cannot surface as an externally actionable
approval wait. Generate transition IDs outside the replay clock and the checkpoint counter.
Assign gate IDs from the proposal identity and their position in the plan.

The store commits the checkpoint, status, gates, durable events and receipt together. A root
suspension becomes visible with every gate it references and its one run_suspended event. The
SDK performs no protected approval request or checkpoint patch after the commit. During resume,
use the existing approval verification with a read-only getById interface. A governed wait whose
decisions cannot be verified stays blocked.

### Outcomes and retries

- A committed result returns the checkpoint and cursor actually stored. For an ordinary commit
  the returned checkpoint must match the proposal. A valid cancellation replacement can only
  derive from a running checkpoint at the next node or a suspended checkpoint with no suspended
  descendant. The store preserves the run, graph, checkpoint identity, cursor position, state
  version, checkpoint time and all channel data except the losing approval IDs. It sets status
  to cancelled, keeps any preceding nonclosing events and replaces the proposed closing event
  with one run_cancelled for the checkpoint's current node. It takes the cancellation timestamp
  from the displaced closing event or, when there is none, the proposed checkpoint's createdAt.
  The runtime validates that exact replacement and derives the same observer event without
  another clock read. Completed and failed proposals already consumed their current node. A
  cancellation that wins against either one, or against a proposed suspension with a suspended
  descendant, must use a separate authorized host cancellation from a safe stored position and
  cause the losing proposal to return superseded. A cancelled checkpoint that already references
  valid approvals for a suspended descendant retains those references and still checks them on
  a later authorized resume.
- A superseded response reaches the caller as RunAuthorityLostError with its reason. It stops
  the attempt without scheduling a successor, writing a failed transition or releasing an old
  resume claim. Propagate loss of authority and store errors through parent and fan-out paths.
- The host's commitTransition implementation owns retry of an uncertain store acknowledgement.
  It resubmits the exact proposal, including its original fence, cursor, checkpoint, events and
  gates. The engine invokes the callback once per proposal. Reuse of the ID with different
  content produces a typed protocol error. An identical duplicate returns the stored receipt
  with alreadyCommitted. The engine treats any alreadyCommitted as a reconciliation result:
  it stops, emits no new observer lifecycle events and raises TransitionAlreadyCommittedError
  carrying the receipt. Continuing needs a new authorized read and entry. If the store still
  cannot establish the result, it rejects the callback. A storage I/O failure is distinct from
  authority loss and does not authorize a retry of the graph itself.
- A durable journal failure rolls back the entire transition. The host retries failed
  postcommit notifications from the durable record with the same event identities. Notification
  failure cannot rewrite a winning cancellation or manufacture another closing event. The SDK
  event callback is observational. Live token deltas may use the existing observation path.

### Replay and language bindings

Host time, lease values and revision cursors are absent from graph inputs. Waiting for the store
does not consume engine clock ticks. Preserve the existing logical order and count of clock
reads for the same execution. Read-only replay verification uses recorded facts, does not acquire
authority and makes no live persistence or approval writes. Executable replay, where used to
launch work, receives a distinct root and its own authority. It does not replace the source
checkpoint. [ADR 0038](./0038-replay-as-evidence.md)

Rust owns scheduling, checkpoint boundaries and approval planning. N-API awaits the protected
callback without blocking JavaScript. Keep the existing binding entry points and callback layouts
compatible. Qualify equivalent Python and C support or document each gap in the release changelog
with its reason and planned release before tagging. Avoid reusing legacy checkpoint callbacks to
advertise the new protocol. [Release guide](../../RELEASING.md)

## Acceptance tests

Use named barriers. Hold one participant, let the other act, then release the first. Observe
committed records, callback counts and successor invocations.

| Barriers | Required observations |
| --- | --- |
| start_suspension_heartbeat, resume_suspension_heartbeat | Hold the suspension commit during start and again during resume. Race the heartbeat on both sides of the commit. Only the complete suspension is visible. The checkpoint lists all gates, exactly one suspension event is durable, and the heartbeat cannot invalidate the committed result. |
| old_epoch_after_takeover, deadline_expires_in_lock_wait | Delay an old worker while a new epoch takes over, or let its deadline expire while waiting for the store lock. Reject the old proposal with the matching reason. It produces no durable writes and schedules no successor. |
| same_epoch_competing_edit, stale_resume_release_same_checkpoint_id | Two edits with the same expected revision have one winner. A stale resume return or release leaves that edit intact, even when both states have the same checkpoint ID. No granted tool or resumed event follows a refused entry. |
| cancel_at_suspension, late_notify_failure | If cancellation wins, return the committed cancelled checkpoint or report authority loss if a separate commit won. Only the winning cancellation adds a closing event. If suspension wins, its gates stay intact. A later manual cancellation survives a delayed failure of the older notification. |
| journal_failure, second_gate_rollback, lost_ack_exact_retry | Fail the journal append or the second insert before commit. No partial suspension or receipt is visible. Lose the response after commit, repeat the exact proposal, and recover the same checkpoint, IDs and event once. A changed proposal with that ID is rejected and an old receipt cannot restart work. |
| sibling_targets, root_control_change, legacy_and_invocation_isolation | Two siblings can advance under an unchanged root control revision. A control change defeats both stale writes. A target outside the authorized root scope is rejected. Protected and legacy executions retain their own callbacks and behavior. Exercise both checkpoint modes and incapable bindings. |
| historical_receipt_after_takeover | Return a historical receipt for a running checkpoint after takeover. The old invocation returns the typed receipt error and schedules no node, tool or observer event. |
| child_target_after_redrive | Lose the process after one child's checkpoint and before the parent records its snapshot. Resume the root with the actual child revision. Exercise the same existing-target entry when a cycle returns to a child and after a checkpoint mode change. Omit the cursor once and verify no overwrite. |
| protected_resume_missing_reader | Attempt a governed resume with no reader and with an unapproved gate. No commit, node, granted tool or resumed event follows either refusal. |
| safe_cancel_replacement | Attempt to substitute a cancelled outcome after the last node completed, or while the proposed root carries a suspended descendant. Reject the unsafe replacement and retain the prior valid position. Cover a genuine cancelled checkpoint that references a previously committed descendant gate. |
| elapsed_time_and_replay_roles | Advance a controlled host clock while the run is active and while it waits on approval. The host may enforce a limit on active time and records its cancellation decision once. Lease and store waits do not alter engine clock consumption. Verify read-only replay and that a live fork uses a new root. |

Rust and bridge tests establish scheduling, proposal and gate order, and typed results. Public
SDK tests use the real addon to prove awaited commits and outputs. A test store can establish
the engine's behavior at the boundary. An actual host store must independently demonstrate
atomic writes, deadline evaluation after locking, isolation, scope enforcement, receipt retention,
and notification recovery with independent writers and readers.
