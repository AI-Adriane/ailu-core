---
title: "Long-running runs"
description: "Resume a run in another process, wait for a date or an external event, and cancel a run cleanly."
---

# Long-running runs

A run can stop for a person, a date or an external event, and continue later. This page shows
where the state lives while it waits, and how to pick it up again.

## Two ways to run a graph

| | `app.run()` | `runCatalogGraph(app.definition)` |
| --- | --- | --- |
| State between steps | In the `CompiledGraph`, in memory | Returned to you as plain JSON |
| Resume | `app.resume(runId)`, same instance, same process | `resumeCatalogGraph(definition, state)`, anywhere |
| Nodes that run | All | Agents, components, human gates, subgraphs, `mapAgents`, and the plain nodes you bind with `nodes`. Your own `.node()` functions and conditional-edge functions do not run. |
| Also | Streaming, timers and signals | Cancellation, a store for every checkpoint, record and replay |

Use `app.run()` while a run finishes within one process. Use the catalog runner when a run must
survive a restart or move between machines.

## Resume in another process

`runCatalogGraph` returns the state when the run stops. Store it anywhere that holds JSON, and
hand it to `resumeCatalogGraph` later:

```ts file=packages/graph-sdk/examples/docs/long-running-persist.ts region=example
```

To resume a tool approval this way, pass the approved tools in the resume options:
`resumeCatalogGraph(definition, state, { approvedTools: [{ name: "refund", requestedBy: "assistant", resolvedBy: "alice@example.com" }], tools, approvalEngine })`.
Pass your tool handlers again (`tools`) on every call: they are code, not state. With
`approvalEngine`, the resume first checks that the engine approved what the run waits on (see
[Governance](./governance.md#sign-approval-decisions)).

## Keep each checkpoint

`runCatalogGraph` returns the state when the run stops. To keep a run durable **while** it runs, so
that a process that dies at step 7 resumes from step 7 rather than from the start, pass a
`checkpointer`. The engine hands it every checkpoint the run writes (after each step, and when the
run suspends, is cancelled or fails) and waits for `save` before it goes on:

```ts
const checkpointer = {
  // Keep it where you keep runs: `{ id, runId, graphState, createdAt }`.
  save: async (checkpoint: Checkpoint) => {
    await db.checkpoints.insert(checkpoint);
  }
};

const outcome = await runCatalogGraph(definition, { initialData, nodes, checkpointer });
```

To pick a run up after a crash, load its latest checkpoint and pass its `graphState` to
`resumeCatalogGraph`, with the same `checkpointer`. Without a `checkpointer`, nothing changes:
checkpoints stay in the engine's memory until the call returns.

### When a save fails

A `save` that throws stops the run at once, in an item of a `mapSubgraph` too: the call rejects,
and no step runs past a checkpoint you could not keep. Pick the run up from the last checkpoint you
kept, as after a crash.

A step that another item was running may still finish on your side, and so may a `save` that had
started. The resume runs that step again with the same `effectKey`. The tool call of an agent has
no such key.

If you drive the engine from Rust, your runtime outlives the call. After a failed save it forgets
the run, its subgraph runs and each run that shares one of them, such as a fork: `resume` ends with
`NoCheckpoint`. Give it the last checkpoint you kept of the run, with
`runtime.checkpointer().save(checkpoint)`, or build a new runtime. Then resume:

- Queue again the inputs sent since that checkpoint, and make again the changes made with
  `update_state`. If you send inputs to subgraph runs, build a new runtime: the old one may still
  hold those of a subgraph run that had not started.
- While that checkpoint still waits for what the refused call brought (`resume_with_signal`,
  `resume_for_changes`), make the same call again. A plain `resume` goes past the wait without it.
- `resume` answers every gate that the checkpoint holds, those of the subgraph runs included.
- A call that you drop is not a refused checkpoint: resume its run on a new runtime.
- Make one call at a time on a run and its forks.

## Run your code as a step

A plain action node of a saved graph can run your code: bind it by id with `nodes`. A common
case is a step that acts after a person approves, such as sending a message:

```ts file=packages/graph-sdk/examples/docs/catalog-host-node.ts region=example
```

Your function receives the node's channels and returns the update. It also receives an
`effectKey`: the same value when this step runs again from the same checkpoint, for instance when
your worker retries the run, and a new value for the next run or the next pass in a loop. Perform
an external effect at most once per key.

With `AILU_LLM_RECORD=1`, the engine records what each bound step returned. A replay uses that
record and never calls the step again, so replaying a run never sends the message twice (see
[Governance](./governance.md#replay-a-run)).

## Wait for an external event

A node can suspend the run until your system delivers a named signal: a payment webhook, a
message from another service, a manual action.

```ts file=packages/graph-sdk/examples/docs/durable-signal.ts region=example
```

`waitForSignal(name, { wakeAt })` also wakes the run at `wakeAt` if the signal never comes.

## Wait until a date

`sleepUntil(date)` suspends the run and records when to wake it. Ailu does not keep a clock
running: your scheduler (a cron job, a delayed queue message) calls `resume` at that time.

```ts file=packages/graph-sdk/examples/docs/durable-timer.ts region=example
```

`readSuspendMeta(state)` tells you why a run is suspended: `human-gate`, `interrupt` (a tool
approval), `timer` or `signal`, with `wakeAt` or `awaitingSignal`.

## Cancel a run

Pass an `AbortSignal` to the catalog runner. Aborting it stops the run at the next step: the
node in flight finishes, its checkpoint is saved, and the run ends with status `"cancelled"`.
A cancelled run can still be resumed or replayed. Here the user's Stop is played by
[your step](#run-your-code-as-a-step):

```ts file=packages/graph-sdk/examples/docs/durable-cancel.ts region=example
```

The engine reads the signal between two steps and does not wait for `onEvent` handlers: an abort
made in one can be read a step later than the event that prompted it, or not at all if the run
has finished by then.

## Next

- A complete example: [Resume across processes](../examples/resume-across-processes.md).
- Record a run to replay it later: [Governance](./governance.md#replay-a-run).
