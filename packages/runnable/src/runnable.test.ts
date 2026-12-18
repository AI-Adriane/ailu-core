import { afterEach, describe, expect, it, vi } from "vitest";

import { RunnableLambda } from "./runnable-lambda.js";
import { RunnableParallel } from "./runnable-parallel.js";
import { RunnablePassthrough } from "./runnable-passthrough.js";
import { RunnableSequence } from "./runnable-sequence.js";
import type { CallbackHandler, RunnableConfig } from "./types.js";

const tick = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));

const collect = async <T>(iterable: AsyncIterable<T>): Promise<T[]> => {
  const chunks: T[] = [];
  for await (const chunk of iterable) {
    chunks.push(chunk);
  }
  return chunks;
};

/** A lambda that records the config it was invoked with and echoes its input. */
const configProbe = () => {
  const seen: (RunnableConfig | undefined)[] = [];
  const probe = new RunnableLambda<number, number>(async (input, config) => {
    seen.push(config);
    return input;
  });
  return { probe, seen };
};

const failing = (message: string) =>
  new RunnableLambda<number, number>(async () => {
    throw new Error(message);
  });

describe("Runnable", () => {
  it("supports pipe composition", async () => {
    const add1 = new RunnableLambda<number, number>(async (input) => input + 1);
    const times2 = new RunnableLambda<number, number>(async (input) => input * 2);

    const result = await add1.pipe(times2).invoke(2);
    expect(result).toBe(6);
  });

  it("supports parallel execution", async () => {
    const parallel = new RunnableParallel<number, { add: number; mul: number }>({
      add: new RunnableLambda<number, number>(async (input) => input + 1),
      mul: new RunnableLambda<number, number>(async (input) => input * 3)
    });

    const result = await parallel.invoke(4);
    expect(result).toEqual({ add: 5, mul: 12 });
  });

  it("supports withRetry", async () => {
    let attempts = 0;
    const flaky = new RunnableLambda<number, number>(async (input) => {
      attempts += 1;
      if (attempts < 3) {
        throw new Error("try again");
      }
      return input;
    });

    const result = await flaky.withRetry({ maxAttempts: 3 }).invoke(7);
    expect(result).toBe(7);
    expect(attempts).toBe(3);
  });

  it("supports withFallbacks", async () => {
    const failing = new RunnableLambda<number, number>(async () => {
      throw new Error("boom");
    });
    const fallback = new RunnableLambda<number, number>(async (input) => input + 10);

    const result = await failing.withFallbacks([fallback]).invoke(2);
    expect(result).toBe(12);
  });
});

describe("config forwarding", () => {
  const config: RunnableConfig = { tags: ["probe"] };

  it("reaches the wrapped function of a lambda, including stream and batch", async () => {
    const { probe, seen } = configProbe();

    await probe.invoke(1, config);
    await collect(probe.stream(1, config));
    await probe.batch([1, 2], config);

    expect(seen).toHaveLength(4);
    for (const received of seen) {
      expect(received).toBe(config);
    }
  });

  it("reaches every step of a sequence, including stream and batch", async () => {
    const first = configProbe();
    const second = configProbe();
    const sequence = new RunnableSequence<number, number>([first.probe, second.probe]);

    await sequence.invoke(1, config);
    await collect(sequence.stream(1, config));
    await sequence.batch([1], config);

    for (const { seen } of [first, second]) {
      expect(seen).toHaveLength(3);
      for (const received of seen) {
        expect(received).toBe(config);
      }
    }
  });

  it("reaches every branch of a parallel, including stream and batch", async () => {
    const left = configProbe();
    const right = configProbe();
    const parallel = new RunnableParallel<number, { left: number; right: number }>({
      left: left.probe,
      right: right.probe
    });

    await parallel.invoke(1, config);
    await collect(parallel.stream(1, config));
    await parallel.batch([1], config);

    for (const { seen } of [left, right]) {
      expect(seen).toHaveLength(3);
      for (const received of seen) {
        expect(received).toBe(config);
      }
    }
  });

  it("survives withRetry and withFallbacks on every combinator", async () => {
    const lambda = configProbe();
    const sequence = configProbe();
    const parallel = configProbe();
    const unused = new RunnableLambda<number, number>(async (input) => input);

    const sequenceOf = () => new RunnableSequence<number, number>([sequence.probe]);
    const parallelOf = () => new RunnableParallel<number, { out: number }>({ out: parallel.probe });
    const unusedMap = new RunnableLambda<number, { out: number }>(async () => ({ out: 0 }));

    await lambda.probe.withRetry({ maxAttempts: 1 }).invoke(1, config);
    await lambda.probe.withFallbacks([unused]).invoke(1, config);
    await sequenceOf().withRetry({ maxAttempts: 1 }).invoke(1, config);
    await sequenceOf().withFallbacks([unused]).invoke(1, config);
    await parallelOf().withRetry({ maxAttempts: 1 }).invoke(1, config);
    await parallelOf().withFallbacks([unusedMap]).invoke(1, config);

    for (const { seen } of [lambda, sequence, parallel]) {
      expect(seen).toHaveLength(2);
      for (const received of seen) {
        expect(received).toBe(config);
      }
    }
  });

  it("reaches the fallbacks after the primary fails", async () => {
    const { probe, seen } = configProbe();

    await failing("primary").withFallbacks([probe]).invoke(1, config);

    expect(seen).toEqual([config]);
  });

  it("reaches the function on every retry attempt", async () => {
    const seen: (RunnableConfig | undefined)[] = [];
    const flaky = new RunnableLambda<number, number>(async (input, received) => {
      seen.push(received);
      if (seen.length < 2) {
        throw new Error("try again");
      }
      return input;
    });

    await flaky.withRetry({ maxAttempts: 2 }).invoke(1, config);

    expect(seen).toEqual([config, config]);
  });
});

describe("batch", () => {
  const double = new RunnableLambda<number, number>(async (input) => input * 2);

  it("returns results in input order on lambda, sequence and parallel", async () => {
    const sequence = new RunnableSequence<number, number>([double, double]);
    const parallel = new RunnableParallel<number, { n: number }>({ n: double });

    expect(await double.batch([1, 2, 3])).toEqual([2, 4, 6]);
    expect(await sequence.batch([1, 2, 3])).toEqual([4, 8, 12]);
    expect(await parallel.batch([1, 2, 3])).toEqual([{ n: 2 }, { n: 4 }, { n: 6 }]);
  });
});

describe("RunnableLambda callbacks", () => {
  it("runs onStart before the function and onEnd after it, with input and output", async () => {
    const events: string[] = [];
    const lambda = new RunnableLambda<number, number>(async (input) => {
      events.push(`fn:${input}`);
      return input + 1;
    });
    const handler: CallbackHandler = {
      onStart: (input) => void events.push(`start:${String(input)}`),
      onEnd: (output) => void events.push(`end:${String(output)}`),
      onError: () => void events.push("error")
    };

    expect(await lambda.invoke(2, { callbacks: [handler] })).toBe(3);

    expect(events).toEqual(["start:2", "fn:2", "end:3"]);
  });

  it("awaits asynchronous handlers before moving on", async () => {
    const events: string[] = [];
    const slow = (label: string) => async (): Promise<void> => {
      await tick();
      events.push(label);
    };
    const lambda = new RunnableLambda<number, number>(async (input) => {
      events.push("fn");
      return input;
    });

    await lambda.invoke(1, { callbacks: [{ onStart: slow("start"), onEnd: slow("end") }] });

    expect(events).toEqual(["start", "fn", "end"]);
  });

  it("calls onError with the thrown error, rethrows it and skips onEnd", async () => {
    const events: string[] = [];
    const boom = new Error("boom");
    const lambda = new RunnableLambda<number, number>(async () => {
      throw boom;
    });
    const handler: CallbackHandler = {
      onEnd: () => void events.push("end"),
      onError: async (error) => {
        await tick();
        events.push(error === boom ? "error:same" : "error:other");
      }
    };

    await expect(lambda.invoke(1, { callbacks: [handler] })).rejects.toBe(boom);

    expect(events).toEqual(["error:same"]);
  });

  it("does not call onError when the function succeeds", async () => {
    const onError = vi.fn();
    const lambda = new RunnableLambda<number, number>(async (input) => input);

    await lambda.invoke(1, { callbacks: [{ onError }] });

    expect(onError).not.toHaveBeenCalled();
  });

  it("tolerates handlers that implement only some hooks", async () => {
    const onEnd = vi.fn();
    const lambda = new RunnableLambda<number, number>(async (input) => input);

    await expect(lambda.invoke(1, { callbacks: [{}, { onEnd }] })).resolves.toBe(1);
    expect(onEnd).toHaveBeenCalledWith(1);

    const failure = failing("boom");
    await expect(failure.invoke(1, { callbacks: [{}, { onEnd }] })).rejects.toThrow("boom");
  });

  it("calls onStart handlers in registration order", async () => {
    const events: string[] = [];
    const lambda = new RunnableLambda<number, number>(async (input) => input);

    await lambda.invoke(1, {
      callbacks: [
        { onStart: () => void events.push("first") },
        { onStart: () => void events.push("second") }
      ]
    });

    expect(events).toEqual(["first", "second"]);
  });
});

describe("RunnableLambda.withRetry", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const alwaysFailing = () => {
    const state = { attempts: 0 };
    const lambda = new RunnableLambda<number, number>(async () => {
      state.attempts += 1;
      throw new Error(`fail ${state.attempts}`);
    });
    return { state, lambda };
  };

  it("stops after the first success", async () => {
    let attempts = 0;
    const lambda = new RunnableLambda<number, number>(async (input) => {
      attempts += 1;
      return input;
    });

    expect(await lambda.withRetry({ maxAttempts: 5 }).invoke(4)).toBe(4);
    expect(attempts).toBe(1);
  });

  it("makes exactly maxAttempts attempts and rejects with the last error", async () => {
    const { state, lambda } = alwaysFailing();

    await expect(lambda.withRetry({ maxAttempts: 3 }).invoke(1)).rejects.toMatchObject({
      message: "fail 3"
    });
    expect(state.attempts).toBe(3);
  });

  it.each([0, -2])("still makes one attempt when maxAttempts is %i", async (maxAttempts) => {
    const { state, lambda } = alwaysFailing();

    await expect(lambda.withRetry({ maxAttempts }).invoke(1)).rejects.toMatchObject({
      message: "fail 1"
    });
    expect(state.attempts).toBe(1);
  });

  it("waits backoffMs between attempts", async () => {
    vi.useFakeTimers();
    let attempts = 0;
    const flaky = new RunnableLambda<number, number>(async (input) => {
      attempts += 1;
      if (attempts < 3) {
        throw new Error("try again");
      }
      return input;
    });

    const result = flaky.withRetry({ maxAttempts: 3, backoffMs: 100 }).invoke(8);
    await vi.advanceTimersByTimeAsync(99);
    expect(attempts).toBe(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(attempts).toBe(2);
    await vi.advanceTimersByTimeAsync(100);

    expect(await result).toBe(8);
    expect(attempts).toBe(3);
  });

  it("does not wait after the last failed attempt", async () => {
    vi.useFakeTimers();
    const { lambda } = alwaysFailing();
    let settled = false;

    const result = lambda.withRetry({ maxAttempts: 2, backoffMs: 100 }).invoke(1);
    result.catch(() => {
      settled = true;
    });
    await vi.advanceTimersByTimeAsync(100);

    expect(settled).toBe(true);
    await expect(result).rejects.toMatchObject({ message: "fail 2" });
  });

  it.each([{}, { backoffMs: 0 }])("schedules no timer without a backoff (%j)", async (extra) => {
    const timer = vi.spyOn(globalThis, "setTimeout");
    const { lambda } = alwaysFailing();

    await expect(lambda.withRetry({ maxAttempts: 3, ...extra }).invoke(1)).rejects.toMatchObject({
      message: "fail 3"
    });

    expect(timer).not.toHaveBeenCalled();
  });
});

describe("RunnableLambda.withFallbacks", () => {
  const recording = (calls: string[], name: string, fail: boolean) =>
    new RunnableLambda<number, string>(async () => {
      calls.push(name);
      if (fail) {
        throw new Error(`${name} failed`);
      }
      return name;
    });

  it("tries the primary then each fallback in order and stops at the first success", async () => {
    const calls: string[] = [];
    const chain = recording(calls, "primary", true).withFallbacks([
      recording(calls, "first", true),
      recording(calls, "second", false),
      recording(calls, "third", false)
    ]);

    expect(await chain.invoke(1)).toBe("second");
    expect(calls).toEqual(["primary", "first", "second"]);
  });

  it("does not call any fallback when the primary succeeds", async () => {
    const calls: string[] = [];
    const chain = recording(calls, "primary", false).withFallbacks([
      recording(calls, "fallback", false)
    ]);

    expect(await chain.invoke(1)).toBe("primary");
    expect(calls).toEqual(["primary"]);
  });

  it("rejects with the last error when every candidate fails", async () => {
    const calls: string[] = [];
    const chain = recording(calls, "primary", true).withFallbacks([
      recording(calls, "first", true),
      recording(calls, "last", true)
    ]);

    await expect(chain.invoke(1)).rejects.toMatchObject({ message: "last failed" });
    expect(calls).toEqual(["primary", "first", "last"]);
  });

  it("rejects with the primary error when there are no fallbacks", async () => {
    await expect(failing("only").withFallbacks([]).invoke(1)).rejects.toMatchObject({
      message: "only"
    });
  });
});

describe("RunnableSequence", () => {
  const append = (suffix: string) =>
    new RunnableLambda<string, string>(async (input) => `${input}${suffix}`);

  it("keeps the step order when piping several times", async () => {
    const sequence = append("a").pipe(append("b")).pipe(append("c"));

    expect(await sequence.invoke("x")).toBe("xabc");
  });

  it("does not modify the sequence it was piped from", async () => {
    const base = append("a").pipe(append("b"));

    const extended = base.pipe(append("c"));

    expect(await base.invoke("x")).toBe("xab");
    expect(await extended.invoke("x")).toBe("xabc");
  });

  it("retries the whole sequence", async () => {
    let attempts = 0;
    const flaky = new RunnableLambda<string, string>(async (input) => {
      attempts += 1;
      if (attempts < 2) {
        throw new Error("try again");
      }
      return input;
    });

    const sequence = new RunnableSequence<string, string>([append("a"), flaky]);

    expect(await sequence.withRetry({ maxAttempts: 2 }).invoke("x")).toBe("xa");
    expect(attempts).toBe(2);
  });

  it("falls back when a step fails", async () => {
    const broken = new RunnableSequence<number, number>([failing("boom")]);
    const fallback = new RunnableLambda<number, number>(async (input) => input + 10);

    expect(await broken.withFallbacks([fallback]).invoke(1)).toBe(11);
  });

  it("streams a single chunk with the final output", async () => {
    expect(await collect(append("a").pipe(append("b")).stream("x"))).toEqual(["xab"]);
  });
});

describe("RunnableParallel", () => {
  it("runs the branches concurrently", async () => {
    const started: string[] = [];
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const branch = (name: string) =>
      new RunnableLambda<number, string>(async () => {
        started.push(name);
        await gate;
        return name;
      });
    const parallel = new RunnableParallel<number, { a: string; b: string }>({
      a: branch("a"),
      b: branch("b")
    });

    const result = parallel.invoke(0);
    await tick();
    expect([...started].sort()).toEqual(["a", "b"]);
    release();

    expect(await result).toEqual({ a: "a", b: "b" });
  });

  it("gives every branch the same input", async () => {
    const input = { id: 1 };
    const received: unknown[] = [];
    const record = new RunnableLambda<typeof input, number>(async (value) => {
      received.push(value);
      return 0;
    });

    await new RunnableParallel<typeof input, { a: number; b: number }>({
      a: record,
      b: record
    }).invoke(input);

    expect(received).toHaveLength(2);
    expect(received[0]).toBe(input);
    expect(received[1]).toBe(input);
  });

  it("feeds the merged object to the next step when piped", async () => {
    const parallel = new RunnableParallel<number, { n: number }>({
      n: new RunnableLambda<number, number>(async (input) => input + 1)
    });

    const piped = parallel.pipe(new RunnableLambda<{ n: number }, number>(async ({ n }) => n * 10));

    expect(await piped.invoke(1)).toBe(20);
  });

  it("retries a failing branch with withRetry", async () => {
    let attempts = 0;
    const parallel = new RunnableParallel<number, { n: number }>({
      n: new RunnableLambda<number, number>(async (input) => {
        attempts += 1;
        if (attempts < 2) {
          throw new Error("try again");
        }
        return input;
      })
    });

    expect(await parallel.withRetry({ maxAttempts: 2 }).invoke(5)).toEqual({ n: 5 });
  });

  it("uses a fallback when a branch fails", async () => {
    const parallel = new RunnableParallel<number, { n: number }>({ n: failing("boom") });
    const fallback = new RunnableLambda<number, { n: number }>(async (input) => ({ n: input }));

    expect(await parallel.withFallbacks([fallback]).invoke(3)).toEqual({ n: 3 });
  });
});

describe("RunnablePassthrough", () => {
  it("returns the very same input", async () => {
    const input = { id: 1 };
    const other = { id: 2 };
    const pass = new RunnablePassthrough<typeof input>();

    expect(await pass.invoke(input)).toBe(input);
    expect(await collect(pass.stream(input))).toEqual([input]);
    const batch = await pass.batch([input, other]);
    expect(batch).toHaveLength(2);
    expect(batch[0]).toBe(input);
    expect(batch[1]).toBe(other);
  });

  it("composes with other runnables", async () => {
    const pass = new RunnablePassthrough<number>();
    const double = new RunnableLambda<number, number>(async (input) => input * 2);

    expect(await pass.pipe(double).invoke(4)).toBe(8);
    expect(await pass.withRetry({ maxAttempts: 2 }).invoke(4)).toBe(4);
    expect(await pass.withFallbacks([double]).invoke(4)).toBe(4);
  });
});
