import { describe, expect, it } from "vitest";
import { DefaultLLMGateway, MockLLMProviderAdapter } from "../../llm-gateway/src/index.js";
import type { LLMRequest } from "../../llm-gateway/src/index.js";

import { SupervisorAgent } from "./supervisor.js";

describe("SupervisorAgent", () => {
  it("chooses the expected agent", async () => {
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter(
      new MockLLMProviderAdapter({
        provider: "openai",
        response: {
          content: "AGENT:agent-b",
          usage: { promptTokens: 1, completionTokens: 1 },
          model: "mock",
          provider: "openai"
        }
      })
    );
    const supervisor = new SupervisorAgent({
      id: "supervisor" as never,
      name: "Supervisor",
      description: "Routes to sub-agents",
      llm: gateway,
      config: { agents: ["agent-a" as never, "agent-b" as never], maxRounds: 3 },
      agentNodeMap: { "agent-a": "node-a" as never, "agent-b": "node-b" as never },
      agentDescriptions: { "agent-a": "Alpha", "agent-b": "Beta" }
    });
    const command = await supervisor.nextCommand({ objective: "Solve issue" }, { channels: {} } as never);
    expect(command).not.toBe("FINISH");
    expect((command as { goto: string }).goto).toBe("node-b");
  });
});

describe("SupervisorAgent routing contract", () => {
  const supervisorReplying = (
    reply: string,
    options: { maxRounds?: number; agents?: string[]; nodes?: Record<string, string> } = {}
  ) => {
    const requests: LLMRequest[] = [];
    const gateway = new DefaultLLMGateway();
    gateway.registerAdapter({
      provider: "openai",
      complete: async (req: LLMRequest) => {
        requests.push(req);
        return { content: reply, usage: { promptTokens: 1, completionTokens: 1 }, model: "m", provider: "openai" };
      },
      stream: async function* () {
        yield { delta: "", done: true };
      }
    } as never);
    const supervisor = new SupervisorAgent({
      id: "supervisor" as never,
      name: "Supervisor",
      description: "Routes to sub-agents",
      llm: gateway,
      config: { agents: (options.agents ?? ["agent-a", "agent-b"]) as never[], maxRounds: options.maxRounds ?? 3 },
      agentNodeMap: (options.nodes ?? { "agent-a": "node-a", "agent-b": "node-b" }) as never,
      agentDescriptions: { "agent-a": "Alpha" }
    });
    return { supervisor, requests };
  };
  const stateAt = (rounds?: number) =>
    ({ channels: rounds === undefined ? {} : { __supervisorRounds: rounds } }) as never;

  it("asks the router with the objective and one line per agent, using a fallback description", async () => {
    const { supervisor, requests } = supervisorReplying("FINISH");

    await supervisor.nextCommand({ objective: "Solve issue" }, stateAt());

    expect(requests).toHaveLength(1);
    expect(requests[0]?.messages).toEqual([
      {
        role: "user",
        content:
          "Objective: Solve issue\nAgents:\n- agent-a: Alpha\n- agent-b: No description\nReply with AGENT:<id> or FINISH"
      }
    ]);
  });

  it("starts from zero rounds and counts the round it just routed", async () => {
    const { supervisor } = supervisorReplying("AGENT:agent-b", { maxRounds: 1 });

    const first = await supervisor.nextCommand({ objective: "o" }, stateAt());
    expect(first).toEqual({
      goto: "node-b",
      update: { input: { objective: "o" }, __supervisorRounds: 1 }
    });

    const later = supervisorReplying("AGENT:agent-b", { maxRounds: 5 }).supervisor;
    const next = await later.nextCommand({ objective: "o" }, stateAt(2));
    expect((next as { update: Record<string, unknown> }).update.__supervisorRounds).toBe(3);
  });

  it("finishes without asking the router once the round budget is spent", async () => {
    const { supervisor, requests } = supervisorReplying("AGENT:agent-b", { maxRounds: 3 });

    expect(await supervisor.nextCommand({ objective: "o" }, stateAt(3))).toBe("FINISH");
    expect(requests).toHaveLength(0);

    expect(await supervisor.nextCommand({ objective: "o" }, stateAt(2))).not.toBe("FINISH");
    expect(requests).toHaveLength(1);
  });

  it("reads the agent id trimmed, also when a space follows the AGENT: prefix", async () => {
    const { supervisor } = supervisorReplying("  \nAGENT: agent-a \n");

    const command = await supervisor.nextCommand({ objective: "o" }, stateAt());

    expect((command as { goto: string }).goto).toBe("node-a");
  });

  it("finishes on a FINISH reply and on an agent it does not know or cannot place", async () => {
    for (const [reply, options] of [
      ["FINISH", {}],
      ["AGENT:ghost", {}],
      ["AGENT:agent-b", { nodes: { "agent-a": "node-a" } }]
    ] as const) {
      const { supervisor } = supervisorReplying(reply, options);
      expect(await supervisor.nextCommand({ objective: "o" }, stateAt())).toBe("FINISH");
    }
  });

  it("only a leading FINISH ends routing", async () => {
    const { supervisor } = supervisorReplying("AGENT:FINISHER", {
      agents: ["FINISHER"],
      nodes: { FINISHER: "node-f" }
    });

    const command = await supervisor.nextCommand({ objective: "o" }, stateAt());

    expect((command as { goto: string }).goto).toBe("node-f");
  });

  it("trims the reply first, so a padded FINISH-prefixed reply still ends routing", async () => {
    const { supervisor } = supervisorReplying("  \nFINISHER \n", {
      agents: ["FINISHER"],
      nodes: { FINISHER: "node-f" }
    });

    expect(await supervisor.nextCommand({ objective: "o" }, stateAt())).toBe("FINISH");
  });

  it("reports its decision as a result: the command when it routes, FINISH with full confidence otherwise", async () => {
    const context = { memory: {} as never, workingMemory: {} as never };

    const routed = supervisorReplying("AGENT:agent-b");
    const toNode = await routed.supervisor.run({ objective: "o" }, stateAt(), context);
    expect(toNode.confidence).toBe(0.8);
    expect(toNode.reasoning).toBe(
      JSON.stringify({ goto: "node-b", update: { input: { objective: "o" }, __supervisorRounds: 1 } })
    );

    const finished = supervisorReplying("FINISH");
    const done = await finished.supervisor.run({ objective: "o" }, stateAt(), context);
    expect(done.confidence).toBe(1);
    expect(done.reasoning).toBe("FINISH");
  });
});

