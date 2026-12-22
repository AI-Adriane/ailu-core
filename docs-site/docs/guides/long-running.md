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
`resumeCatalogGraph`, with the same `checkpointer`. A `save` that throws stops the run: the call
rejects, and no step runs past a checkpoint you could not keep. Without a `checkpointer`, nothing
changes: checkpoints stay in the engine's memory until the call returns.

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

## Stop on a call you are not sure of

Your worker can die after a step has sent a message and before it has noted the answer. When you
resume the run, the step runs again with the same `effectKey` and finds a call that started under
that key, with no result. It cannot know whether the message left. Return `recoveryNeedsReview` and
let a person decide:

```ts
const send: HostNodeBinding["execute"] = async ({ channels, effectKey }) => {
  const known = await db.sends.find(effectKey);
  if (known?.receipt !== undefined) return { receipt: known.receipt };
  // Started, never finished: the message may have left.
  if (known !== undefined) return recoveryNeedsReview({ callNumber: 1 });

  await db.sends.insert({ effectKey });
  const receipt = await postMessage(channels.message);
  await db.sends.update(effectKey, { receipt });
  return { receipt };
};
```

The run suspends with the reason `recovery_needs_review`, and the step is not done: no update
applies, no edge is followed, no retry is spent. `readSuspendMeta(state).calls` lists the calls to
settle, each with its `runId`, `nodeId`, `occurrence`, `callNumber` and `effectKey`. You choose
`callNumber`, a whole number, to tell the calls of one step apart. `occurrence` tells apart the
passes of a loop.

The engine never resumes such a run by itself. Once a person has checked, write the receipt under
the `effectKey`, or delete the entry if the message never left. Then resume the run: the step runs
again with the same channels and the same `effectKey`, and finds what you recorded. The state of a
run that was resumed or cancelled still lists the call until the step has a result.

If you drive the engine from Rust, do not pass the decision through `update_state` before `resume`:
it advances the state version, so the step gets another effect key. The TypeScript and Python
resumes do not use it.

If the step runs in a subgraph, every parent run suspends for the same reason and lists the same
calls. A step in a parallel branch (`fanOut`) cannot suspend a run: returning
`recoveryNeedsReview` there fails the run.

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
approval), `timer` or `signal`, with `wakeAt` or `awaitingSignal`, or `recovery_needs_review` with
[`calls`](#stop-on-a-call-you-are-not-sure-of).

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
