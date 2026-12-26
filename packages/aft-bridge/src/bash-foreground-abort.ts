import { sleep } from "./bash-format.js";

/** Longest one abort request may take before the next one is tried. */
const ATTEMPT_TIMEOUT_MS = 1_000;
/** AFT usually knows a command within moments, so the first seconds ask often. */
const FAST_RETRY_WINDOW_MS = 5_000;
const FAST_RETRY_MS = 25;
const SLOW_RETRY_MS = 500;
/** How many attempts are listed one by one in the report. */
const REPORTED_ATTEMPTS = 20;

type ForegroundAbortOutcome = "killed" | "call_settled" | "timed_out";

export interface ForegroundAbortOptions {
  /** The host's cancellation signal for this one bash call. */
  signal: AbortSignal | undefined;
  /**
   * Send `bash_abort_inflight` for the call's session, which kills the
   * session's commands that a held bash call is waiting for. AFT never lists
   * tasks started in the background there, so they stay alive.
   */
  requestAbort: (transportTimeoutMs: number) => Promise<Record<string, unknown>>;
  /**
   * Stop asking after this long although the call is still held. Leave it out
   * only for a host that waits for the call to return before the session can
   * run another command: the request names a session, not a command, so a late
   * one could kill a command that was started after the cancelled call.
   */
  giveUpAfterMs?: number;
  /** Record how the cancellation ended. */
  report: (message: string, data: Record<string, unknown>) => Promise<void> | void;
}

/**
 * Kill a foreground command when the host cancels its bash call. Call the
 * returned function as soon as the call has settled, whatever its outcome: it
 * removes the listener and ends a cancellation that is still being retried.
 */
export function listenForForegroundAbort(options: ForegroundAbortOptions): () => void {
  const { signal } = options;
  if (!signal) return () => {};

  let fired = false;
  let settled = false;
  const onAbort = () => {
    if (fired) return;
    fired = true;
    void abortUntilKilled(options, () => settled);
  };

  signal.addEventListener("abort", onAbort, { once: true });
  if (signal.aborted) onAbort();
  return () => {
    settled = true;
    signal.removeEventListener("abort", onAbort);
  };
}

/**
 * The host can cancel before AFT has registered the command it is starting. An
 * abort request then finds nothing to kill, so it is repeated until one kills
 * the command or the call ends by itself.
 */
async function abortUntilKilled(
  options: ForegroundAbortOptions,
  callSettled: () => boolean,
): Promise<void> {
  const startedAt = Date.now();
  const deadline = startedAt + (options.giveUpAfterMs ?? Number.POSITIVE_INFINITY);
  // One entry per request, in order: `killed=<n>` for an answer and
  // `error=<message>` for a failed send. Only the first few are kept so that a
  // long wait cannot flood the log.
  const results: string[] = [];
  const record = (result: string) => {
    if (results.length < REPORTED_ATTEMPTS) results.push(result);
  };
  let attempts = 0;
  let lastResponse: Record<string, unknown> | undefined;
  let lastError: string | undefined;
  let outcome: ForegroundAbortOutcome = "timed_out";

  while (Date.now() < deadline) {
    if (callSettled()) {
      outcome = "call_settled";
      break;
    }
    attempts += 1;
    try {
      lastResponse = await options.requestAbort(
        Math.max(1, Math.min(ATTEMPT_TIMEOUT_MS, deadline - Date.now())),
      );
      lastError = undefined;
      record(`killed=${String(lastResponse.killed)}`);
      if (typeof lastResponse.killed === "number" && lastResponse.killed > 0) {
        outcome = "killed";
        break;
      }
    } catch (error) {
      lastError = error instanceof Error ? error.message : String(error);
      record(`error=${lastError}`);
    }

    if (callSettled()) {
      outcome = "call_settled";
      break;
    }
    const now = Date.now();
    if (now >= deadline) break;
    const retryMs = now - startedAt < FAST_RETRY_WINDOW_MS ? FAST_RETRY_MS : SLOW_RETRY_MS;
    await sleep(Math.min(retryMs, deadline - now));
  }

  // Every outcome is reported, not only the timeout. A cancelled call whose
  // task record later lacks `call_aborted` can then be read back as "the abort
  // never ran", "it ran and AFT found nothing to kill", or "the call ended on
  // its own first".
  await options.report(`[bash] foreground abort ${outcome}`, {
    attempts,
    elapsed_ms: Date.now() - startedAt,
    results,
    ...(results.length < attempts ? { results_omitted: attempts - results.length } : {}),
    last_response: lastResponse,
    last_error: lastError,
  });
}
