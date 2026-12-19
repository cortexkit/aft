import { expect, mock, test } from "bun:test";
import { BashReminderFreshness } from "../bash-reminder-freshness.js";

test("bash reminder freshness preserves unknown tasks if lookup fails, but never repeats known terminal tasks", async () => {
  const freshness = new BashReminderFreshness();
  const running = { task_id: "bash-running" };
  const finished = { task_id: "bash-finished" };
  const send = mock(async (_command: string, _params?: Record<string, unknown>) => {
    freshness.rememberTerminal(finished.task_id);
    throw new Error("connection failed");
  });
  expect(
    await freshness.retainCurrent([running, finished, running], "session", () => ({ send })),
  ).toEqual([running, running]);
  expect(send).toHaveBeenCalledTimes(1);
  expect(send.mock.calls[0]?.[1]).toEqual({
    session_id: "session",
    reminder_task_ids: [running.task_id, finished.task_id],
  });
});

test("bash reminder freshness remembers terminal status returned by the daemon", async () => {
  const freshness = new BashReminderFreshness();
  const reminder = { task_id: "bash-finished" };
  const send = mock(async () => ({
    success: true,
    terminal_reminder_task_ids: [reminder.task_id],
  }));
  expect(await freshness.retainCurrent([reminder], "session", () => ({ send }))).toEqual([]);
  expect(await freshness.retainCurrent([reminder], "session", () => ({ send }))).toEqual([]);
  expect(send).toHaveBeenCalledTimes(1);
});
