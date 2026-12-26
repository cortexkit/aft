import { expect, test } from "bun:test";
import { SubcTransportPool } from "../subc-transport.js";
import { observeFreshSessionStart } from "../transport.js";
import { TEST_PROJECT_ROOT } from "./subc-test-roots.js";

function makePool(
  reply: Record<string, unknown> | ((name: string) => Record<string, unknown>) = {
    success: true,
    text: "read",
  },
) {
  return new SubcTransportPool({
    connectionFile: "/fake",
    harness: "pi",
    connect: async () => ({
      routeOpen: async () => ({ channel: 1, epoch: 1 }),
      request: async (_route, body) => ({
        structuredContent: {
          text: "",
          ...(typeof reply === "function" ? reply((body as { name: string }).name) : reply),
        },
      }),
      subscribe: () => {
        throw new Error("no background handler is registered");
      },
      closeRouteChannel: async () => undefined,
      close: () => undefined,
    }),
  });
}

test("control: an observed task-free session is reaped after the idle TTL", async () => {
  const pool = makePool();
  try {
    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, "read");
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(1);
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

for (const code of ["task_not_found", "task_erased"]) {
  test(`subc ${code} status misses do not pin idle sessions or discard known work`, async () => {
    const task_id = "known-task";
    const pool = makePool((name) => {
      if (name === "bash") return { success: true, task_id, status: "running" };
      if (name === "bash_watch") return { success: true, task_id, status: "completed" };
      return { success: false, code };
    });
    try {
      observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "misses", "new");
      observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "tracked", "new");
      for (let i = 0; i < 128; i++) {
        const reply = await pool.toolCall(
          TEST_PROJECT_ROOT,
          { sessionID: "misses" },
          "bash_status",
          { task_id: `missing-${i}` },
        );
        expect(reply.code).toBe(code);
      }
      const tracked = (name: string, args: Record<string, unknown>) =>
        pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "tracked" }, name, args);
      await tracked("bash", { command: "echo fake", background: true });
      await tracked("bash_status", { task_id });
      await pool.reapIdleSessions(Date.now() + 24 * 60 * 60_000);
      expect(pool.__retainedSessionCountsForTests()).toMatchObject({ sessions: 1, routes: 1 });
      await tracked("bash_watch", { task_id });
      await pool.reapIdleSessions(Date.now() + 24 * 60 * 60_000);
      expect(pool.__retainedSessionCountsForTests()).toMatchObject({ sessions: 0, routes: 0 });
    } finally {
      await pool.shutdown();
    }
  });
}

test("a delivered foreground bash result does not pin an observed idle session", async () => {
  const pool = makePool({
    success: true,
    text: "ready",
    task_id: "bash-0123456789abcdef",
    status: "completed",
    exit_code: 0,
    output_preview: "ready\n",
  });
  try {
    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, "bash", {
      command: "echo ready",
      background: false,
    });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

test("an empty inline PowerShell result does not pin an observed idle session", async () => {
  const pool = makePool({
    success: true,
    task_id: "task-powershell",
    status: "completed",
    output_preview: "",
  });
  try {
    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    await pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, "powershell", {
      command: "Write-Output ready",
    });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

test("a terminal bash_watch reply settles a tracked background task for idle reaping", async () => {
  const task_id = "task-watched";
  const pool = makePool((name) => ({
    success: true,
    task_id,
    status: name === "bash" ? "running" : "completed",
  }));
  try {
    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    const call = (name: string, args: Record<string, unknown>) =>
      pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, name, args);
    await call("bash", { command: "echo ready", background: true });
    await call("bash_status", { task_id });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(1);
    await call("bash_watch", { task_id });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

test.each([
  ["a detached foreground command", false, "running"],
  ["a fast background launch", true, "completed"],
] as const)("%s stays pinned without inline output until its completion is ACKed", async (_label, background, status) => {
  const task_id = "task-undelivered";
  const pool = makePool((name) => {
    if (name === "bash") return { success: true, task_id, status };
    if (name === "bash_drain_completions")
      return {
        success: true,
        bg_completions: [{ task_id, status: "completed" }],
        pending_matches: [],
      };
    return { success: true, acked_task_ids: [task_id] };
  });
  try {
    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    const call = (name: string, args: Record<string, unknown> = {}) =>
      pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, name, args);
    await call("bash", { command: "echo ready", background });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(1);
    await call("bash_drain_completions");
    await call("bash_ack_completions", { task_ids: [task_id] });
    await pool.reapIdleSessions(Date.now() + 16 * 60_000);
    expect(pool.__retainedSessionCountsForTests().sessions).toBe(0);
  } finally {
    await pool.shutdown();
  }
});

/** A session whose only task has finished, and whose replies the test chooses. */
function finishedTaskSession() {
  const task_id = "task-read-again";
  const page = { success: true, task_id, status: "completed", output_page_text: "ready" };
  const replies: Record<string, Record<string, unknown> | Error> = {
    bash: { success: true, task_id, status: "running" },
    bash_status: page,
    bash_drain_completions: {
      success: true,
      bg_completions: [{ task_id, status: "completed" }],
      pending_matches: [],
    },
    bash_ack_completions: { success: true, acked_task_ids: [task_id] },
    bash_notify: { success: true, watch_id: "watch-1" },
  };
  const pool = makePool((name) => {
    const reply = replies[name];
    if (reply instanceof Error) throw reply;
    return reply ?? {};
  });
  observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
  return {
    pool,
    task_id,
    replies,
    call: (name: string, args: Record<string, unknown> = { task_id }) =>
      pool.toolCall(TEST_PROJECT_ROOT, { sessionID: "fresh" }, name, args),
    counts: async () => {
      await pool.reapIdleSessions(Date.now() + 16 * 60_000);
      const { sessions, routes, subscriptions } = pool.__retainedSessionCountsForTests();
      return { sessions, routes, subscriptions };
    },
  };
}
const RELEASED = { sessions: 0, routes: 0, subscriptions: 0 };

test("a refused bash_notify for a guessed task does not pin the session after the real task is ACKed", async () => {
  const { pool, call, counts, replies, task_id } = finishedTaskSession();
  const registered = replies.bash_notify;
  replies.bash_notify = { success: false, code: "invalid_request", message: "task_not_found" };
  try {
    await call("bash", { command: "echo ready", background: true });
    await call("bash_notify", { task_id, pattern: "ready" });
    expect((await counts()).sessions).toBe(1);

    await call("bash_notify", { task_id: "task-guessed", pattern: "ready" });
    replies.bash_notify = registered;
    await call("bash_notify", { task_id, pattern: "ready" });
    await call("bash_drain_completions", {});
    await call("bash_ack_completions", { task_ids: [task_id] });
    expect(await counts()).toEqual(RELEASED);
  } finally {
    await pool.shutdown();
  }
});

const TASK_COMMANDS = [
  "bash_kill",
  "bash_write",
  "bash_promote",
  "bash_watch",
  "bash_notify",
  "bash_wait_detach",
];

test.each(
  ["task_not_found", "task_erased"].flatMap((code) =>
    TASK_COMMANDS.map((command): [string, string] => [command, code]),
  ),
)("%s answered with %s neither notes a guessed task nor forgets a running one", async (command, code) => {
  const { pool, call, counts, replies, task_id } = finishedTaskSession();
  replies[command] = { success: false, code };
  try {
    await call(command, { task_id: "task-guessed" });
    expect(await counts()).toEqual(RELEASED);

    observeFreshSessionStart(pool, TEST_PROJECT_ROOT, "fresh", "new");
    await call("bash", { command: "echo ready", background: true });
    await call(command, { task_id });
    expect((await counts()).sessions).toBe(1);
  } finally {
    await pool.shutdown();
  }
});

test.each([
  ["invalid_request", "bash_notify: invalid regex: unclosed group"],
  ["too_many_watches", "Too many active watches on task task-read-again (max 8)"],
  ["task_not_adopted", "Another AFT process still owns this task."],
])("a watch refused with %s does not hold the session for a delivered task", async (code, message) => {
  const { pool, call, counts, replies, task_id } = finishedTaskSession();
  replies.bash_notify = { success: false, code, message };
  try {
    await call("bash", { command: "echo ready", background: true });
    await call("bash_notify", { task_id, regex: "(" });
    expect((await counts()).sessions).toBe(1);

    await call("bash_drain_completions", {});
    await call("bash_ack_completions", {});
    await call("bash_notify", { task_id, regex: "(" });
    expect(await counts()).toEqual(RELEASED);
  } finally {
    await pool.shutdown();
  }
});

test("an unknown failure of bash_notify conservatively retains the task", async () => {
  const { pool, call, counts, replies } = finishedTaskSession();
  replies.bash_notify = { success: false, code: "internal_error" };
  try {
    await call("bash_notify", { task_id: "task-unconfirmed", pattern: "ready" });
    expect((await counts()).sessions).toBe(1);
  } finally {
    await pool.shutdown();
  }
});

test("bash_notify without a daemon reply conservatively retains the task", async () => {
  const { pool, call, counts, replies } = finishedTaskSession();
  replies.bash_notify = new Error("connection failed before a reply arrived");
  try {
    await expect(
      call("bash_notify", { task_id: "task-unconfirmed", pattern: "ready" }),
    ).rejects.toThrow("connection failed before a reply arrived");
    expect((await counts()).sessions).toBe(1);
  } finally {
    await pool.shutdown();
  }
});

test("reading a delivered task's output again does not pin an idle session", async () => {
  const { pool, call, counts } = finishedTaskSession();
  try {
    await call("bash", { command: "echo ready", background: true });
    // Read before the confirmation: the result is still owed to the host.
    await call("bash_status");
    expect((await counts()).sessions).toBe(1);
    await call("bash_drain_completions", {});
    await call("bash_ack_completions", {});
    for (let page = 0; page < 3; page++) await call("bash_status");
    expect(await counts()).toEqual(RELEASED);
  } finally {
    await pool.shutdown();
  }
});

test("a delivered task pins its session again for new work or an open watch", async () => {
  const { pool, call, counts, replies, task_id } = finishedTaskSession();
  try {
    await call("bash", { command: "echo ready", background: true });
    await call("bash_drain_completions", {});
    await call("bash_ack_completions", {});

    await call("bash_notify", { task_id, pattern: "ready" });
    await call("bash_status");
    expect((await counts()).sessions).toBe(1);
    await call("bash_ack_completions", {});

    replies.bash_status = { success: true, task_id, status: "running" };
    await call("bash_status");
    replies.bash_status = { success: true, task_id, status: "completed" };
    await call("bash_status");
    expect((await counts()).sessions).toBe(1);
    await call("bash_ack_completions", {});
    expect(await counts()).toEqual(RELEASED);
  } finally {
    await pool.shutdown();
  }
});
