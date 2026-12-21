import { describe, expect, it } from "vitest";
import { InMemoryCallbackManager } from "../../callbacks/src/index.js";
import { InMemoryStore } from "../../memory-store/src/in-memory-store.js";

import type { Agent } from "./interfaces.js";
import { SelfCorrectionWrapper } from "./self-correction.js";
import type { AgentResult, Blocker } from "./types.js";

type Scripted = { confidence: number; blockers?: Blocker[] };

/** An agent that replays scripted verdicts and records the input of every run. */
const scriptedAgent = (verdicts: Scripted[]) => {
  const inputs: unknown[] = [];
  const agent: Agent<Record<string, unknown>> = {
    id: "inner" as never,
    name: "inner",
    description: "inner agent",
    run: async (input) => {
      const verdict = verdicts[Math.min(inputs.length, verdicts.length - 1)] as Scripted;
      inputs.push(input);
      const result: AgentResult = {
        artifacts: [],
        blockers: verdict.blockers ?? [],
        approvalRequests: [],
        confidence: verdict.confidence,
        reasoning: `run-${inputs.length}`,
        requiresHumanReview: false
      };
      return result;
    }
  };
  return { agent, inputs };
};

const context = () => {
  const memory = new InMemoryStore();
  return { memory, workingMemory: { shortTerm: [], longTerm: memory } };
};

const state = { runId: "run-1", currentNodeId: "node-1", channels: {} } as never;
const blocker: Blocker = { code: "B1", message: "missing source" };

describe("SelfCorrectionWrapper", () => {
  it("keeps the wrapped identity and marks the name", () => {
    const { agent } = scriptedAgent([{ confidence: 1 }]);
    const wrapper = new SelfCorrectionWrapper(agent);

    expect(wrapper.id).toBe("inner");
    expect(wrapper.name).toBe("inner:self-corrected");
    expect(wrapper.description).toBe("inner agent");
  });

  it("returns a confident, blocker-free result after a single run", async () => {
    const { agent, inputs } = scriptedAgent([{ confidence: 0.7 }]);

    const result = await new SelfCorrectionWrapper(agent).run({ q: 1 }, state, context());

    expect(inputs).toEqual([{ q: 1 }]);
    expect(result.reasoning).toBe("run-1");
  });

  it("corrects below the default 0.7 confidence bar, and only strictly below it", async () => {
    const atBar = scriptedAgent([{ confidence: 0.7 }]);
    await new SelfCorrectionWrapper(atBar.agent).run({}, state, context());
    expect(atBar.inputs).toHaveLength(1);

    const below = scriptedAgent([{ confidence: 0.69 }, { confidence: 0.9 }]);
    const result = await new SelfCorrectionWrapper(below.agent).run({}, state, context());
    expect(below.inputs).toHaveLength(2);
    expect(result.reasoning).toBe("run-2");
  });

  it("honours a custom confidence bar", async () => {
    const { agent, inputs } = scriptedAgent([{ confidence: 0.8 }, { confidence: 0.95 }]);

    await new SelfCorrectionWrapper(agent, { minConfidence: 0.9 }).run({}, state, context());

    expect(inputs).toHaveLength(2);
  });

  it("corrects on a single blocker even when the confidence is high", async () => {
    const { agent, inputs } = scriptedAgent([
      { confidence: 1, blockers: [blocker] },
      { confidence: 1 }
    ]);

    await new SelfCorrectionWrapper(agent).run({}, state, context());

    expect(inputs).toHaveLength(2);
  });

  it("retries at most twice by default, then returns the last result", async () => {
    const { agent, inputs } = scriptedAgent([{ confidence: 0.1 }]);

    const result = await new SelfCorrectionWrapper(agent).run({}, state, context());

    expect(inputs).toHaveLength(3);
    expect(result.reasoning).toBe("run-3");
  });

  it("honours a custom retry limit, including none", async () => {
    const one = scriptedAgent([{ confidence: 0.1 }]);
    await new SelfCorrectionWrapper(one.agent, { maxCorrections: 1 }).run({}, state, context());
    expect(one.inputs).toHaveLength(2);

    const none = scriptedAgent([{ confidence: 0.1 }]);
    const result = await new SelfCorrectionWrapper(none.agent, { maxCorrections: 0 }).run(
      {},
      state,
      context()
    );
    expect(none.inputs).toHaveLength(1);
    expect(result.reasoning).toBe("run-1");
  });

  it("feeds the previous verdict back next to the original input, each time from the latest result", async () => {
    const { agent, inputs } = scriptedAgent([
      { confidence: 0.2, blockers: [blocker] },
      { confidence: 0.4 },
      { confidence: 0.9 }
    ]);

    await new SelfCorrectionWrapper(agent).run({ q: "x" }, state, context());

    expect(inputs).toEqual([
      { q: "x" },
      { q: "x", feedback: { confidence: 0.2, blockers: [blocker] } },
      { q: "x", feedback: { confidence: 0.4, blockers: [] } }
    ]);
  });

  it("announces each correction as an onAgentAction event, numbered from 1", async () => {
    const events: Array<Record<string, unknown>> = [];
    const callbacks = new InMemoryCallbackManager([
      { onAgentAction: (event) => void events.push({ ...event }) }
    ]);
    const { agent } = scriptedAgent([
      { confidence: 0.2, blockers: [blocker] },
      { confidence: 0.4 },
      { confidence: 0.9 }
    ]);

    await new SelfCorrectionWrapper(agent).run({}, state, { ...context(), callbacks });

    expect(events).toHaveLength(2);
    expect(events[0]).toMatchObject({
      type: "onAgentAction",
      runId: "run-1",
      nodeId: "node-1",
      action: "self-correction",
      payload: { iteration: 1, confidence: 0.2, blockers: [blocker] }
    });
    expect(events[1]).toMatchObject({
      action: "self-correction",
      payload: { iteration: 2, confidence: 0.4, blockers: [] }
    });
  });
});
