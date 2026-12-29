import { KeyedListeners } from "./keyed-listeners.js";
import type { AftProjectTransport } from "./transport.js";

const RECENT_TERMINAL_TASKS = 256;
const LOOKUP_TIMEOUT_MS = 1_000;

/** Local completion evidence also covers old or temporarily unreachable daemons. */
export class BashReminderFreshness {
  private readonly terminal = new Set<string>();
  private readonly listeners = new KeyedListeners();

  rememberTerminal(taskId: string): void {
    this.terminal.add(taskId);
    if (this.terminal.size > RECENT_TERMINAL_TASKS) {
      const oldest = this.terminal.values().next().value;
      if (oldest !== undefined) this.terminal.delete(oldest);
    }
    this.listeners.notify(taskId);
  }

  /** Call `listener` at each end report of this task. Returns the function that removes it. */
  onTerminal(taskId: string, listener: () => void): () => void {
    return this.listeners.add(taskId, listener);
  }

  isTerminal(taskId: string): boolean {
    return this.terminal.has(taskId);
  }

  async retainCurrent<T extends { task_id: string }>(
    reminders: readonly T[],
    sessionID: string | undefined,
    bridge: () => Pick<AftProjectTransport, "send">,
  ): Promise<T[]> {
    const ids = new Set<string>();
    for (const { task_id } of reminders) {
      if (!this.terminal.has(task_id)) ids.add(task_id);
    }
    const finished = new Set<string>();
    if (ids.size > 0) {
      let timeout: ReturnType<typeof setTimeout> | undefined;
      try {
        const reply = await Promise.race([
          bridge().send(
            "bash_drain_completions",
            { session_id: sessionID, reminder_task_ids: [...ids] },
            { timeoutMs: LOOKUP_TIMEOUT_MS },
          ),
          new Promise<undefined>((resolve) => {
            timeout = setTimeout(() => resolve(undefined), LOOKUP_TIMEOUT_MS);
            timeout.unref?.();
          }),
        ]);
        if (reply?.success !== false && Array.isArray(reply?.terminal_reminder_task_ids)) {
          for (const id of reply.terminal_reminder_task_ids) {
            if (typeof id !== "string" || !ids.has(id)) continue;
            finished.add(id);
            this.rememberTerminal(id);
          }
        }
      } catch {
        // A failed freshness lookup must not prevent a reminder from being delivered.
      } finally {
        if (timeout) clearTimeout(timeout);
      }
    }
    return reminders.filter(({ task_id }) => !this.terminal.has(task_id) && !finished.has(task_id));
  }
}
