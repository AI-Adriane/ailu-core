import { describe, expect, it } from "vitest";

import { clearScratchpad, writeScratchpad } from "./scratchpad.js";

describe("scratchpad", () => {
  it("starts the pad with the first entry", () => {
    expect(writeScratchpad({ channels: {} } as never, "a")).toEqual({ __scratchpad: ["a"] });
  });

  it("appends to the entries already on the pad without touching the state", () => {
    const state = { channels: { __scratchpad: ["a"], other: 1 } };

    expect(writeScratchpad(state as never, { n: 2 })).toEqual({ __scratchpad: ["a", { n: 2 }] });
    expect(state.channels.__scratchpad).toEqual(["a"]);
  });

  it("starts over when the pad channel is not a list", () => {
    expect(writeScratchpad({ channels: { __scratchpad: "oops" } } as never, "a")).toEqual({
      __scratchpad: ["a"]
    });
  });

  it("clears the pad and keeps the other channels, on a copy", () => {
    const channels = { __scratchpad: ["a"], other: 1 };

    expect(clearScratchpad(channels)).toEqual({ other: 1 });
    expect(channels).toEqual({ __scratchpad: ["a"], other: 1 });
  });
});
