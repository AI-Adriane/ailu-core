# ADR 0063 — A host node stops its run on an uncertain call

**Status** — Proposed
**Date** — 2026-12-22

- Extends [0045](./0045-host-nodes-in-rust-and-sdk-parity.md) (host nodes, their effect key and
  their replay journal) and [0009](./0009-durable-timers-and-external-signals.md) (`__suspend`).
- Relies on [0061](./0061-protected-persistence.md) (protected persistence) and
  [0044](./0044-cooperative-run-cancellation.md) (cancellation).

## Context

A host node sends a message to a third party, then its worker dies before it records the result.
The host resumes the run from its last checkpoint, so the node runs again with the same effect
key. Under that key the host finds a call that started and has no result. The message may have
left.

A host node has two answers today. An update says that the node is done. An error spends the
node's attempts, then fails the run. Neither fits: the run should stop there and wait for a person.

Rust code can already suspend a run without finishing the node, with `NodeOutput::interrupt`. Host
nodes have no access to it, and it leaves three gaps:

- the state version moves when the run suspends. The effect key comes from that version, so the
  resumed node gets another key;
- a parent whose child run suspends always gives the reason `human-gate`;
- the checkpoint does not say why the run waits.

## Decision

A host node can return a typed interruption. The run suspends with the reason
`recovery_needs_review`, the node is not done, and the checkpoint names the call. A resume enters
the node again with the same channels and the same effect key.

```mermaid
sequenceDiagram
    participant Host
    participant Engine
    participant Node as Host node
    participant API as Third party

    Host->>Engine: start
    Engine->>Host: checkpoint (version v), node_started
    Engine->>Node: channels, effect key K (from version v)
    Node->>Host: record under K that call 1 starts
    Node->>API: call 1
    Note over Host,API: The worker dies before the result is recorded.

    Host->>Engine: resume the last checkpoint
    Engine->>Host: run_resumed, checkpoint (version v), node_started
    Engine->>Node: same channels, same K
    Node-->>Engine: recoveryNeedsReview({ callNumber: 1 })
    Engine->>Host: checkpoint (version v, reason, call), run_suspended
    Note over Host: A person settles call 1. The host records the decision under K.

    Host->>Engine: resume that checkpoint
    Engine->>Host: run_resumed, checkpoint (version v, reason, call), node_started
    Engine->>Node: same channels, same K
    Node-->>Engine: the channel update
    Engine->>Host: node_completed, checkpoint (version v + 1)
```

### D1. A third answer, with a type of its own

```ts
return recoveryNeedsReview({ callNumber: 1 });
```

```python
return ailu.recovery_needs_review(call_number=1)
```

`callNumber` is the host's own number for the call within this execution of the node: a whole
number from 0 to 2^53 − 1. The only reason is `recovery_needs_review`. The engine refuses any
other reason, field or number, and the node then fails as on any other error, retry policy
included. An exception keeps its meaning.

The interruption crosses the native seam as an object, `{ interrupt: "<JSON>" }`, where an update
is text. In Rust it is `HostNodeReply::Interrupt`. The SDKs only recognise the instance that their
own function built. A model's answer or a request body that a node relays is therefore an update
like any other, whatever keys it holds. No update that a node returns and no initial data can write
`__suspend`: that channel belongs to the engine. An instance left inside an update fails the node, so
the interruption cannot get lost.

The TypeScript helper returns an opaque record that fits the existing handler types. Only a host
node can give this answer. An agent's tool cannot.

After validation, the bridge calls `NodeOutput::needs_review(call)`. It puts the reference in
`Interrupt.patch["__suspend"]`, a key the engine already discards from patches. The engine reads
it only there and only for `recovery_needs_review`. With the reason alone, an ordinary interrupt
still applies its patch and advances the state version.

### D2. The node is not done

The engine writes one checkpoint and emits one `run_suspended`. It applies nothing of what the
node returned, emits neither `node_completed` nor `node_failed`, follows no edge and spends no
retry. The channels stay as the node read them.

The state version does not move. The effect key is the SHA-256 of the run ID, the node ID and that
version, so every resume gives the node the same key, however many times it interrupts the run. A
cancellation that stops the resume before the node runs does not move the version either: the node
still has no result. Entering the node again for the same call is not a new step for
`recursionLimit`. The next pass of a loop has another version, and so another key.

### D3. The checkpoint names the call

```json
{
  "__suspend": {
    "reason": "recovery_needs_review",
    "calls": [
      {
        "runId": "run_1",
        "nodeId": "send",
        "occurrence": 4,
        "callNumber": 1,
        "effectKey": "8f2c…"
      }
    ]
  }
}
```

`occurrence` is the state version when the node was entered. Two passes of a loop differ by it, and
two calls of one execution differ by `callNumber`. `effectKey` is the key the node was given.

`readSuspendMeta` and `read_suspend_meta` return this object. `explainRun` and `explain_run` list
the calls and the next action.

Three optional fields hold what the node reads again, so that its channels are the same:

- `injected`: the input that the node had taken from its queue (`send`). The node reads it again, or
  reads nothing if it had read nothing. The rest of the queue is not in the checkpoint.
- `approvalIds`: the answered approvals that the node read in `__approvalIds`. A governed host
  clears that channel when the run stops on something else than those approvals.
- `previous`: what `__suspend` held before the stop. Only a graph that declares this channel can have
  a value there, and it is always `null`.

The checkpoint of the stop holds all of `__suspend`. So do the one at the entry of a resume and the
one of a cancellation before the node runs. Any process can go on from any of these three.
`readSuspendMeta` therefore gives the calls of a running or cancelled run too, while `explainRun`
lists them only for a suspended run. The tool approvals that a host passes to a resume
(`approvedTools`) are added to the channels, as at any other resume.

### D4. The same write as any other suspension

The suspension goes through `persist_boundary`. Under protected persistence it is one transition,
with the checkpoint and the event. The shape of `run_suspended` does not change: `reason` was
already a free string.

A governed host files no tool request for this stop. An agent that let the run go on without its
approval leaves the request in its output channel, but the run does not wait on it. The next
ordinary wait files that request, as before. The only gates filed are those that other items of a
`mapSubgraph` wait at (D7). There is one exception: if such an item also still lists a tool request
in an agent's output, the filing is refused as it is today, and no gate is filed
(ADR 0045, R6).

### D5. The host decides when to resume

The engine never resumes on its own, and it does not check that a person settled the call. The first
checkpoint of the resume still holds `__suspend`. The engine removes it when it enters the node, and
puts back what D3 set aside. The node reads the decision that the host recorded under the effect
key. It returns an update, throws, or interrupts the run again.

### D6. A replay stops at the same place

A recorded run journals the interruption with its reference. A replay serves it from the journal,
without calling the host: the same stop, the same channels, the same reference. Each resume records
a segment of its own, from the checkpoint it started from. The replay of a resume that started from
a human gate stops at that gate, as in 3.0.0, so it does not reach the stop.

The journal entry holds `needsReview` with the reference, and an `error`. This version reads the
first. An older engine only knows the second, so it replays a failed step and never a finished one.

### D7. Subgraphs

When a child run stops for this reason, every parent suspends with the same reason and carries the
child's `calls`, at any depth. The references keep the child's run ID. The parent's own version
moves, as it does whenever a child suspends.

In a `mapSubgraph`, one uncertain item names the reason of the parent, even when another item waits
at a gate. `calls` lists the calls that the items still wait on. The next resume enters all the
items that are not finished. A governed resume is refused while the approval of a gate is pending.
Without an approval engine, the resume also passes the gate, as it does today.

If an item is cancelled while another stops on an uncertain call, the cancellation wins (ADR 0044):
the parent ends `cancelled` and emits no `run_suspended`. Its own `__suspend` still names the
calls that its items wait on, so `readSuspendMeta` gives them for the cancelled run.

A child that waits on anything else still gives its parents the reason `human-gate`.

### D8. Parallel branches

A parallel branch cannot suspend a run, and this record does not change that. An interruption there
fails the run with the existing error, `… a parallel branch cannot suspend`. Make the call from a
node outside the fan-out, or from an item of a `mapSubgraph`.

## Older engines

Checked with the published 3.0.0 engine:

| 3.0.0 reads | What it does |
| --- | --- |
| a checkpoint that names a call to settle | It resumes the run and enters the node with the same effect key. It ignores the `injected` input and the `approvalIds` that the checkpoint set aside: the node reads the next input of its queue, if there is one. |
| a journal that holds an interruption | It replays the interruption as a failed attempt. The run fails, or takes the error edge of the node. If the node has attempts left, the next one finds no entry and the replay is refused (`node_input_mismatch`). In a `mapSubgraph`, the item ends in error and the parent goes on, so the replay can end with a completed run. |
| a journal recorded by the resume of such a stop | The replay starts from the checkpoint of the stop, and 3.0.0 leaves `__suspend` in the channels of that run. The node finds no entry at its first attempt and the replay is refused (`node_input_mismatch`). If the node is in a child run, it is served as recorded, and the refusal comes at the next host node of the top run, if there is one. |
| an interruption from a newer SDK | The node fails, because 3.0.0 expects text. |

This version reads the checkpoints and journals of 3.0.0 as before.

According to its source, 3.0.0 also refuses a governed resume of such a stop if an agent's output
still lists a tool request: it expects that request to have been filed (D4).

## Options considered

- **Add a field to `NodeOutput` or `Interrupt`.** Existing Rust struct literals would stop compiling.
  Widening the TypeScript return type would also make callers narrow the result of `execute`
  before reading an update.
- **A reserved key in the update**, like `__sleepUntil`. Data that a node relays could hold the key,
  and an older engine would apply the update and finish the node.
- **A typed exception.** An error crosses the seam as text, so the engine would have to find its
  meaning in a message. An exception would then no longer always mean a failed attempt.
- **Move the version as `NodeOutput::interrupt` does, and store the first key for the resume.** The
  key would come from two places, and an older engine would compute another one and send again.

## Limits

- The host must record a call under the effect key before it makes it. Otherwise the resumed
  node can miss that a call started.
- Each resume gives the node all its attempts again, even if some had failed before the stop. The
  checkpoint does not count attempts.
- In Rust, `GraphRuntime::update_state` advances the state version, so a host that injects the
  decision with it before `resume` gives the node another effect key. Record the decision under the
  effect key and call `resume` alone. The node also reads the same queued input again, now under that
  other key. The items of a `mapSubgraph` are resumed by position, as in 3.0.0: a host that uses it to
  shorten the list can lose the calls of the positions that are gone, whichever items it removed. If
  an item had already finished and its position is gone or holds another item, the node fails instead.
  With `update_state`, a host can also write `__suspend` itself. A run is stopped on a call when
  `__suspend` holds the reason `recovery_needs_review` and at least one call. The TypeScript and
  Python resumes do not use `update_state`.
- When a loop goes back to a subgraph node in another process, the child run starts over with the
  same run ID. The second pass then has the effect keys and the references of the first, so a host
  can take its call for one it already made. 3.0.0 does the same.
- Two items of a `mapSubgraph` that have the same channels share one key in the replay journal
  (ADR 0045). A replay serves that key in the order of the recorded answers, so it can give the
  stop, and its reference, to the other item.
- A replay only gives back the input that the checkpoint of a stop set aside (D3), not those that the
  host gave with `inbox` at the start of the run or with a resume. If a node read one of these, D6
  does not hold: the replay is refused (`node_input_mismatch`), as it is in 3.0.0.
- The inputs that no node has read yet live in memory only, as at any other wait of 3.0.0. A host
  that resumes in another process queues them again.
- A node stopped on a call reads its input again. Another execution that starts over can read the
  next input of its queue, as in 3.0.0: after a refused transition, including that of the first stop,
  or in a child run that starts over.
- This record does not change what happens when the host's store refuses a checkpoint
  (ADR 0049). The start or the resume fails with `CheckpointSaveFailed`, except in an item of a
  `mapSubgraph`: the item ends in `{ error }` and the run goes on. Under protected persistence, a
  refused transition always stops the run.
- When an item that had stopped on a call ends in `{ error }`, for this reason or another, the parent
  goes on, and its checkpoints can leave that call out. So can the checkpoint of a run that fails
  before the node runs again. The host finds the call in its own record.
- The callbacks of the C ABI return text only, so a host over the C ABI cannot give this answer yet.
