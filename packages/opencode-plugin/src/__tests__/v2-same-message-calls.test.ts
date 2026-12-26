import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Effect } from "effect";

import { __resetBgNotificationStateForTests } from "../bg-notifications.js";
import { _resetSubagentCacheForTest } from "../shared/subagent-detect.js";
import { __resetSyncWatchAbortForTests, signalSyncWatchAbort } from "../sync-watch-abort.js";
import { executeV2Bash } from "../tools/bash/executor.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import { hoistedTools } from "../tools/hoisted.js";
import type { PluginContext } from "../types.js";

const REAL = "bash-0123456789abcdef";
const SECOND = "bash-fedcba9876543210";
const OLD = "bash-00112233445566aa";
const NOT_FOUND = "This session has no record of it";

let directory: string;
beforeEach(() => {
  directory = mkdtempSync(join(tmpdir(), "aft-same-message-"));
});
afterEach(() => {
  rmSync(directory, { recursive: true, force: true });
  _resetSubagentCacheForTest();
  __resetBgNotificationStateForTests();
  __resetSyncWatchAbortForTests();
});

function gate() {
  let open!: () => void;
  const opened = new Promise<void>((resolve) => {
    open = resolve;
  });
  return { opened, open };
}

let messages = 0;

function rig() {
  const sends: Array<{ command: string; params: Record<string, unknown> }> = [];
  const known = new Map<string, string>([[OLD, "completed"]]);
  /** Task IDs of remote job IDs. */
  const resolves = new Map<string, string>();
  /** Replies of shell calls, keyed by command. */
  const shells = new Map<string, () => Promise<Record<string, unknown>>>();
  const bridge = {
    send: async (command: string, params: Record<string, unknown>) => {
      sends.push({ command, params });
      if (command === "bash") return await shells.get(params.command as string)!();
      const taskId = params.task_id as string;
      if (command === "bash_status") {
        const status = known.get(taskId);
        return status
          ? {
              success: true,
              task_id: resolves.get(taskId) ?? taskId,
              status,
              exit_code: 0,
              output_preview: "out",
            }
          : {
              success: false,
              code: "task_not_found",
              message: `background task not found: ${taskId}. ${NOT_FOUND}. To run a command, use \`shell\`.`,
            };
      }
      if (command === "bash_notify") {
        return known.has(taskId)
          ? { success: true, watch_id: "watch-1" }
          : { success: false, code: "invalid_request", message: "task_not_found" };
      }
      if (command === "bash_kill" || command === "bash_write") {
        return { success: false, message: `background task not found: ${taskId}.` };
      }
      return { success: true };
    },
  };
  const ctx = {
    client: { session: { get: () => Effect.succeed({}) } },
    config: {
      bash: { subagent_background: true },
      configure_warnings_delivery: "log",
    },
    pool: { getBridge: () => bridge, getActiveBridgeForRoot: () => bridge },
    storageDir: directory,
  } as unknown as PluginContext;
  const definitions = hoistedTools(ctx);
  const messageID = `msg_${++messages}`;
  let calls = 0;
  const call = (
    name: string,
    input: Record<string, unknown>,
    options: { messageID?: string; sessionID?: string; signal?: AbortSignal } = {},
  ) =>
    Effect.runPromise(
      projectV2Tool(
        name,
        definitions[name]!,
        { directory },
        { executeBash: executeV2Bash, requestPermission: async () => {} },
      ).execute(input, {
        sessionID: "ses_same",
        messageID,
        id: `call_${++calls}`,
        agent: "build",
        progress: () => Effect.void,
        ...(options.messageID ? { messageID: options.messageID } : {}),
        ...(options.sessionID ? { sessionID: options.sessionID } : {}),
      }),
      options.signal ? { signal: options.signal } : undefined,
    ).then((result) => String(result.content));
  /** A background shell call that starts `taskId` when `release` opens. */
  const background = (command: string, taskId: string, release?: Promise<void>) => {
    shells.set(command, async () => {
      await release;
      known.set(taskId, "running");
      setTimeout(() => known.set(taskId, "completed"), 20);
      return { success: true, status: "running", task_id: taskId, output: `started ${taskId}` };
    });
    return () => call("bash", { command, background: true, description: "Run it" });
  };
  const foreground = (command: string) => {
    shells.set(command, async () => {
      return { success: true, status: "completed", exit_code: 0, output: "ok" };
    });
    return () => call("bash", { command, description: "Run it" });
  };
  return { sends, known, resolves, call, background, foreground };
}

const watched = (reference: string, taskId: string) =>
  `\`${reference}\` is not a task ID that this session knows, so this watched the task that the same message started: ${taskId}\nTask ${taskId}: completed`;

describe("a watch in the message that starts its task", () => {
  for (const reference of ["placeholder", "none", "x", "bash-0", "bash-0000000000000000"]) {
    test(`takes the one task for ${reference}, shell first`, async () => {
      const f = rig();
      const release = gate();
      const shell = f.background("make", REAL, release.opened)();
      const watch = f.call("bash_watch", { taskId: reference, timeoutMs: 1000 });
      setTimeout(release.open, 60);
      expect(await watch).toStartWith(watched(reference, REAL));
      expect(await shell).toContain(REAL);
    });
  }

  test("takes the one task when the watch comes first", async () => {
    const f = rig();
    const watch = f.call("bash_watch", { taskId: "placeholder", timeoutMs: 1000 });
    await Bun.sleep(60);
    const shell = f.background("make", REAL)();
    expect(await watch).toStartWith(watched("placeholder", REAL));
    await shell;
  });

  test("keeps the timeout of the call for the task it took", async () => {
    const f = rig();
    await f.background("make", REAL)();
    // The stub completes the task after 20 ms; hold it open for this test.
    await Bun.sleep(40);
    f.known.set(REAL, "running");
    const text = await f.call("bash_watch", { taskId: "pending", timeoutMs: 1 });
    expect(text).toContain(`the same message started: ${REAL}\n`);
    expect(text).toContain("limit 1ms");
  });

  test("registers an async watch on the task it took", async () => {
    const f = rig();
    await f.background("make", REAL)();
    const text = await f.call("bash_watch", { taskId: "x", background: true, pattern: "READY" });
    expect(text).toContain(`the same message started: ${REAL}\nWatch registered: watch-1`);
    expect(f.sends.filter((s) => s.command === "bash_notify").at(-1)?.params.task_id).toBe(REAL);
  });

  test("names two tasks and takes none", async () => {
    const f = rig();
    await f.background("make all", REAL)();
    await f.background("make test", SECOND)();
    const text = await f.call("bash_watch", { taskId: "placeholder", timeoutMs: 1000 });
    expect(text).toBe(
      `\`placeholder\` is not a task ID that this session knows, and the same message started 2 tasks:\n- ${REAL}: \`make all\`\n- ${SECOND}: \`make test\`\nCall bash_watch with one of these IDs.`,
    );
    const asked = f.sends.filter((s) => s.command === "bash_status").map((s) => s.params.task_id);
    expect(asked).toEqual(["placeholder"]);
  });

  test("never changes an ID that the session knows", async () => {
    const f = rig();
    await f.background("make", REAL)();
    const text = await f.call("bash_watch", { taskId: OLD, timeoutMs: 1000 });
    expect(text).toStartWith(`Task ${OLD}: completed`);
  });

  test("does not move to the message's task when a known task loses its record", async () => {
    const f = rig();
    await f.background("make", REAL)();
    f.known.set(OLD, "running");
    setTimeout(() => f.known.delete(OLD), 60);
    await expect(f.call("bash_watch", { taskId: OLD, timeoutMs: 5000 })).rejects.toThrow(
      `background task not found: ${OLD}.`,
    );
  });

  test("does not move to the message's task when a remote job loses its record", async () => {
    const f = rig();
    await f.background("make", REAL)();
    const alias = crypto.randomUUID();
    f.known.set(alias, "running");
    f.resolves.set(alias, OLD);
    f.known.delete(OLD);
    await expect(
      f.call("bash_watch", { taskId: alias, background: true, pattern: "READY" }),
    ).rejects.toThrow("task_not_found");
    expect(f.sends.some((s) => s.params.task_id === REAL)).toBe(false);
  });

  test("keeps the error for a real-looking ID when the message started no task", async () => {
    const f = rig();
    await f.foreground("true")();
    await expect(f.call("bash_watch", { taskId: SECOND, timeoutMs: 1 })).rejects.toThrow(NOT_FOUND);
  });

  test("does not take a task of a different message", async () => {
    const f = rig();
    await f.background("make", REAL, undefined)();
    await f.foreground("true")();
    await expect(
      f.call("bash_watch", { taskId: "x", timeoutMs: 1 }, { messageID: "msg_other" }),
    ).rejects.toThrow(NOT_FOUND);
  });

  test("does not take a task of a different session with the same message ID", async () => {
    const f = rig();
    await f.background("make", REAL)();
    await expect(
      f.call("bash_watch", { taskId: "x", timeoutMs: 1 }, { sessionID: "ses_other" }),
    ).rejects.toThrow(NOT_FOUND);
  });

  test("a cancelled turn ends the wait for the shell call", async () => {
    const f = rig();
    const release = gate();
    const shell = f.background("make", REAL, release.opened)();
    const cancel = new AbortController();
    const watch = f.call("bash_watch", { taskId: "placeholder" }, { signal: cancel.signal });
    await Bun.sleep(60);
    const cancelledAt = performance.now();
    cancel.abort();
    await expect(watch).rejects.toThrow();
    expect(performance.now() - cancelledAt).toBeLessThan(1_000);
    release.open();
    await shell;
    // Longer than the poll of the wait: the cancelled watch must not go on.
    await Bun.sleep(80);
    const asked = f.sends.filter((s) => s.command === "bash_status").map((s) => s.params.task_id);
    expect(asked).toEqual(["placeholder"]);
  });

  test("a user message during the wait for the shell call still ends the watch", async () => {
    const f = rig();
    const release = gate();
    const shell = f.background("make", REAL, release.opened)();
    const watch = f.call("bash_watch", { taskId: "placeholder", timeoutMs: 20_000 });
    await Bun.sleep(60);
    signalSyncWatchAbort("ses_same");
    release.open();
    await shell;
    f.known.set(REAL, "running");
    // The stub would complete the task after 20 ms; keep it running past that.
    setTimeout(() => f.known.set(REAL, "running"), 21);
    expect(await watch).toContain("was interrupted because you sent a message");
  });

  test("an async watch does not clear the user message of a running sync watch", async () => {
    const f = rig();
    f.known.set(OLD, "running");
    const watch = f.call("bash_watch", { taskId: OLD, timeoutMs: 3000 });
    await Bun.sleep(60);
    signalSyncWatchAbort("ses_same");
    await f.call("bash_watch", { taskId: OLD, background: true, pattern: "READY" });
    expect(await watch).toContain("was interrupted because you sent a message");
  });

  test("bash_status shows the task of the same message", async () => {
    const f = rig();
    const release = gate();
    const shell = f.background("make", REAL, release.opened)();
    const status = f.call("bash_status", { taskId: "placeholder" });
    setTimeout(release.open, 60);
    expect(await status).toStartWith(
      `\`placeholder\` is not a task ID that this session knows, so this shows the task that the same message started: ${REAL}\nTask ${REAL}: `,
    );
    await shell;
  });

  test("bash_status extends the limit of a known task only", async () => {
    const f = rig();
    await f.background("make", REAL)();
    await expect(
      f.call("bash_status", { taskId: "placeholder", extend_timeout: 60_000 }),
    ).rejects.toThrow(NOT_FOUND);
    expect(f.sends.some((s) => s.params.task_id === REAL)).toBe(false);
  });

  for (const [name, input] of [
    ["bash_kill", { taskId: "placeholder" }],
    ["bash_write", { taskId: "placeholder", input: "y" }],
  ] as const) {
    test(`${name} never takes the task of the same message`, async () => {
      const f = rig();
      await f.background("make", REAL)();
      await expect(f.call(name, { ...input })).rejects.toThrow("placeholder");
      expect(f.sends.some((s) => s.command === name && s.params.task_id === REAL)).toBe(false);
    });
  }

  test.each([
    "placeholder",
    "bash-latest",
    "<task_id>",
  ])("bash_status still borrows the task of the message for placeholder %s", async (reference) => {
    const f = rig();
    await f.background("make", REAL)();
    const text = await f.call("bash_status", { taskId: reference });
    expect(text).toStartWith(
      `\`${reference}\` is not a task ID that this session knows, so this shows the task that the same message started: ${REAL}\nTask ${REAL}: `,
    );
  });

  test("bash_status answers an expired real ID in a new message at once", async () => {
    for (const reference of [SECOND, crypto.randomUUID()]) {
      const f = rig();
      const startedAt = performance.now();
      await expect(f.call("bash_status", { taskId: reference })).rejects.toThrow(NOT_FOUND);
      expect(performance.now() - startedAt).toBeLessThan(1_000);
      expect(
        f.sends.filter((s) => s.command === "bash_status").map((s) => s.params.task_id),
      ).toEqual([reference]);
    }
  });

  test.each([
    SECOND,
    "bash-0000000000000000",
    "bash-fedcba98765432",
    "0192a64a-1234-7000-8000-000000000001",
  ])("bash_status never answers about another task for real-looking ID %s", async (reference) => {
    const f = rig();
    await f.background("make", REAL)();
    const startedAt = performance.now();
    await expect(f.call("bash_status", { taskId: reference })).rejects.toThrow(
      `background task not found: ${reference}.`,
    );
    expect(performance.now() - startedAt).toBeLessThan(1_000);
    expect(f.sends.filter((s) => s.command === "bash_status").map((s) => s.params.task_id)).toEqual(
      [reference],
    );
  });

  for (const [name, input] of [
    ["bash_kill", {}],
    ["bash_write", { input: "y" }],
  ] as const) {
    test(`${name} never touches another task when given a real-looking ID`, async () => {
      const f = rig();
      await f.background("make", REAL)();
      for (const reference of [SECOND, "0192a64a-1234-7000-8000-000000000001"]) {
        const startedAt = performance.now();
        await expect(f.call(name, { ...input, taskId: reference })).rejects.toThrow(
          `background task not found: ${reference}.`,
        );
        expect(performance.now() - startedAt).toBeLessThan(1_000);
      }
      const actedOn = f.sends.filter((s) => s.command === name).map((s) => s.params.task_id);
      expect(actedOn).toEqual([SECOND, "0192a64a-1234-7000-8000-000000000001"]);
      expect(f.sends.some((s) => s.params.task_id === REAL && s.command !== "bash")).toBe(false);
    });
  }
});
