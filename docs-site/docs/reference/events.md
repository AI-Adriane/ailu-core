---
title: "Events"
description: "The run lifecycle events and the stream events, with their fields."
---

# Events

## Run events

Subscribe with `app.onEvent(handler)`, or `onEvent` in the catalog runner's options. Every event
has `type`, `runId` and `timestamp`.

| `type` | Extra fields | When |
| --- | --- | --- |
| `node_started` | `nodeId` | A node starts. |
| `node_completed` | `nodeId`, `output` | A node finishes; `output` is the update it returned. |
| `node_failed` | `nodeId`, `error`, `attempt`, `category` | A node threw. With a `retryPolicy`, once per attempt. |
| `node_error_routed` | `nodeId`, `toNodeId`, `errorEdgeId`, `error`, `category` | Retries are spent and the run follows an error edge. |
| `run_suspended` | `nodeId`, `reason` | The run stopped: `human-gate`, `interrupt` (tool approval), `timer`, `signal` or `recovery_needs_review` (a call to settle). |
| `approval_changes_requested` | `approvalId`, `nodeId`, `producer`, `changeRound` | A reviewer returned the proposal to its producer. The round starts at zero. The event omits the comment. |
| `run_resumed` | `nodeId` | A suspended run continues. |
| `run_completed` | `finalState` | The run finished. |
| `run_failed` | `error` | The run failed. |
| `run_cancelled` | `nodeId` | The run was cancelled before `nodeId`. |
| `token_delta` | `nodeId`, `messageId`, `delta`, `parentRunId`, `spawnId` | A model token, when token streaming is on. `parentRunId` and `spawnId` are set only for a `mapAgents` sub-agent. Not saved in checkpoints. |
| `spawn_started` | `nodeId`, `spawnId`, `itemIndex`, `item` | A `mapAgents` sub-agent starts on one item of its list. Not saved in checkpoints. |
| `spawn_completed` | `nodeId`, `spawnId`, `itemIndex`, `output`, `usage` | That sub-agent finished: `output` is its result, `usage` its tokens. Not saved in checkpoints. |
| `spawn_failed` | `nodeId`, `spawnId`, `itemIndex`, `error` | That sub-agent's model call failed; the node goes on. Not saved in checkpoints. |
| `spawn_suspended` | `nodeId`, `spawnId`, `itemIndex`, `reason` | That sub-agent needs an approval and the node suspends. Not saved in checkpoints. |

`spawnId` is the item's index in the list, the same id as that sub-agent's `token_delta` events.
Each sub-agent sends `spawn_started` before its one closing event; sub-agents run at the same
time, so events of different sub-agents can come in any order. A `mapAgents` node whose list
channel holds something other than a list (a string, an object, a number) fails with
`node_failed`; an absent, `null` or empty list runs no sub-agent.

`category` classifies a failure, so an error branch can treat a transient error (a timeout) and a
permanent one differently.

Values of channels marked `noLog: true` are masked in every event.

## Stream events

`app.stream(input, mode)` yields one of these, depending on `mode`:

| Mode | `type` | Fields |
| --- | --- | --- |
| `"messages"` | `message_delta` | `delta` (text), `nodeId`, `messageId` |
| `"messages"` | `tool_call` | `toolId`, `input`, `nodeId`: a tool call the model made |
| `"updates"` | `state_update` | `nodeId`, `delta` (the channels the node changed) |
| `"values"` | `state_value` | `state` (the full state) |
| `"debug"` | `debug` | `nodeId`, `payload` (a run event) |

See [Streaming](../guides/streaming.md).
