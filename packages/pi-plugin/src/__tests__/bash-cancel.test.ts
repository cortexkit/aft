/// <reference path="../bun-test.d.ts" />

/**
 * What happens to a bash command when the person cancels the call (Escape).
 * Pi and OMP wait for the tool to return, so a command that is not killed
 * keeps the session busy and later wakes the agent the person had stopped.
 */

import { afterEach, describe, expect, test } from "bun:test";
import { sleep } from "@cortexkit/aft-bridge";
import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import {
  __resetBgNotificationStateForTests,
  ingestBgCompletions,
  sessionBgStates,
} from "../bg-notifications.js";
import { __resetNestedToolCallsForTests } from "../nested-calls.js";
import { handleToolCall } from "../tool-hooks.js";
import { bindToolRegistrationFunnel } from "../tool-registration.js";
import { registerBashTool } from "../tools/bash.js";
import type { PluginContext } from "../types.js";
import { makeExtContext, makeMockApi, makeMockBridge } from "./tool-test-utils.js";

const SESSION = "s-cancel";
const TASK = "bash-00000000000000c1";

type Reply = Record<string, unknown>;

const HANDED_BACK: Reply = {
  success: true,
  status: "running",
  task_id: TASK,
  output: "still running in the background",
};

/** A bash reply that the test settles itself, as AFT holds a foreground call. */
function heldReply(): { reply: Promise<Reply>; settle: (reply: Reply) => void } {
  let settle: (reply: Reply) => void = () => {};
  const reply = new Promise<Reply>((resolve) => {
    settle = resolve;
  });
  return { reply, settle };
}

function harness(
  answer: (command: string, controller: AbortController) => Promise<Reply> | Reply,
  host: "pi" | "omp" = "pi",
) {
  const controller = new AbortController();
  let markSent: () => void = () => {};
  const sent = new Promise<void>((resolve) => {
    markSent = resolve;
  });
  const { bridge, calls } = makeMockBridge((command) => {
    if (command === "bash") markSent();
    return answer(command, controller);
  });
  const ctx = {
    pool: { getBridge: () => bridge, getActiveBridgeForRoot: () => bridge },
    config: {
      subc: { connection_file: "/run/subc-connection.json" },
      remote_exec: { enabled: true },
    },
    storageDir: "/tmp/aft-pi-tests",
  } as unknown as PluginContext;
  const { api, tools } = makeMockApi();
  registerBashTool(bindToolRegistrationFunnel(api, ctx, host), ctx, false, "bash", false);
  const extCtx = {
    ...makeExtContext(process.cwd(), SESSION),
    signal: controller.signal,
  } as unknown as ExtensionContext;
  const run = async (params: Record<string, unknown>, toolCallId = "call") =>
    (await tools
      .get("bash")!
      .execute(toolCallId, params, controller.signal, undefined, extCtx)) as {
      content: Array<{ text: string }>;
    };
  const count = (command: string) => calls.filter((call) => call.command === command).length;
  return { controller, sent, calls, run, count };
}

function trackedTasks(): string[] {
  return [...(sessionBgStates.get(SESSION)?.outstandingTaskIds ?? [])];
}

afterEach(() => {
  __resetNestedToolCallsForTests();
  __resetBgNotificationStateForTests();
});

describe("cancelling a foreground bash call", () => {
  for (const host of ["pi", "omp"] as const) {
    for (const remote of [{}, { runon: "linux" }]) {
      const kind = "runon" in remote ? "build-server" : "local";
      test(`${host}: kills the running ${kind} command`, async () => {
        const held = heldReply();
        const h = harness((command) => {
          if (command === "bash") return held.reply;
          held.settle({ success: true, status: "killed", task_id: TASK, output: "[killed]" });
          return { success: true, killed: 1 };
        }, host);
        const call = h.run({ command: "npm test", ...remote });
        await h.sent;
        h.controller.abort();

        expect((await call).content[0].text).toBe("[killed]");
        const aborts = h.calls.filter((entry) => entry.command === "bash_abort_inflight");
        expect(aborts).toHaveLength(1);
        expect(aborts[0].params).toEqual({ session_id: SESSION });
        expect(trackedTasks()).toEqual([]);
      });
    }
  }

  test("asks again until AFT knows the command", async () => {
    const held = heldReply();
    let attempts = 0;
    const h = harness((command) => {
      if (command === "bash") return held.reply;
      attempts += 1;
      if (attempts < 3) return { success: true, killed: 0 };
      held.settle({ success: true, status: "killed", task_id: TASK, output: "[killed]" });
      return { success: true, killed: 1 };
    });
    const call = h.run({ command: "npm test", wait: true });
    await h.sent;
    h.controller.abort();
    await call;
    expect(attempts).toBe(3);
  });

  test("returns the result of a command that ends at the same moment", async () => {
    const held = heldReply();
    const h = harness((command) => {
      if (command === "bash") return held.reply;
      held.settle({
        success: true,
        status: "completed",
        task_id: TASK,
        exit_code: 0,
        output: "done",
      });
      return { success: true, killed: 0 };
    });
    const call = h.run({ command: "npm test" });
    await h.sent;
    h.controller.abort();
    expect((await call).content[0].text).toBe("done");
    // A request sent now could hit the session's next command.
    const aborts = h.count("bash_abort_inflight");
    await sleep(100);
    expect(h.count("bash_abort_inflight")).toBe(aborts);
    expect(h.count("bash_kill")).toBe(0);
  });

  test("stops a command that AFT hands back at the same moment", async () => {
    const held = heldReply();
    const h = harness((command) => {
      if (command === "bash") return held.reply;
      if (command === "bash_abort_inflight") {
        held.settle({ ...HANDED_BACK });
        return { success: true, killed: 0 };
      }
      if (command === "bash_kill") return { success: true, status: "killed" };
      return { success: true };
    });
    const call = h.run({ command: "npm test" });
    await h.sent;
    h.controller.abort();
    await expect(call).rejects.toThrow("The command was cancelled and stopped.");

    const kill = h.calls.find((entry) => entry.command === "bash_kill");
    expect(kill?.params).toEqual({ task_id: TASK, session_id: SESSION });
    expect(trackedTasks()).toEqual([]);
    // Its end is not announced to the agent either.
    ingestBgCompletions(SESSION, [
      { task_id: TASK, status: "killed", exit_code: null, command: "npm test" },
    ]);
    expect(sessionBgStates.get(SESSION)?.pendingCompletions).toEqual([]);
    expect(sessionBgStates.get(SESSION)?.unknownCompletions).toEqual([]);
  });

  test("says when the build server has not confirmed the stop", async () => {
    const pending = "remote cancellation pending for job 7";
    const h = harness((command, controller) => {
      if (command === "bash") {
        controller.abort();
        return { ...HANDED_BACK };
      }
      if (command === "bash_kill") {
        return { success: true, status: "running", cancel_pending: pending };
      }
      return { success: true, killed: 0 };
    });
    await expect(h.run({ command: "npm test", runon: "linux" })).rejects.toThrow(
      `The command was cancelled. ${pending}`,
    );
    expect(trackedTasks()).toEqual([]);
  });

  test("keeps track of a handed-back command that could not be stopped", async () => {
    const h = harness((command, controller) => {
      if (command === "bash") {
        controller.abort();
        return { ...HANDED_BACK };
      }
      if (command === "bash_kill") return { success: false, message: "kill failed" };
      return { success: true, killed: 0 };
    });
    const result = await h.run({ command: "npm test" });
    expect(result.content[0].text).toContain("still running in the background");
    expect(trackedTasks()).toEqual([TASK]);
  });

  test("stops a script's command that is being waited out", async () => {
    const h = harness((command, controller) => {
      if (command === "bash") return { ...HANDED_BACK };
      if (command === "bash_status") {
        controller.abort();
        return { success: true, status: "running", task_id: TASK };
      }
      if (command === "bash_kill") return { success: true, status: "killed" };
      return { success: true };
    });
    handleToolCall({ toolCallId: "parent/1", parentToolCallId: "parent" });
    await expect(h.run({ command: "npm test" }, "parent/1")).rejects.toThrow(
      "The command was cancelled and stopped.",
    );
    expect(h.count("bash_kill")).toBe(1);
    expect(trackedTasks()).toEqual([]);
  });

  test("never starts a command whose call is already cancelled", async () => {
    const h = harness(() => ({ success: true }));
    h.controller.abort();
    await expect(h.run({ command: "npm test" })).rejects.toThrow();
    expect(h.calls).toEqual([]);
  });
});

test("cancelling leaves a command started in the background alone", async () => {
  const h = harness((command, controller) => {
    if (command === "bash") controller.abort();
    return { ...HANDED_BACK };
  });
  const result = await h.run({ command: "npm run dev", background: true });
  expect(result.content[0].text).toContain("still running in the background");
  expect(h.calls.map((call) => call.command)).toEqual(["bash"]);
  expect(trackedTasks()).toEqual([TASK]);
});
