import {
  type BashStatusWaited,
  type BashWaitPattern,
  BashWatchScan,
  type BridgeRequestOptions,
  carryFolderWaitNote,
  coerceBoolean,
  folderWaitSuffix,
  formatWatchWaited,
  interruptedWatchTail,
  isBridgeTransportTimeout,
  isTerminalStatus,
  maxWatchTimeoutMs,
  parseBashWaitPattern,
  resolveBashTaskId,
  resolveWatchTimeoutMs,
  scanIncompleteText,
  TERMINAL_SCAN_INCOMPLETE_TEXT,
  taskKillDeadlineText,
  taskKillDeadlineWithinHandoffMargin,
  WATCH_EACH_LINE_NEEDS_BACKGROUND,
  WATCH_SYNC_DEFAULTS_DESCRIPTION,
  WATCH_TIMEOUT_PARAM_DESCRIPTION,
  WATCH_UNAVAILABLE_GIVE_UP_MS,
  type WatchCallerRole,
  watchClock,
  watchPollDelayMs,
  watchTimeoutSteer,
  watchUnavailableSteer,
  workerWatchStillRunning,
} from "@cortexkit/aft-bridge";
import type { ToolContext, ToolDefinition } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";
import {
  consumeBgCompletion,
  markBgCompletionDelivered,
  markExplicitControl,
  markTaskWaiting,
  unmarkExplicitControl,
  unmarkTaskWaiting,
} from "../bg-notifications.js";
import { resolveBashConfig } from "../config.js";
import { markLostTask, withMessageTask } from "../message-calls.js";
import { resolveSubagentStatus } from "../shared/subagent-detect.js";
import { clearSyncWatchAbort, isSyncWatchAborted } from "../sync-watch-abort.js";
import type { PluginContext } from "../types.js";
import {
  allowV2WatchWake,
  awaitV2ExecutionSettlement,
  trackV2Watch,
  v2SubagentStopped,
} from "../v2-session-lifecycle.js";
import { callBashBridge, coerceOptionalInt, optionalInt, projectRootFor } from "./_shared.js";
import { bashCompanionRegistered } from "./bash.js";
import { metadataUpdater } from "./metadata.js";

const z = tool.schema;

/**
 * Minimal snapshot used when a watch ends without ever reading task status
 * (the bridge stayed busy past our deadline). Keeps formatWatchResultText from
 * dereferencing an absent snapshot.
 */
function unavailableSnapshot(): Record<string, unknown> {
  return { status: "unknown" };
}
type BashStatusWithWait = Record<string, unknown> & { waited?: BashStatusWaited };

function coerceConfiguredWatchTimeout(
  value: unknown,
  role: WatchCallerRole,
  cap: number,
): number | undefined {
  const maximum = maxWatchTimeoutMs(role, cap);
  try {
    return coerceOptionalInt(value, "timeoutMs", 1, maximum);
  } catch (error) {
    // Only a primary's timeout is bounded by the configured cap.
    if (role === "worker") throw error;
    throw new Error(
      `\`timeoutMs\` must be a whole number from 1 to ${maximum} milliseconds. Omit it if you do not need a specific duration.`,
    );
  }
}

/**
 * The two sentences of the `primary` bash_watch wording that describe async
 * watches, which the plugins implement themselves. The module serves
 * `bash_watch` itself and always waits synchronously, so a runner head's
 * catalog entry leaves them out.
 */
const PRIMARY_ASYNC_WATCH_SENTENCES =
  " The user can interrupt anytime; the wait auto-converts to an async notification. Async (background:true, requires pattern) registers a non-blocking notification and returns immediately — use when you have parallel work or want to end your turn.";

/**
 * Plugins share the same description across roles. Runner presets have
 * separate wording because their watches wait synchronously even though a
 * background command completion can still wake the caller. The polling
 * warning names bash_status only when it is offered.
 */
export function bashWatchDescription(
  role: WatchCallerRole,
  statusRegistered: boolean,
  asyncWatches = true,
): string {
  const noPolling = statusRegistered ? " Never loop bash_status to wait." : "";
  if (role === "worker") {
    const workerPolling = statusRegistered ? ", and never loop bash_status to wait" : "";
    return `Wait for a background bash task to exit or print a pattern; a remote job ID works too. Leave out timeoutMs: the watch waits as long as it can, then says the task is still running. When a background task ends, its result reaches you even if you have ended your turn, so you can also end your turn and let it wake you. Don't report a result before the task finishes${workerPolling}.`;
  }
  const timing = asyncWatches
    ? `Watch a background bash task; a remote job ID works too. ${WATCH_SYNC_DEFAULTS_DESCRIPTION}.`
    : "Watch a background bash task; a remote job ID works too. Use a synchronous watch for a short remaining wait. If it returns while the task is still running, do other work or let the completion notice bring the result; don't poll status.";
  const asyncSentences = asyncWatches ? PRIMARY_ASYNC_WATCH_SENTENCES : "";
  return `${timing} In a main session sync waits are for a short remaining wait on a task; for anything longer, first do the work that doesn't need the result, end the turn only when everything left needs it, and let the completion reminder wake you, or use \`bash({wait:true})\` when the result is needed before anything else.${asyncSentences}${noPolling}`;
}

/** The `pattern` argument's sentence about the sync and async watch modes. */
export const WATCH_PATTERN_MODES_SENTENCE =
  " Optional in sync mode; required with background:true.";

export function createBashWatchTool(ctx: PluginContext): ToolDefinition {
  return {
    description: bashWatchDescription(
      "primary",
      bashCompanionRegistered(ctx.config, "bash_status"),
    ),
    args: {
      taskId: z
        .string()
        .describe(
          "Background task ID returned by bash({ background: true }), or its remote job ID.",
        ),
      pattern: z
        .union([z.string(), z.object({ regex: z.string() })])
        .optional()
        .describe(
          `Substring or regex pattern.${WATCH_PATTERN_MODES_SENTENCE} Sync substring watches keep only the overlap tail needed for boundary matches; sync regex watches use a 64 KB rolling output window.`,
        ),
      background: z
        .boolean()
        .optional()
        .describe(
          "When true, register an async watch and return immediately. Defaults to false (sync wait).",
        ),
      timeoutMs: optionalInt(1, 1800000).describe(WATCH_TIMEOUT_PARAM_DESCRIPTION),
      deliver: z
        .literal("each_line")
        .optional()
        .describe(
          "Async-only: batch every matching complete line, fold consecutive duplicates, and report cap drops with byte offsets.",
        ),
      once: z
        .boolean()
        .optional()
        .describe("Async-only. Defaults true; false keeps the watch sticky until task exit."),
    },
    execute: (args, context) => {
      // Clear a stale flag here, because a message that arrives while the call
      // waits for a shell call must still end the watch. An async watch does not
      // wait, and must not clear the flag of a sync watch that runs now.
      if (!coerceBoolean(args.background)) clearSyncWatchAbort(context.sessionID);
      return withMessageTask("bash_watch", args.taskId as string, context, (taskId, substituted) =>
        runBashWatch(ctx, args, context, taskId, substituted),
      );
    },
  };
}

/** `substituted` is true when the task is not the one the caller named. */
async function runBashWatch(
  ctx: PluginContext,
  args: Record<string, unknown>,
  context: ToolContext,
  reference: string,
  substituted: boolean,
): Promise<string> {
  const taskId = await resolveBashTaskId(reference, (alias) =>
    callBashBridge(ctx, context, "bash_status", { task_id: alias }),
  );
  // Coerce at the boundary: stringified background must enable async mode (coerceBoolean).
  const requestedAsync = coerceBoolean(args.background);
  const waitFor = parseBashWaitPattern(args.pattern);
  const bashCfg = resolveBashConfig(ctx.config);
  // An unknown role (the host lookup failed or was slow) follows the
  // subagent rule, as in the shell tool: an async watch would make a
  // subagent end its turn to hear the result.
  const subagentStatus = await resolveSubagentStatus(
    ctx.client,
    context.sessionID,
    context.directory,
  );
  const subagentForcedSync =
    requestedAsync && subagentStatus !== false && !bashCfg.subagent_background;
  const isSubagent = subagentStatus === true;
  const asyncMode = requestedAsync && !subagentForcedSync;
  if (args.deliver !== undefined && !asyncMode) {
    throw new Error(WATCH_EACH_LINE_NEEDS_BACKGROUND);
  }
  if (args.deliver !== undefined && args.deliver !== "each_line") {
    throw new Error("invalid_request: bash_watch deliver must be each_line");
  }

  if (asyncMode) {
    if (!waitFor) {
      throw new Error(
        "invalid_request: Use auto-reminder; bash_watch without pattern in async mode is redundant",
      );
    }
    const notifyParams: Record<string, unknown> = {
      task_id: taskId,
      once: coerceBoolean(args.once, true),
    };
    if (args.deliver !== undefined) notifyParams.deliver = args.deliver;
    if (waitFor.kind === "regex") notifyParams.regex = waitFor.source;
    else notifyParams.pattern = waitFor.value;
    markExplicitControl(context.sessionID, taskId, false);
    let registered: Record<string, unknown>;
    try {
      registered = await callBashBridge(ctx, context, "bash_notify", notifyParams);
    } catch (err) {
      unmarkExplicitControl(context.sessionID, taskId);
      throw err;
    }
    if (registered.success === false) {
      unmarkExplicitControl(context.sessionID, taskId);
      const code = String(registered.code ?? "invalid_request");
      const message = String(registered.message ?? "bash_notify failed");
      if (code === "too_many_watches") throw new Error(`invalid_request: ${message}`);
      const error = new Error(`${code}: ${message}`);
      // A resolved remote job ID named a known task, whose record is gone now.
      if (taskId !== reference) markLostTask(error);
      throw error;
    }
    await trackV2Watch(ctx, context, taskId, registered.watch_id);
    await metadataUpdater(context)({ taskId, registered: true, watchId: registered.watch_id });
    return `Watch registered: ${registered.watch_id} on task ${taskId}\nA notification will fire when the pattern matches or the task exits.`;
  }

  const syncWaitCap = bashCfg.watch_sync_max_ms;
  const role: WatchCallerRole = isSubagent ? "worker" : "primary";
  // A worker's async request that was turned into a sync wait keeps the
  // async request's meaning, "tell me when it's done", so it waits like any
  // worker watch without a timeout: up to the worker wait limit.
  const effectiveWaitMs = subagentForcedSync
    ? bashCfg.worker_wait_max_ms
    : resolveWatchTimeoutMs(
        coerceConfiguredWatchTimeout(args.timeoutMs, role, syncWaitCap),
        role,
        syncWaitCap,
        bashCfg.worker_wait_max_ms,
      );
  const data = await waitForBashStatus(
    ctx,
    context,
    taskId,
    undefined,
    waitFor,
    effectiveWaitMs,
    role,
    substituted,
  );
  // The stop handler treats an unknown role as a subagent, so the stop
  // check here must too.
  const maybeSubagent = subagentStatus !== false;
  if (maybeSubagent && context.abort.aborted)
    await awaitV2ExecutionSettlement(ctx.client, context.sessionID);
  const stopped = maybeSubagent && v2SubagentStopped(ctx.client, context.sessionID);
  if (stopped && data.waited?.reason === "user_message") data.waited.reason = "aborted";
  const waited = data.waited;
  // User-message abort: the sync wait was interrupted because the user
  // sent a message. Auto-register the equivalent async watch so the
  // notification still arrives, and return text explaining the conversion.
  if (waited?.reason === "user_message") {
    const convertedText = await convertToAsyncWatchOnAbort(
      ctx,
      context,
      taskId,
      waitFor,
      coerceBoolean(args.once, true),
      waited.elapsed_ms,
      role,
    );
    await metadataUpdater(context)({
      taskId,
      status: data.status,
      waited,
      convertedToAsync: true,
    });
    return withKillDeadline(convertedText, data, role);
  }
  if (waited)
    await metadataUpdater(context)({ taskId, status: data.status, waited, effectiveWaitMs });
  const text = formatWatchResultText(
    taskId,
    data,
    waited,
    role,
    syncWaitCap,
    waitFor !== undefined,
  );
  return (
    withKillDeadline(text, data, role) + folderWaitSuffix(data, !isTerminalStatus(data.status))
  );
}

/**
 * When a sync bash_watch wait is aborted because the user sent a message,
 * auto-register the equivalent async watch so the notification still arrives.
 * If the original sync watch had a pattern, register an async watch with the
 * same pattern. If it had no pattern (exit-only), the auto-reminder system
 * already handles exit notifications, so just return the conversion message.
 */
async function convertToAsyncWatchOnAbort(
  ctx: PluginContext,
  context: ToolContext,
  taskId: string,
  waitFor: BashWaitPattern | undefined,
  once: boolean,
  elapsedMs: number,
  role: WatchCallerRole,
): Promise<string> {
  const interrupted = `Sync watch for task ${taskId} was interrupted because you sent a message after ${elapsedMs}ms of waiting. `;
  const reminderFallback = interruptedWatchTail(
    role,
    `The task is still running in the background. A completion reminder will be ` +
      `delivered automatically when the task exits.`,
  );
  // No pattern: the auto-reminder system already handles exit notifications
  // for background tasks, so no explicit watch registration is needed.
  if (!waitFor) {
    allowV2WatchWake(ctx.client, context.sessionID, taskId);
    return (
      interrupted +
      interruptedWatchTail(
        role,
        `The task is still running in the background. A completion reminder will be ` +
          `delivered automatically when the task exits; don't poll bash_status.`,
      )
    );
  }
  // Register the equivalent async watch so the pattern/exit notification
  // still arrives. Reuse the same registration path as the explicit async mode.
  const notifyParams: Record<string, unknown> = {
    task_id: taskId,
    once,
  };
  if (waitFor.kind === "regex") notifyParams.regex = waitFor.source;
  else notifyParams.pattern = waitFor.value;
  markExplicitControl(context.sessionID, taskId, false);
  try {
    const registered = await callBashBridge(ctx, context, "bash_notify", notifyParams);
    if (registered.success === false) {
      unmarkExplicitControl(context.sessionID, taskId);
      // Registration failed — fall back to the auto-reminder path.
      return (
        interrupted +
        `Auto-registering an async watch failed (${String(registered.message ?? "unknown error")}). ` +
        reminderFallback
      );
    }
    await trackV2Watch(ctx, context, taskId, registered.watch_id);
    return (
      interrupted +
      `The wait has been converted to an async watch (${registered.watch_id}). ` +
      interruptedWatchTail(
        role,
        `A notification will fire when the pattern matches or the task exits.`,
      )
    );
  } catch (err) {
    unmarkExplicitControl(context.sessionID, taskId);
    // Registration failed — fall back to the auto-reminder path.
    return (
      interrupted +
      `Auto-registering an async watch failed (${err instanceof Error ? err.message : String(err)}). ` +
      reminderFallback
    );
  }
}

/**
 * Every watch result also names the task's own kill deadline (or the limit
 * that killed it), kept apart from how long the watch waited.
 */
function withKillDeadline(
  text: string,
  data: Record<string, unknown>,
  role: WatchCallerRole,
): string {
  const deadline = taskKillDeadlineText(data, role);
  return deadline === "" ? text : `${text}\n${deadline}`;
}

function formatWatchResultText(
  taskId: string,
  data: Record<string, unknown>,
  waited: BashStatusWaited | undefined,
  role: WatchCallerRole,
  syncWaitCap: number,
  hasPattern: boolean,
): string {
  const status = data.status as string;
  const exit = typeof data.exit_code === "number" ? ` (exit ${data.exit_code})` : "";
  const dur =
    typeof data.duration_ms === "number" ? ` ${Math.round(data.duration_ms / 1000)}s` : "";
  let text = `Task ${taskId}: ${status}${exit}${dur}`;
  if (waited) {
    const completionOnlyTimeout =
      waited.reason === "timeout" && !hasPattern && !isTerminalStatus(data.status);
    // Only a primary's watch is bounded by the configured cap.
    const notStarted = data.remote_not_started === true;
    const waitedText = formatWatchWaited(
      waited.elapsed_ms,
      waited.limit_ms,
      role === "primary" ? syncWaitCap : undefined,
      completionOnlyTimeout,
      notStarted,
    );
    if (waited.reason === "matched") {
      const stream = waited.match_stream ? ` in ${waited.match_stream}` : "";
      text += `\n${waitedText}; matched ${JSON.stringify(waited.match ?? "")}${stream} at offset ${waited.match_offset ?? 0}.`;
    } else if (waited.reason === "timeout" && isTerminalStatus(data.status)) {
      // The task exited, but the watch ran out of time before it scanned all
      // of the captured output: neither "still running" nor "no match" is true.
      text += `\n${waitedText}; ${hasPattern ? TERMINAL_SCAN_INCOMPLETE_TEXT + scanIncompleteText(waited) : "task already exited."}`;
    } else if (completionOnlyTimeout && role === "primary") {
      text += `\n${waitedText}. Do other work or end your turn; the completion reminder wakes you.`;
    } else if (waited.reason === "timeout" && role === "worker") {
      // A watch deadline is not a failure of the command, and a delegated
      // worker that reads it as one declares a failed result mid-run. Tell it
      // the command is still running, how long it has run and what it last
      // printed, and how to wait again or stop it.
      const separator = completionOnlyTimeout ? "." : "; timeout reached without match. ";
      text += `\n${waitedText}${separator}${workerWatchStillRunning({
        taskId,
        waitedMs: waited.elapsed_ms,
        ranMs: typeof data.duration_ms === "number" ? data.duration_ms : undefined,
        output: data.output_preview as string | undefined,
        completionOnly: completionOnlyTimeout,
        notStarted,
      })}`;
    } else if (waited.reason === "timeout") {
      text += `\n${waitedText}; timeout reached without match. ${watchTimeoutSteer(notStarted)}`;
    } else if (waited.reason === "unavailable") {
      text += `\n${waitedText}; ${watchUnavailableSteer(role)}`;
    } else if (waited.reason === "aborted") {
      text += `\n${waitedText}; the watch was cancelled. The task keeps running.`;
    } else {
      const stat = String(data.status ?? "unknown");
      const e = typeof data.exit_code === "number" ? `, exit ${data.exit_code}` : "";
      text += `\n${waitedText}; task exited (${stat}${e}).${scanIncompleteText(waited)}`;
    }
  }
  const preview = data.output_preview as string | undefined;
  if (preview && status !== "running") {
    text += `\n${preview}`;
  }
  return text;
}

async function bashStatusSnapshot(
  ctx: PluginContext,
  runtime: ToolContext,
  taskId: string,
  outputMode: string | undefined,
  cursor?: BashWatchScan["cursor"],
  options?: BridgeRequestOptions,
): Promise<Record<string, unknown>> {
  const data = await callBashBridge(
    ctx,
    runtime,
    "bash_status",
    {
      task_id: taskId,
      output_mode: outputMode,
      output_offset: cursor?.output,
      stderr_offset: cursor?.stderr,
    },
    options,
  );
  if (data.success === false)
    throw new Error((data.message as string | undefined) ?? "bash_status failed");
  return data;
}

export async function waitForBashStatus(
  ctx: PluginContext,
  runtime: ToolContext,
  taskId: string,
  outputMode: string | undefined,
  waitFor: BashWaitPattern | undefined,
  effectiveWaitMs: number | undefined,
  role: WatchCallerRole,
  keepAbortFlag = false,
): Promise<BashStatusWithWait> {
  // The deadline and reported elapsed time include suspend. Backward wall
  // steps cannot extend the wait; large forward steps count as suspend.
  // An undefined wait ends only on exit, a match, a new message, or an abort.
  const startedAt = watchClock.now();
  const deadline =
    effectiveWaitMs === undefined ? Number.POSITIVE_INFINITY : startedAt + effectiveWaitMs;
  const elapsedMs = () => Math.round(watchClock.now() - startedAt);
  const abortSignal = (runtime as { abort?: AbortSignal }).abort;
  // Sleep until the next poll, never past the deadline. The poll interval
  // grows with the time already waited (watchPollDelayMs).
  const pause = (pastDeadline = false) => {
    const delay = watchPollDelayMs(elapsedMs());
    return watchClock.sleep(
      pastDeadline ? delay : Math.min(delay, Math.max(0, deadline - watchClock.now())),
      abortSignal,
    );
  };
  const waited = (
    reason: BashStatusWaited["reason"],
    extra: Partial<BashStatusWaited> = {},
  ): BashStatusWaited => ({
    reason,
    elapsed_ms: elapsedMs(),
    ...(effectiveWaitMs === undefined ? {} : { limit_ms: effectiveWaitMs }),
    ...extra,
  });
  const scan = waitFor
    ? new BashWatchScan(waitFor, (params) => matchRegexWithBridge(ctx, runtime, params))
    : undefined;
  const bridgeOptions: BridgeRequestOptions = {};
  await scan?.validate();
  // Clear any stale abort flag from a previous turn so it doesn't insta-abort
  // this new wait. A substituted task continues a wait that already did this.
  if (!keepAbortFlag) clearSyncWatchAbort(runtime.sessionID);
  markTaskWaiting(runtime.sessionID, taskId);
  let sawTerminal = false;
  let lastData: Record<string, unknown> | undefined;
  // Start of the current run of status polls that all timed out, if any.
  let busySince: number | undefined;
  try {
    while (true) {
      if (abortSignal?.aborted) {
        return withWaited(lastData ?? unavailableSnapshot(), waited("aborted"));
      }
      let data: Record<string, unknown>;
      try {
        data = await bashStatusSnapshot(
          ctx,
          runtime,
          taskId,
          outputMode,
          scan?.cursor,
          bridgeOptions,
        );
      } catch (err) {
        // A single poll's transport timeout means the bridge is *busy*, not
        // that the task failed — the bridge is kept warm (keepBridgeOnTimeout).
        // Don't abort the whole watch (which surfaces a red "Failed" to the
        // user every poll); honor abort/deadline and otherwise retry. A
        // genuine non-timeout error still propagates.
        if (!isBridgeTransportTimeout(err)) {
          if (lastData !== undefined) markLostTask(err);
          throw err;
        }
        busySince ??= watchClock.now();
        if (isSyncWatchAborted(runtime.sessionID)) {
          return withWaited(lastData ?? unavailableSnapshot(), waited("user_message"));
        }
        // A wait with no deadline still gives up on a bridge that has not
        // answered for WATCH_UNAVAILABLE_GIVE_UP_MS, instead of retrying forever.
        if (
          watchClock.now() >= deadline ||
          watchClock.now() - busySince >= WATCH_UNAVAILABLE_GIVE_UP_MS
        ) {
          return withWaited(lastData ?? unavailableSnapshot(), waited("unavailable"));
        }
        await pause();
        continue;
      }
      busySince = undefined;
      carryFolderWaitNote(data, lastData);
      lastData = data;
      // A cancelled worker tool cannot deliver its inline result. Leave a
      // racing completion unacknowledged for the worker's next resumed turn.
      if (role === "worker" && abortSignal?.aborted) {
        return withWaited(data, waited("aborted"));
      }
      const terminal = isTerminalStatus(data.status);
      const match = await scan?.scan(data);
      if (match) {
        if (terminal) {
          sawTerminal = true;
          consumeBgCompletion(runtime.sessionID, taskId);
          await markBgCompletionDelivered(
            { ctx, directory: projectRootFor(runtime), sessionID: runtime.sessionID },
            taskId,
          );
        }
        return withWaited(data, waited("matched", match));
      }
      // An exited task can still have captured output past this page. Scan
      // it all, within the watch's deadline, before reporting the exit.
      const outputPending = scan?.hasMore === true;
      if (terminal && !outputPending) {
        sawTerminal = true;
        consumeBgCompletion(runtime.sessionID, taskId);
        await markBgCompletionDelivered(
          { ctx, directory: projectRootFor(runtime), sessionID: runtime.sessionID },
          taskId,
        );
        return withWaited(data, waited("exited", scan?.incomplete(true)));
      }
      // User-message abort: if the user sent a message while we were
      // blocking, convert this sync wait to an async watch so the agent's
      // turn ends promptly. The match/exit checks above win over abort —
      // if the task already matched or exited in this iteration, we return
      // that result instead of aborting.
      if (isSyncWatchAborted(runtime.sessionID)) {
        return withWaited(data, waited("user_message"));
      }
      const waitPastDeadline =
        role === "worker" &&
        watchClock.now() >= deadline &&
        taskKillDeadlineWithinHandoffMargin(data);
      if (watchClock.now() >= deadline && !waitPastDeadline) {
        return withWaited(data, waited("timeout", scan?.incomplete(false)));
      }
      if (outputPending) continue;
      await pause(waitPastDeadline);
    }
  } finally {
    if (!sawTerminal) unmarkTaskWaiting(runtime.sessionID, taskId);
  }
}

async function matchRegexWithBridge(
  ctx: PluginContext,
  runtime: ToolContext,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  const result = await callBashBridge(ctx, runtime, "bash_regex_match", params);
  if (result.success === false) {
    const code = String(result.code ?? "invalid_request");
    const message = String(result.message ?? "bash_regex_match failed");
    if (code === "invalid_regex") throw new Error(`invalid_request: invalid_regex: ${message}`);
    throw new Error(`${code}: ${message}`);
  }
  return result;
}

function withWaited(data: Record<string, unknown>, waited: BashStatusWaited): BashStatusWithWait {
  return { ...data, waited };
}
