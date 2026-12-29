import { watchClock, watchPollDelayMs } from "./bash-hints.js";
import type { BashReminderFreshness } from "./bash-reminder-freshness.js";
import type { SyncWatchAbortStore } from "./sync-watch-abort.js";

/** Longest time between two status questions of a wait that hears nothing. */
const STATUS_RECHECK_MAX_MS = 10_000;

/** A missed end report delays a wait by at most a fifth of its length so far. */
export function statusRecheckMs(elapsedMs: number): number {
  return Math.min(STATUS_RECHECK_MAX_MS, Math.max(1_000, elapsedMs / 5));
}

/** What a wait without a pattern listens to while it sleeps. */
export interface WatchNews {
  taskId: string;
  sessionID: string | undefined;
  /** The task ends that this session heard of. */
  ends: Pick<BashReminderFreshness, "isTerminal" | "onTerminal"> | undefined;
  messages: Pick<SyncWatchAbortStore, "isSyncWatchAborted" | "onSyncWatchAbort">;
  /** Abort signal of the tool call. */
  signal: AbortSignal | undefined;
}

/**
 * Pause of a bash_watch without a pattern, between two status questions. Only
 * the end of the task matters to such a wait, and AFT reports an end by itself.
 * So the pause ends when that report arrives, when the user sends a message,
 * when the tool call is aborted, or when `remainingMs` is over.
 *
 * A report can miss this session, for example for a task of another session, so
 * the pause is never longer than `statusRecheckMs`.
 */
export async function pauseForWatchNews(
  elapsedMs: number,
  remainingMs: number,
  { taskId, sessionID, ends, messages, signal }: WatchNews,
): Promise<void> {
  // No await between these checks and the listeners: news that arrives between
  // them would be lost.
  if (signal?.aborted || messages.isSyncWatchAborted(sessionID)) return;
  // The status can trail the end report. The wait then asks at the usual pace.
  const ended = ends?.isTerminal(taskId) ?? false;
  const delay = ended ? watchPollDelayMs(elapsedMs) : statusRecheckMs(elapsedMs);
  const news = new AbortController();
  const wake = () => news.abort();
  const stopEnds = ended ? undefined : ends?.onTerminal(taskId, wake);
  const stopMessages = messages.onSyncWatchAbort(sessionID, wake);
  signal?.addEventListener("abort", wake, { once: true });
  try {
    await watchClock.sleep(Math.min(delay, Math.max(0, remainingMs)), news.signal);
  } finally {
    stopEnds?.();
    stopMessages();
    signal?.removeEventListener("abort", wake);
  }
}
