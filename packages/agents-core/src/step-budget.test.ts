import { describe, expect, it } from "vitest";

import { checkBudget, StepBudgetExceededError } from "./step-budget.js";

describe("step budget", () => {
  it("throws when budget is exceeded", () => {
    expect(() => checkBudget({ maxSteps: 1, currentSteps: 2 })).toThrow(StepBudgetExceededError);
  });

  it("allows exactly maxSteps steps: reaching the limit is not exceeding it", () => {
    expect(() => checkBudget({ maxSteps: 2, currentSteps: 0 })).not.toThrow();
    expect(() => checkBudget({ maxSteps: 2, currentSteps: 2 })).not.toThrow();
    expect(() => checkBudget({ maxSteps: 2, currentSteps: 3 })).toThrow(StepBudgetExceededError);
  });

  it("reports the budget it was built from, by message, name and fields", () => {
    const error = new StepBudgetExceededError({ maxSteps: 2, currentSteps: 3 });

    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("StepBudgetExceededError");
    expect(error.message).toBe("Step budget exceeded: 3/2.");
    expect(error.maxSteps).toBe(2);
    expect(error.currentSteps).toBe(3);
  });
});
