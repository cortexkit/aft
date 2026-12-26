/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { listenForForegroundAbort } from "../bash-foreground-abort.js";

interface Report {
  message: string;
  data: Record<string, unknown>;
}

function listen(options: {
  signal: AbortSignal;
  answer: (attempt: number) => Record<string, unknown>;
  giveUpAfterMs?: number;
}) {
  let attempts = 0;
  let resolveReport: (report: Report) => void = () => {};
  const report = new Promise<Report>((resolve) => {
    resolveReport = resolve;
  });
  const settled = listenForForegroundAbort({
    signal: options.signal,
    giveUpAfterMs: options.giveUpAfterMs,
    requestAbort: async () => {
      attempts += 1;
      return options.answer(attempts);
    },
    report: (message, data) => resolveReport({ message, data }),
  });
  return { settled, report, attempts: () => attempts };
}

describe("listenForForegroundAbort", () => {
  test("repeats a request that found no command or failed, until one kills it", async () => {
    const controller = new AbortController();
    const call = listen({
      signal: controller.signal,
      answer: (attempt) => {
        if (attempt === 1) return { killed: 0 };
        if (attempt === 2) throw new Error("not connected");
        return { killed: 1 };
      },
    });
    controller.abort();
    expect(await call.report).toMatchObject({
      message: "[bash] foreground abort killed",
      data: { attempts: 3, results: ["killed=0", "error=not connected", "killed=1"] },
    });
  });

  test("a signal that is already cancelled counts", async () => {
    const call = listen({ signal: AbortSignal.abort(), answer: () => ({ killed: 1 }) });
    expect((await call.report).message).toBe("[bash] foreground abort killed");
    expect(call.attempts()).toBe(1);
  });

  test("stops as soon as the call has settled", async () => {
    const controller = new AbortController();
    const call = listen({
      signal: controller.signal,
      answer: () => {
        call.settled();
        return { killed: 0 };
      },
    });
    controller.abort();
    expect((await call.report).message).toBe("[bash] foreground abort call_settled");
    expect(call.attempts()).toBe(1);
  });

  test("a cancellation after the call has settled sends nothing", async () => {
    const controller = new AbortController();
    const call = listen({ signal: controller.signal, answer: () => ({ killed: 1 }) });
    call.settled();
    controller.abort();
    await Promise.resolve();
    expect(call.attempts()).toBe(0);
  });

  test("gives up after the host's limit while the call is still held", async () => {
    const controller = new AbortController();
    const call = listen({
      signal: controller.signal,
      answer: () => ({ killed: 0 }),
      giveUpAfterMs: 60,
    });
    controller.abort();
    expect((await call.report).message).toBe("[bash] foreground abort timed_out");
  });
});
