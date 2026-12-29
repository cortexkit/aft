import {
  type AftProjectTransport,
  BASH_BACKGROUND_TIMEOUT_DESCRIPTION,
  BASH_DESCRIPTION,
  BASH_HOST_FALLBACK_REFUSAL,
  BASH_RETURN_PATHS_DESCRIPTION,
  BASH_RUNON_DESCRIPTION,
  BASH_STATUS_WAIT_PART,
  BASH_WAIT_DESCRIPTION,
  BASH_WRITE_DESCRIPTION_PARTS,
  BashPermissionLoopError,
  type BashStatusWaited,
  type BashWaitPattern,
  BashWatchScan,
  type BridgeRequestOptions,
  bashHostFallbackAskPattern,
  bashToolDescription,
  bashWatchDescriptionParts,
  carryFolderWaitNote,
  classifyBashHostFallbackError,
  coerceBoolean,
  ESCAPE_SANDBOX_DESCRIPTION,
  ESCAPE_SANDBOX_NO_CARD,
  ESCAPE_SANDBOX_UNAVAILABLE,
  folderWaitSuffix,
  formatBashOutputPages,
  formatUnknownPtyExit,
  formatWatchWaited,
  interruptedWatchTail,
  isBridgeTransportTimeout,
  isLiveBackgroundTaskReply,
  isTerminalStatus,
  LONGEST_TIMER_DELAY_MS,
  listenForForegroundAbort,
  maxWatchTimeoutMs,
  maybeAppendConflictsHint,
  maybeAppendGrepSearchHint,
  needsTools,
  parseBashWaitPattern,
  pauseForWatchNews,
  refuseAftModuleOptionWithoutFallback,
  renderDescription,
  resolveBashTaskId,
  resolveWatchTimeoutMs,
  runBashHostFallback,
  runningTaskStatusHint,
  scanIncompleteText,
  TERMINAL_SCAN_INCOMPLETE_TEXT,
  taskKillDeadlineText,
  taskKillDeadlineWithinHandoffMargin,
  toolName,
  WATCH_EACH_LINE_NEEDS_BACKGROUND,
  WATCH_TIMEOUT_PARAM_DESCRIPTION,
  WATCH_UNAVAILABLE_GIVE_UP_MS,
  type WatchCallerRole,
  watchClock,
  watchPollDelayMs,
  watchTimeoutSteer,
  watchUnavailableSteer,
  withBashPermissionLoop,
  workerBackgroundTaskNote,
  workerWatchStillRunning,
} from "@cortexkit/aft-bridge";
import type {
  AgentToolResult,
  ExtensionAPI,
  ExtensionContext,
  Theme,
} from "@earendil-works/pi-coding-agent";
import { Spacer } from "@earendil-works/pi-tui/dist/components/spacer.js";
import { Text } from "@earendil-works/pi-tui/dist/components/text.js";
import { type Component, Container } from "@earendil-works/pi-tui/dist/tui.js";
import { type Static, Type } from "typebox";

import {
  consumeBgCompletion,
  existingBgReminderFreshness,
  markBgCompletionDelivered,
  markExplicitControl,
  markTaskWaiting,
  trackBgTask,
  unmarkExplicitControl,
  unmarkTaskWaiting,
} from "../bg-notifications.js";
import { remoteRunsOffered, resolveBashConfig, toolEnabled } from "../config.js";
import { flushLogs, sessionLog, sessionWarn } from "../logger.js";
import { isNestedToolCall } from "../nested-calls.js";
import { isPiWorkerSession } from "../session-kind.js";
import { clearSyncWatchAbort, isSyncWatchAborted, onSyncWatchAbort } from "../sync-watch-abort.js";
import type { PluginContext } from "../types.js";
import {
  BridgeError,
  bridgeFor,
  callBridge,
  coerceOptionalInt,
  currentOutsideAccessPolicy,
  optionalInt,
  outsideAccessPolicyFor,
  resolveSessionId,
  textResult,
  withHostPermissionGrants,
  withOutsidePermissionOperation,
  withPathAliasPreparation,
} from "./_shared.js";
import { asString, collapsibleResult, type RenderResultOptionsLike } from "./render-helpers.js";
import {
  BASH_OUTPUT_SCHEMA,
  bashFinishedContent,
  bashStartedContent,
  withStructuredContent,
} from "./structured-results.js";

/** Only the UI preview is bounded; the final response still carries the complete output. */
export function appendBashStreamTail(previous: string, chunk: string): string {
  const cap = 64 * 1024;
  return (previous + chunk.slice(-cap)).slice(-cap);
}

/**
 * Decide whether a bash_watch caller should be treated as a delegated worker.
 * The classification itself lives in session-kind.ts so bash, bash_watch and
 * extension startup read the same signals.
 */
export function watchCallerRole(
  extCtx: Pick<ExtensionContext, "hasUI"> | undefined,
  env: NodeJS.ProcessEnv = process.env,
): WatchCallerRole {
  return isPiWorkerSession(extCtx, env) ? "worker" : "primary";
}

function coerceConfiguredWatchTimeout(
  value: unknown,
  role: WatchCallerRole,
  cap: number,
): number | undefined {
  const maximum = maxWatchTimeoutMs(role, cap);
  try {
    return coerceOptionalInt(value, "timeout_ms", 1, maximum);
  } catch (error) {
    // Only a primary's timeout is bounded by the configured cap.
    if (role === "worker") throw error;
    throw new Error(
      `\`timeout_ms\` must be a whole number from 1 to ${maximum} milliseconds. Omit it if you do not need a specific duration.`,
    );
  }
}

// Test-only override for the foreground wait window. Production resolves the
// window from config (floored at 5000ms), but bun caps each test at 5000ms, so
// promotion tests need a sub-floor window to exercise the promote path
// deterministically. Mirrors the Rust `AFT_CALLGRAPH_BUILD_WAIT_MS` test seam.
// Never set outside tests.
function resolveForegroundWaitMs(configured: number): number {
  const override = process.env.AFT_TEST_FOREGROUND_WAIT_MS;
  if (override !== undefined) {
    const parsed = Number(override);
    if (Number.isFinite(parsed) && parsed >= 0) return parsed;
  }
  return configured;
}
// Baseline bridge transport budget for bash-family control calls. The main
// orchestrated bash tool overrides this per request because Rust may hold the
// final response until the foreground wait window or hard-kill cap elapses.
const BASH_TRANSPORT_TIMEOUT_MS = 30_000;
const BASH_SECRET_HOST_FALLBACK_REFUSAL =
  "Secret placeholder commands need AFT's shell; Pi's built-in shell cannot run them.";
const DEFAULT_HARD_TIMEOUT_MS = 30 * 60 * 1000;
// The margin gives Rust time to promote or finalize the task and deliver the
// final response after the server's foreground wait window or hard kill timeout.
const BASH_TRANSPORT_MARGIN_MS = 10_000;
// Mirrors Rust's REMOTE_INPUT_CAPTURE_WAIT: runon launch replies may wait for capture.
const REMOTE_INPUT_CAPTURE_WAIT_MS = 60_000;

function orchestratedTransportTimeoutMs(
  blockToCompletion: boolean,
  wait: boolean,
  effectiveTimeout: number | undefined,
  foregroundWaitMs: number,
  workerWaitMaxMs?: number,
  runon = false,
): number {
  const blocking = blockToCompletion || wait;
  let waitBudget = blocking ? (effectiveTimeout ?? DEFAULT_HARD_TIMEOUT_MS) : foregroundWaitMs;
  // AFT returns every blocking call at bash.worker_wait_max_ms, even if
  // renewing the default kill deadline lets the command run longer.
  if (blocking && workerWaitMaxMs !== undefined) {
    waitBudget = Math.min(effectiveTimeout ?? workerWaitMaxMs, workerWaitMaxMs);
  }
  if (runon) {
    // Capture shares the command timeout, but can outlast the foreground window.
    const captureBudget = Math.min(
      effectiveTimeout ?? REMOTE_INPUT_CAPTURE_WAIT_MS,
      REMOTE_INPUT_CAPTURE_WAIT_MS,
      blocking ? (workerWaitMaxMs ?? REMOTE_INPUT_CAPTURE_WAIT_MS) : REMOTE_INPUT_CAPTURE_WAIT_MS,
    );
    waitBudget = Math.max(waitBudget, captureBudget);
  }
  // A configured limit can exceed what a JavaScript timer accepts.
  return Math.min(waitBudget + BASH_TRANSPORT_MARGIN_MS, LONGEST_TIMER_DELAY_MS);
}

// Background task completion metadata shape (from Track D)
interface BgCompletion {
  task_id: string;
  status: "completed" | "failed" | "cancelled";
  exit_code?: number;
  remote_result_warning?: string;
  command?: string;
}

// BashSpawnHook type — Pi's extension point for modifying bash execution
interface BashSpawnContext {
  command: string;
  cwd?: string;
  env?: Record<string, string>;
}

type BashSpawnHook = (ctx: BashSpawnContext) => BashSpawnContext | Promise<BashSpawnContext>;

const BashBaseParams = {
  command: Type.String({
    description: "Shell command to execute. Supports pipes, redirections, and shell syntax.",
  }),
  timeout: optionalInt(1, Number.MAX_SAFE_INTEGER, "Hard kill timeout in milliseconds"),
  workdir: Type.Optional(
    Type.String({
      description:
        "Working directory for command execution. Relative paths resolve against the project root. Defaults to the current session's working directory.",
    }),
  ),
  description: Type.Optional(
    Type.String({
      description: BASH_DESCRIPTION,
    }),
  ),
};

const BashBackgroundTimeoutParam = {
  timeout: optionalInt(1, Number.MAX_SAFE_INTEGER, BASH_BACKGROUND_TIMEOUT_DESCRIPTION),
};

const BashWaitParam = {
  wait: Type.Optional(Type.Boolean({ description: BASH_WAIT_DESCRIPTION })),
};

const BashEscapeParam = {
  escape_sandbox: Type.Optional(Type.String({ description: ESCAPE_SANDBOX_DESCRIPTION })),
};

const BashBackgroundFlagParam = {
  background: Type.Optional(
    Type.Boolean({
      description:
        "Spawn command in background and return immediately with a task_id. Use bash_watch to wait for completion or output patterns; bash_status for a one-shot snapshot only. Use bash_kill to terminate. Ideal for long-running tasks like builds or dev servers.",
    }),
  ),
};

const BashCompressionParam = {
  compressed: Type.Optional(
    Type.Boolean({
      description:
        "Compress output by removing ANSI codes, carriage returns, and excessive blank lines. Default: true. Set to false for raw terminal output including color codes.",
    }),
  ),
};

const BashPtyParams = {
  pty: Type.Optional(
    Type.Boolean({
      description:
        'Spawn the command in a real PTY for interactive programs. Implies background: true automatically. Inspect with bash_status({ task_id, output_mode: "screen" }) and send input with bash_write.',
    }),
  ),
  ptyRows: optionalInt(1, 60, "PTY terminal height in rows (minimum 1, maximum 60)"),
  ptyCols: optionalInt(1, 140, "PTY terminal width in columns (minimum 1, maximum 140)"),
};

const BashRunonParam = {
  runon: Type.Optional(Type.String({ description: BASH_RUNON_DESCRIPTION })),
  return_paths: Type.Optional(
    Type.Array(Type.String(), { maxItems: 64, description: BASH_RETURN_PATHS_DESCRIPTION }),
  ),
};

const BASH_LOCAL_SECRET_DESCRIPTION =
  "Commands that ask for a password or key (sudo, ssh, git over HTTPS) get it only after the user approves each use on their phone or desktop. The secret never enters the shell or its output. Put sudo as a plain word at the start of the command, with literal arguments; the shell cannot build a sudo command from variables or substitutions.";

const BashSudoParam = {
  sudo: Type.Optional(
    Type.Object(
      {
        purpose: Type.String({
          maxLength: 512,
          description: "What the command does, in one sentence.",
        }),
        expects: Type.String({
          maxLength: 512,
          description: "What you expect to happen when it succeeds.",
        }),
        undoable: Type.Union([Type.Literal("yes"), Type.Literal("no"), Type.Literal("unknown")], {
          description: "Whether the change can be undone.",
        }),
      },
      {
        additionalProperties: false,
        description:
          "Required when `command` runs sudo. The person approving sees these words as yours, next to the exact command.",
      },
    ),
  ),
};

/** The full argument set, used for the parameter types `execute` receives. */
const BashParams = Type.Object({
  ...BashBaseParams,
  ...BashEscapeParam,
  ...BashWaitParam,
  ...BashBackgroundFlagParam,
  ...BashCompressionParam,
  ...BashPtyParams,
  ...BashRunonParam,
  ...BashSudoParam,
});

/**
 * The argument set a model is shown: each optional argument exists only while
 * the feature it controls is on, so no knob that does nothing is offered.
 * `wait`, `background` and the PTY arguments need `bash.background`,
 * `compressed` needs `bash.compress`, and `escape_sandbox` needs a non-Off head
 * sandbox and a daemon to file the approval card. `runon` is only offered for Bash when
 * remote execution is available.
 * A stale escape request is refused without running the command.
 */
function bashParamsForConfig(
  features: {
    background: boolean;
    compress: boolean;
    escapeSandbox: boolean;
    subagentBackground: boolean;
    runon?: boolean;
    localSecrets?: boolean;
  },
  companions: RegisteredCompanions,
  isPowerShell: boolean,
): typeof BashParams {
  return Type.Object({
    ...BashBaseParams,
    ...(isPowerShell ? {} : { description: Type.String({ description: BASH_DESCRIPTION }) }),
    // Replaces the base `timeout` in place (the key keeps its position).
    ...(features.background ? BashBackgroundTimeoutParam : {}),
    ...(features.escapeSandbox ? BashEscapeParam : {}),
    ...(features.background ? BashWaitParam : {}),
    ...(features.background
      ? {
          background: Type.Optional(
            Type.Boolean({ description: backgroundParamDescription(companions) }),
          ),
        }
      : {}),
    ...(features.compress ? BashCompressionParam : {}),
    ...(features.background
      ? {
          ...BashPtyParams,
          pty: Type.Optional(
            Type.Boolean({
              description: ptyParamDescription(companions, features.subagentBackground),
            }),
          ),
        }
      : {}),
    ...(features.runon ? BashRunonParam : {}),
    ...(features.localSecrets ? BashSudoParam : {}),
  }) as unknown as typeof BashParams;
}

/** Which bash companions the model can call; descriptions name only these. */
interface RegisteredCompanions {
  status: boolean;
  watch: boolean;
  write: boolean;
  kill: boolean;
}

/**
 * Whether a bash companion tool is registered for this configuration: it
 * needs `bash.background` and must not be in `disabled_tools`.
 */
export function bashCompanionRegistered(
  config: PluginContext["config"],
  companion: "bash_status" | "bash_watch" | "bash_write" | "bash_kill",
): boolean {
  return resolveBashConfig(config).background && toolEnabled(config, companion);
}

function registeredCompanions(config: PluginContext["config"]): RegisteredCompanions {
  return {
    status: bashCompanionRegistered(config, "bash_status"),
    watch: bashCompanionRegistered(config, "bash_watch"),
    write: bashCompanionRegistered(config, "bash_write"),
    kill: bashCompanionRegistered(config, "bash_kill"),
  };
}

function backgroundParamDescription(c: RegisteredCompanions): string {
  let controls = "";
  if (c.watch) {
    controls += ` Use bash_watch to wait for completion or output patterns${c.status ? "; bash_status for a one-shot snapshot only." : "."}`;
  } else if (c.status) {
    controls += " Use bash_status for a one-shot snapshot.";
  }
  if (c.kill) controls += " Use bash_kill to terminate.";
  return `Spawn command in background and return immediately with a task_id.${controls} Ideal for long-running tasks like builds or dev servers. A background task with no timeout is killed after 30 minutes; pass a longer timeout for long jobs.`;
}

/**
 * A PTY session only exists as a background task, so with
 * `bash.subagent_background: false` worker sessions refuse `pty: true`; the
 * description says so only in that configuration.
 */
function ptyParamDescription(c: RegisteredCompanions, subagentBackground: boolean): string {
  let drive = "";
  if (c.status && c.write) {
    drive =
      ' Inspect with bash_status({ task_id, output_mode: "screen" }) and send input with bash_write.';
  } else if (c.status) {
    drive = ' Inspect with bash_status({ task_id, output_mode: "screen" }).';
  } else if (c.write) {
    drive = " Send input with bash_write.";
  }
  const workers = subagentBackground
    ? ""
    : " Unavailable to delegated sessions here; run the command without a PTY.";
  return `Spawn the command in a real PTY for interactive programs. Implies background: true automatically.${workers}${drive}`;
}

function nativeSandboxEnabled(config: PluginContext["config"]): boolean {
  const profile = config.sandbox?.profile?.head;
  return (
    (process.platform === "darwin" || process.platform === "linux") &&
    profile !== undefined &&
    profile !== "off"
  );
}

// Pi re-registers bash when the live remote-run gate changes. Keep the
// session's original escape schema even if that reload also changes its level.
const escapeSchemaBySession = new WeakMap<PluginContext, boolean>();

const BashTaskParams = Type.Object({
  task_id: Type.String({
    description:
      "Background bash task id returned by bash({ background: true }), or its remote job ID.",
  }),
});

const BashStatusParams = Type.Object({
  extend_timeout: Type.Optional(
    Type.Integer({
      minimum: 1,
      maximum: Number.MAX_SAFE_INTEGER,
      description:
        "Add this many milliseconds to the running task's kill limit. Local commands only; a build-server job's limit is fixed and doesn't count waiting in the queue.",
    }),
  ),
  output_offset: Type.Optional(
    Type.Integer({
      minimum: 0,
      maximum: Number.MAX_SAFE_INTEGER,
      description:
        "Read a bounded stdout/PTY byte page from this offset; returns masked text and the next byte offset.",
    }),
  ),
  stderr_offset: Type.Optional(
    Type.Integer({
      minimum: 0,
      maximum: Number.MAX_SAFE_INTEGER,
      description:
        "Read a bounded stderr byte page from this offset; returns masked text and the next byte offset.",
    }),
  ),
  task_id: Type.String({
    description:
      "Background bash task id returned by bash({ background: true }), or its remote job ID.",
  }),
  output_mode: Type.Optional(
    Type.Union([Type.Literal("screen"), Type.Literal("raw"), Type.Literal("both")], {
      description:
        "For a PTY task: `screen` (the default), `raw` or `both`. For any other running command, `raw` without offsets shows the latest 8 KiB of its output, with credentials masked.",
    }),
  ),
});

const BashWatchParams = Type.Object({
  task_id: Type.String({
    description:
      "Background bash task id returned by bash({ background: true }), or its remote job ID.",
  }),
  pattern: Type.Optional(Type.Union([Type.String(), Type.Object({ regex: Type.String() })])),
  background: Type.Optional(Type.Boolean()),
  timeout_ms: optionalInt(1, 1800000, WATCH_TIMEOUT_PARAM_DESCRIPTION),
  deliver: Type.Optional(
    Type.Literal("each_line", {
      description:
        "Async-only: batch every matching complete line, fold consecutive duplicates, and report cap drops with byte offsets.",
    }),
  ),
  once: Type.Optional(Type.Boolean()),
});

const BashWriteParams = Type.Object({
  task_id: Type.String({
    description: "Background PTY task id returned by bash({ pty: true, background: true }).",
  }),
  // input accepts either a plain string (verbatim bytes) or a sequence array
  // mixing strings (text) with { key: "<name>" } objects (named control keys).
  // Rust validates each item; unknown key names return invalid_request.
  input: Type.Union(
    [
      Type.String(),
      Type.Array(
        Type.Union([
          Type.String(),
          Type.Object({
            key: Type.String({
              description:
                "Named control key, e.g. 'esc', 'enter', 'up', 'ctrl-c'. Case-insensitive.",
            }),
          }),
        ]),
      ),
    ],
    {
      description:
        "Either a string of verbatim bytes (e.g. 'print(1)\\n') OR an array mixing strings " +
        "and { key: '<name>' } objects for atomic text+key sequences. " +
        "Example: [ 'iHello', { key: 'esc' }, ':wq', { key: 'enter' } ]. " +
        "Allowed key names: enter, return, tab, space, backspace, esc, escape, up, down, " +
        "left, right, home, end, page-up, page-down, delete, insert, f1..f12, ctrl-a..ctrl-z.",
    },
  ),
});

interface BashDetails {
  _bash_changed_files?: import("@cortexkit/aft-bridge").BashChangedFiles;
  exit_code?: number;
  remote_result_warning?: string;
  duration_ms?: number;
  truncated?: boolean;
  output_path?: string;
  task_id?: string;
  bg_completions?: BgCompletion[];
}

/**
 * Minimal snapshot used when a watch ends without ever reading task status
 * (the bridge stayed busy past our deadline). Keeps the formatter from
 * dereferencing an absent snapshot.
 */
function unavailableSnapshot(): Record<string, unknown> {
  return { status: "unknown" };
}

interface BashStatusDetails {
  success: boolean;
  status: string;
  exit_code?: number;
  duration_ms?: number;
  output_preview?: string;
  running_output_preview?: string;
  output_incomplete?: boolean;
  remote_result_warning?: string;
  status_reason?: string;
  command?: string;
  mode?: string;
  output_path?: string;
  pty_rows?: number;
  pty_cols?: number;
  pty_screen?: string;
  pty_raw?: string;
  live_descendants?: import("@cortexkit/aft-bridge").LiveDescendant[] | null;
  live_descendants_omitted?: number;
  live_descendants_unavailable?: import("@cortexkit/aft-bridge").LiveDescendantsUnavailable;
  live_descendants_summary?: string;
  /** Text note saying which phase a still-running remote task has reached on the build server. */
  remote_phase_note?: string;
  /** Set while AFT has seen no sign that a remote task's command started. */
  remote_not_started?: boolean;
  /** Whether the files of a remote task that is not accepted yet may change. */
  remote_input_advice?: string;
  /** The build server's assigned job ID, present after it accepts a remote task. */
  remote_job_id?: string;
  waited?: BashStatusWaited;
}

interface BashWriteDetails {
  success: boolean;
  bytes_written?: number;
}

interface BashKillDetails {
  success: boolean;
  status: string;
  kill_signaled?: boolean;
  kill_reached?: number;
  remote_cancel?: string;
}

interface BashWatchDetails extends Record<string, unknown> {}

/** Local shape for Pi's render context — mirrors hoisted.ts pattern. */
interface RenderContextLike {
  lastComponent: Component | undefined;
  isError: boolean;
}

async function callBashBridge(
  bridge: AftProjectTransport,
  command: string,
  params: Record<string, unknown> = {},
  extCtx?: ExtensionContext,
  options?: BridgeRequestOptions,
): Promise<Record<string, unknown>> {
  return await callBridge(bridge, command, params, extCtx, {
    transportTimeoutMs: BASH_TRANSPORT_TIMEOUT_MS,
    ...options,
    keepBridgeOnTimeout: true,
  });
}

function piPowerShellAskText(command: string): string {
  return `PowerShell commands are conservatively approved one at a time because AFT's POSIX shell scanner cannot safely interpret PowerShell syntax.\n\nExact command:\n${command}`;
}

/**
 * The signal that cancels this bash call: the one Pi or OMP passes to the
 * tool, the session's own, or both.
 */
function callCancelSignal(
  signal: AbortSignal | undefined,
  extCtx: ExtensionContext,
): AbortSignal | undefined {
  const sessionSignal = extCtx.signal;
  if (!signal || !sessionSignal || signal === sessionSignal) return signal ?? sessionSignal;
  return AbortSignal.any([signal, sessionSignal]);
}

/**
 * What stopping a cancelled call's command needs, read before the call starts:
 * the person may cancel by opening another session, and Pi's context then
 * names that one.
 */
interface CancellableCall {
  bridge: AftProjectTransport;
  sessionID: string | undefined;
  directory: string;
}

/**
 * Send a request that stops the command of a cancelled call. `callBridge` sends
 * nothing more for a cancelled call, which would hold back this request too.
 */
function sendForCancelledCall(
  { bridge, sessionID }: CancellableCall,
  command: "bash_abort_inflight" | "bash_kill",
  params: Record<string, unknown>,
  transportTimeoutMs: number,
): Promise<Record<string, unknown>> {
  return bridge.send(
    command,
    { ...params, ...(sessionID ? { session_id: sessionID } : {}) },
    { transportTimeoutMs, keepBridgeOnTimeout: true },
  );
}

/**
 * Stop a foreground command that AFT handed back as a background task although
 * its call was cancelled. Returns the text for the cancelled call, or
 * `undefined` when the command could not be stopped: it then runs on as an
 * ordinary background task.
 */
async function stopCancelledTask(
  ctx: PluginContext,
  call: CancellableCall,
  taskId: string,
): Promise<string | undefined> {
  const { sessionID, directory } = call;
  // The end of this command must not wake the agent the person just stopped.
  markTaskWaiting(sessionID, taskId);
  try {
    const reply = await sendForCancelledCall(
      call,
      "bash_kill",
      { task_id: taskId },
      BASH_TRANSPORT_TIMEOUT_MS,
    );
    if (reply.success === false) throw new Error(String(reply.message ?? "bash_kill failed"));
    if (typeof reply.cancel_pending === "string") {
      // The build server has not confirmed the stop, so the job may still run
      // and its end is worth a reminder.
      unmarkTaskWaiting(sessionID, taskId);
      return `The command was cancelled. ${reply.cancel_pending}`;
    }
    await markBgCompletionDelivered({ ctx, directory, sessionID }, taskId);
    return typeof reply.remote_cancel === "string"
      ? `The command was cancelled. ${reply.remote_cancel}`
      : "The command was cancelled and stopped.";
  } catch (error) {
    unmarkTaskWaiting(sessionID, taskId);
    sessionWarn(
      sessionID ?? "",
      `[bash] could not stop cancelled task ${taskId}: ${error instanceof Error ? error.message : String(error)}`,
    );
    return undefined;
  }
}

/**
 * Wait for a script's bash task to finish after AFT handed it back still
 * running, then return its terminal status with the structured output. The
 * wait marks the task as consumed so its completion is not also announced to
 * the model. Returns `undefined` when the call is cancelled first; the caller
 * then has to stop the task.
 */
async function waitForNestedBash(
  ctx: PluginContext,
  bridge: AftProjectTransport,
  extCtx: ExtensionContext,
  taskId: string,
  signal: AbortSignal | undefined,
): Promise<Record<string, unknown> | undefined> {
  const sessionID = resolveSessionId(extCtx);
  markTaskWaiting(sessionID, taskId);
  const startedAt = watchClock.now();
  try {
    for (;;) {
      if (signal?.aborted) {
        unmarkTaskWaiting(sessionID, taskId);
        return undefined;
      }
      const status = await callBashBridge(
        bridge,
        "bash_status",
        { task_id: taskId, structured_output: true },
        extCtx,
      );
      if (isTerminalStatus(status.status)) {
        await markBgCompletionDelivered({ ctx, directory: extCtx.cwd, sessionID }, taskId);
        return status;
      }
      await watchClock.sleep(watchPollDelayMs(Math.round(watchClock.now() - startedAt)), signal);
    }
  } catch (error) {
    unmarkTaskWaiting(sessionID, taskId);
    // A cancellation also refuses a status request that is about to be sent.
    if (signal?.aborted) return undefined;
    throw error;
  }
}

async function callBashWithPermissionLoop(
  bridge: AftProjectTransport,
  params: Record<string, unknown>,
  extCtx: ExtensionContext,
  options?: BridgeRequestOptions,
  bridgeCommand = "bash",
): Promise<Record<string, unknown>> {
  try {
    return await withBashPermissionLoop({
      operation: bridgeCommand,
      request: async (granted) => {
        try {
          return await callBashBridge(
            bridge,
            bridgeCommand,
            withHostPermissionGrants(params, granted),
            extCtx,
            options,
          );
        } catch (error) {
          if (!(error instanceof BridgeError)) {
            if (error instanceof Error && error.message.includes("permission_required")) {
              throw new Error("Permission ask reached Pi adapter — this is a bug.");
            }
            throw error;
          }
          if (error.code !== "permission_required") throw error;
          return error.response ?? { success: false, code: "permission_required" };
        }
      },
      approve: async (asks) => {
        if (!extCtx.hasUI || typeof extCtx.ui?.confirm !== "function") {
          throw new BridgeError(
            "Permission denied: command approval requires an interactive UI.",
            "permission_denied",
          );
        }
        for (const _ask of asks) {
          if (bridgeCommand !== "powershell") {
            throw new Error("Permission ask reached Pi adapter — this is a bug.");
          }
          const approved = await extCtx.ui.confirm(
            "Allow PowerShell command?",
            piPowerShellAskText(String(params.command ?? "")),
            { signal: extCtx.signal },
          );
          if (!approved) {
            throw new BridgeError(
              "Permission denied: PowerShell command was denied.",
              "permission_denied",
            );
          }
        }
      },
    });
  } catch (error) {
    if (error instanceof BashPermissionLoopError && error.cause instanceof BridgeError) {
      throw new BridgeError(error.message, error.cause.code, error.cause.response);
    }
    throw error;
  }
}

/** Truncate output to last N visual lines for terminal width. */
function truncateToVisualLines(text: string, maxLines: number): string {
  const lines = text.split("\n");
  if (lines.length <= maxLines) return text;
  return lines.slice(-maxLines).join("\n");
}

/** Reuse a compatible Text component from last render, or create fresh. */
function reuseText(last: Component | undefined): Text {
  return last instanceof Text ? last : new Text("", 0, 0);
}

/** Reuse a compatible Container from last render, or create fresh. */
function reuseContainer(last: Component | undefined): Container {
  return last instanceof Container ? last : new Container();
}

/** Extract BashSpawnHook from ExtensionAPI if available. */
function getBashSpawnHook(pi: ExtensionAPI): BashSpawnHook | undefined {
  // Pi exposes hooks via getHook() or similar — defensive access
  const api = pi as unknown as {
    getHook?: (name: string) => BashSpawnHook | undefined;
    hooks?: { bashSpawn?: BashSpawnHook };
  };
  if (typeof api.getHook === "function") {
    return api.getHook("bashSpawn");
  }
  return api.hooks?.bashSpawn;
}

/** Register AFT's primary bash tool under either the host or aft_ name. */
export function registerBashTool(
  pi: ExtensionAPI,
  ctx: PluginContext,
  aftSearchRegistered = false,
  registeredName = "bash",
  registerCompanions = true,
  shell: "bash" | "powershell" = "bash",
): void {
  const isPowerShell = shell === "powershell";
  const spawnHook = isPowerShell ? undefined : getBashSpawnHook(pi);
  // Companion names appear in this tool's text only when the model can call them.
  const companions = registeredCompanions(ctx.config);
  const bashCfg = resolveBashConfig(ctx.config);
  // Every command probes the module before fallback. Retain only enough state to
  // clear fallback mode after the first successful module response.
  let hostFallbackActive = false;
  const canFileEscape = () =>
    !isPowerShell &&
    nativeSandboxEnabled(ctx.config) &&
    Boolean(ctx.config.subc?.connection_file?.trim());
  let escapeOffered = false;
  if (!isPowerShell) {
    escapeOffered =
      escapeSchemaBySession.get(ctx) ?? (!isPiWorkerSession(undefined) && canFileEscape());
    escapeSchemaBySession.set(ctx, escapeOffered);
  }
  const remoteRuns = () => !isPowerShell && remoteRunsOffered(ctx.config);
  const localSecrets = () => !isPowerShell && ctx.config.secrets?.local?.enabled === true;
  pi.registerTool<typeof BashParams, BashDetails>({
    name: registeredName,
    label: registeredName,
    get description() {
      const description = bashToolDescription({
        compress: bashCfg.compress,
        background: bashCfg.background,
        powershell: isPowerShell,
        remoteRuns: remoteRuns(),
        search: aftSearchRegistered,
        grep: toolEnabled(ctx.config, "grep"),
        read: toolEnabled(ctx.config, "read"),
        outline: toolEnabled(ctx.config, "aft_outline"),
        zoom: toolEnabled(ctx.config, "aft_zoom"),
        ...companions,
      });
      if (!localSecrets()) return description;
      const beforeSearch = description.lastIndexOf("\n\n");
      return `${description.slice(0, beforeSearch)}\n\n${BASH_LOCAL_SECRET_DESCRIPTION}${description.slice(beforeSearch)}`;
    },
    get parameters() {
      return bashParamsForConfig(
        {
          background: bashCfg.background,
          compress: bashCfg.compress,
          escapeSandbox: escapeOffered,
          subagentBackground: bashCfg.subagent_background,
          runon: remoteRuns(),
          localSecrets: localSecrets(),
        },
        companions,
        isPowerShell,
      );
    },
    outputSchema: BASH_OUTPUT_SCHEMA,
    async execute(toolCallId, params: Static<typeof BashParams>, signal, onUpdate, extCtx) {
      if (params.escape_sandbox !== undefined) {
        if (isPiWorkerSession(extCtx)) throw new Error(ESCAPE_SANDBOX_NO_CARD);
        if (!escapeOffered || !canFileEscape()) throw new Error(ESCAPE_SANDBOX_UNAVAILABLE);
      }
      if (params.runon !== undefined && !remoteRuns()) {
        throw new Error(
          "Remote execution is unavailable for this session. Run locally if appropriate, or ask the person to provide remote build access.",
        );
      }
      const bridge = bridgeFor(ctx, extCtx.cwd);
      const bashCfg = resolveBashConfig(ctx.config);
      const foregroundWaitMs = resolveForegroundWaitMs(bashCfg.foreground_wait_window_ms);
      const backgroundDisabled = !bashCfg.background;
      // ptyRows/ptyCols are silently ignored when pty is false so agents
      // that defensively pass them on normal bash calls don't get stuck in
      // a retry loop. pty: true silently implies background: true (Rust
      // bash.rs handles the auto-promote); we mirror that here so the
      // Pi-side spawn payload also reflects the auto-promotion. When background
      // is disabled these params are omitted from the schema and defensively
      // ignored if a stale caller sends them anyway.
      //
      // `timeout` is the command's hard kill cap in every mode, forwarded
      // unchanged. On the default foreground path a cap shorter than the
      // foreground wait window kills the command before it would be promoted,
      // and the call answers with the timed-out result. Omitting it lets the
      // engine apply its 30-minute default.
      const timeout = coerceOptionalInt(params.timeout, "timeout", 1, Number.MAX_SAFE_INTEGER);
      const ptyRows = backgroundDisabled
        ? undefined
        : coerceOptionalInt(params.ptyRows, "ptyRows", 1, 60);
      const ptyCols = backgroundDisabled
        ? undefined
        : coerceOptionalInt(params.ptyCols, "ptyCols", 1, 140);
      const compressed = coerceBoolean(params.compressed, true);
      // With background off, `wait` is not in the schema and every command
      // already runs to completion. A stale `wait: true` is ignored rather than
      // forwarded: the engine would otherwise make the call detachable on the
      // next user message, which would move it into a background task. The
      // contradiction checks below therefore only fire while background is on.
      const requestedWait = !backgroundDisabled && coerceBoolean(params.wait);
      const rawRequestedPty = coerceBoolean(params.pty);
      const rawRequestedBackground = coerceBoolean(params.background);
      if (requestedWait && rawRequestedPty) {
        throw new Error(
          "wait:true cannot be used with pty:true because PTY sessions run in background.",
        );
      }
      if (requestedWait && rawRequestedBackground) {
        throw new Error("wait:true cannot be used with background:true.");
      }
      // Coerce at the boundary: stringified pty/background flags (coerceBoolean).
      const requestedPty = !backgroundDisabled && rawRequestedPty;
      // With `bash.subagent_background: false` a worker session runs every
      // command to completion, as on OpenCode: a headless or delegated Pi run
      // ends with its turn, so a backgrounded task could never report back.
      const workerForcedForeground = !bashCfg.subagent_background && isPiWorkerSession(extCtx);
      if (workerForcedForeground && requestedPty) {
        // A PTY session only exists as a background task, which this setting
        // rules out; running it in the foreground would just sit on the
        // interactive program until the hard timeout.
        throw new Error(
          "Interactive terminals are unavailable to this delegated session. Run the command without `pty`.",
        );
      }
      const blockToCompletion = backgroundDisabled || requestedWait || workerForcedForeground;
      // A script's bash call (a code-mode script, say) expects a finished
      // result with an exit code, so it runs to completion unless the script
      // explicitly asked for a background task.
      const nested = isNestedToolCall(toolCallId);
      const nestedForeground = nested && !rawRequestedBackground && !requestedPty;
      const runToCompletion = blockToCompletion || nestedForeground;
      const effectiveBackground = !runToCompletion && (rawRequestedBackground || requestedPty);
      const isWorker = isPiWorkerSession(extCtx);
      // AFT hands every blocking call back at bash.worker_wait_max_ms with
      // the command still running. The bridge's reply timeout must allow
      // that wait so it does not lose the handoff reply.
      const workerWaitMaxMs = bashCfg.worker_wait_max_ms;

      // Build spawn context for potential hook modification
      let spawnContext: BashSpawnContext = {
        command: params.command,
        cwd: params.workdir,
      };

      // Apply BashSpawnHook if available (Pi extension point)
      if (spawnHook) {
        try {
          spawnContext = await spawnHook(spawnContext);
        } catch (hookErr) {
          // Hook errors should not silently fail — surface them
          throw new Error(
            `BashSpawnHook failed: ${hookErr instanceof Error ? hookErr.message : String(hookErr)}`,
          );
        }
      }

      const bridgeCommand = spawnContext.command;
      const workdir = spawnContext.cwd ?? params.workdir;

      let streamed = "";
      let usedHostFallback = false;
      let response: Record<string, unknown>;
      // Pi waits for this call to return even after the person cancelled it, so
      // the command has to be killed for the session to come free. A call that
      // is already cancelled here never sends its command, so it needs no abort.
      const cancelSignal = callCancelSignal(signal, extCtx);
      const cancellable = {
        bridge,
        sessionID: resolveSessionId(extCtx),
        directory: extCtx.cwd,
      };
      const stopListeningForAbort =
        effectiveBackground || cancelSignal?.aborted
          ? () => {}
          : listenForForegroundAbort({
              signal: cancelSignal,
              requestAbort: (transportTimeoutMs) =>
                sendForCancelledCall(cancellable, "bash_abort_inflight", {}, transportTimeoutMs),
              // Pi may exit right after a cancelled call, before a buffered
              // log line would be written.
              report: async (message, data) => {
                sessionLog(cancellable.sessionID ?? "", message, data);
                await flushLogs();
              },
            });
      try {
        // Pi registers this tool directly as well as through the funnel, so
        // bind the call's own cancellation signal and outside-access policy
        // here: an outside-access prompt for this call stops on it.
        response = await withOutsidePermissionOperation(
          () =>
            callBashWithPermissionLoop(
              bridge,
              {
                command: bridgeCommand,
                timeout,
                workdir,
                env: spawnContext.env,
                description: params.description,
                background: effectiveBackground,
                notify_on_completion: effectiveBackground,
                compressed,
                pty: requestedPty,
                pty_rows: ptyRows,
                pty_cols: ptyCols,
                foreground_orchestrate: true,
                block_to_completion: runToCompletion,
                wait: requestedWait,
                // The finished reply also carries the combined output for
                // the structured result (see structured-results.ts).
                structured_output: true,
                escape_sandbox: params.escape_sandbox,
                ...(isPowerShell ? { shell: "powershell" } : {}),
                ...(params.runon !== undefined ? { runon: params.runon } : {}),
                // Forwarded like `runon`: the engine refuses it without `runon`.
                ...(params.return_paths !== undefined ? { return_paths: params.return_paths } : {}),
                ...(params.sudo !== undefined ? { sudo: params.sudo } : {}),
              },
              extCtx,
              {
                transportTimeoutMs: orchestratedTransportTimeoutMs(
                  runToCompletion,
                  requestedWait,
                  timeout,
                  foregroundWaitMs,
                  workerWaitMaxMs,
                  params.runon !== undefined,
                ),
                onProgress: ({ text }) => {
                  streamed = appendBashStreamTail(streamed, text);
                  // Stream truncated output to avoid overwhelming the UI
                  const displayText = truncateToVisualLines(streamed, 100);
                  onUpdate?.(bashResult(displayText, { streaming: true }));
                },
              },
              isPowerShell ? "powershell" : "bash",
            ),
          signal,
          // Registered directly (not through the funnel) this call has no
          // policy yet, so take it from the current config.
          currentOutsideAccessPolicy() ?? outsideAccessPolicyFor(ctx),
        ).finally(stopListeningForAbort);
      } catch (error) {
        const fallbackCause = classifyBashHostFallbackError(error);
        if (fallbackCause === undefined) throw error;
        if (params.command.includes("{{ck-secret:") || bridgeCommand.includes("{{ck-secret:")) {
          throw new Error(BASH_SECRET_HOST_FALLBACK_REFUSAL);
        }
        if (params.sudo !== undefined) {
          throw refuseAftModuleOptionWithoutFallback(error, "sudo", BASH_HOST_FALLBACK_REFUSAL);
        }
        if (params.escape_sandbox !== undefined) {
          throw refuseAftModuleOptionWithoutFallback(
            error,
            "escape_sandbox",
            BASH_HOST_FALLBACK_REFUSAL,
          );
        }
        if (isPowerShell) {
          throw refuseAftModuleOptionWithoutFallback(
            error,
            "PowerShell",
            BASH_HOST_FALLBACK_REFUSAL,
          );
        }
        if (!backgroundDisabled && rawRequestedBackground) {
          throw refuseAftModuleOptionWithoutFallback(
            error,
            "background:true",
            BASH_HOST_FALLBACK_REFUSAL,
          );
        }
        if (requestedPty) {
          throw refuseAftModuleOptionWithoutFallback(error, "pty:true", BASH_HOST_FALLBACK_REFUSAL);
        }
        if (params.runon !== undefined) {
          throw refuseAftModuleOptionWithoutFallback(error, "runon", BASH_HOST_FALLBACK_REFUSAL);
        }
        if (params.return_paths !== undefined) {
          throw refuseAftModuleOptionWithoutFallback(
            error,
            "return_paths",
            BASH_HOST_FALLBACK_REFUSAL,
          );
        }
        if (!bashCfg.host_fallback) throw error;
        if (bashCfg.memory_limit_mib !== undefined) {
          throw refuseAftModuleOptionWithoutFallback(
            error,
            "bash.memory_limit_mib",
            BASH_HOST_FALLBACK_REFUSAL,
          );
        }
        if (!extCtx.hasUI || typeof extCtx.ui?.confirm !== "function") {
          throw new BridgeError(
            "Permission denied: host fallback execution requires an interactive UI.",
            "permission_denied",
          );
        }

        const projectRoot = extCtx.cwd;
        const pattern = bashHostFallbackAskPattern(bridgeCommand, projectRoot, fallbackCause);
        const approved = await extCtx.ui.confirm(
          "AFT unavailable — run command on host?",
          pattern,
          {
            signal: signal ?? extCtx.signal,
          },
        );
        if (!approved) {
          throw new BridgeError(
            "Permission denied: AFT host fallback execution was denied.",
            "permission_denied",
          );
        }
        response = await runBashHostFallback({
          command: bridgeCommand,
          projectRoot,
          timeoutMs: timeout,
          signal: signal ?? extCtx.signal,
          env: spawnContext.env,
        });
        usedHostFallback = true;
        hostFallbackActive = true;
      }

      if (response.success === false) {
        throw new Error((response.message as string | undefined) ?? "bash failed");
      }

      // The normal dispatch above is the foreground recovery probe. Once it
      // succeeds, later results must render without the host-fallback banner.
      if (!usedHostFallback && hostFallbackActive) hostFallbackActive = false;

      const taskId = response.task_id as string | undefined;
      if (isLiveBackgroundTaskReply(response)) {
        // A script's call that reached AFT's blocking-wait limit (or a remote
        // hand-back) is still waited out here, so the script gets the result.
        const finished = nestedForeground
          ? await waitForNestedBash(ctx, bridge, extCtx, response.task_id, cancelSignal)
          : undefined;
        if (finished) {
          return withStructuredContent(
            bashResult(
              [
                finished.remote_result_warning && typeof finished.exit_code === "number"
                  ? `[exit code: ${finished.exit_code}]`
                  : undefined,
                finished.remote_result_warning,
                finished.output_preview,
              ]
                .filter(Boolean)
                .join("\n"),
              {
                exit_code: finished.exit_code as number | undefined,
                remote_result_warning: finished.remote_result_warning as string | undefined,
                duration_ms: finished.duration_ms as number | undefined,
                task_id: response.task_id,
              },
            ),
            bashFinishedContent(finished),
          );
        }
        // Cancelled while AFT was handing the command back, or after that: an
        // abort request no longer finds the command, so stop it by its task ID.
        // A task the agent asked to run in the background is left alone.
        if (!effectiveBackground && cancelSignal?.aborted) {
          const stopped = await stopCancelledTask(ctx, cancellable, response.task_id);
          if (stopped !== undefined) throw new Error(stopped);
        }
        trackBgTask(resolveSessionId(extCtx), response.task_id);
        // The Rust engine words this hand-off text for the caller's role
        // (worker_session, which callBridge adds to every request). It cannot
        // assume the host has bash_watch, so a worker is told here how to
        // wait on the task it now holds.
        const handOff = (response.output as string | undefined) ?? "";
        return withStructuredContent(
          bashResult(
            isWorker ? handOff + workerBackgroundTaskNote(response.task_id, "task_id") : handOff,
            { task_id: response.task_id },
          ),
          bashStartedContent(response.task_id),
        );
      }

      const details: BashDetails = {
        _bash_changed_files: response._bash_changed_files as BashDetails["_bash_changed_files"],
        exit_code: response.exit_code as number | undefined,
        remote_result_warning: response.remote_result_warning as string | undefined,
        duration_ms: response.duration_ms as number | undefined,
        truncated: response.truncated as boolean | undefined,
        output_path: response.output_path as string | undefined,
        task_id: taskId,
      };

      const output = (response.output as string | undefined) ?? "";
      return withStructuredContent(
        bashResult(
          usedHostFallback || isPowerShell
            ? output
            : withBashHints(output, bridgeCommand, aftSearchRegistered, extCtx.cwd, workdir),
          details,
        ),
        bashFinishedContent(response),
      );
    },
    renderCall(args, theme, context) {
      return renderBashCall(asString(args?.command), asString(args?.description), theme, context);
    },
    renderResult(result, options = { expanded: false, isPartial: false }, theme, context) {
      return renderBashResult(result, theme, context, options);
    },
  });

  // Standalone registration remains convenient for direct consumers. The
  // production surface passes false and registers each companion by name.
  if (registerCompanions) registerBashCompanionTools(pi, ctx);
}

/**
 * Register controls for AFT-owned background task IDs. Each companion is an
 * independent registration controlled by its own name in `disabled_tools`;
 * the bash runtime gate is enforced by the engine. All four only act on
 * background tasks, so none is registered while `bash.background` is off.
 */
export function registerBashCompanionTools(
  pi: ExtensionAPI,
  ctx: PluginContext,
  enabled: {
    bashStatus: boolean;
    bashWatch: boolean;
    bashWrite: boolean;
    bashKill: boolean;
  } = { bashStatus: true, bashWatch: true, bashWrite: true, bashKill: true },
): void {
  if (!resolveBashConfig(ctx.config).background) return;
  if (enabled.bashStatus) {
    pi.registerTool<typeof BashStatusParams, BashStatusDetails>(
      withPathAliasPreparation(createBashStatusTool(ctx)),
    );
  }
  if (enabled.bashWatch) {
    pi.registerTool<typeof BashWatchParams, BashWatchDetails>(createBashWatchTool(ctx));
  }
  if (enabled.bashWrite) {
    pi.registerTool<typeof BashWriteParams, BashWriteDetails>(createBashWriteTool(ctx));
  }
  if (enabled.bashKill) {
    pi.registerTool<typeof BashTaskParams, BashKillDetails>(createBashKillTool(ctx));
  }
}

/**
 * Append AFT bash-output hints (conflicts / grep) to a foreground bash result.
 * Pi knows the exact command, so the grep hint is matched against it directly
 * rather than the echoed first output line. Mirrors OpenCode's
 * `tool.execute.after` nudges; only fires on terminal bash output (not
 * background-spawn/promotion messages, which have no real output yet).
 */
function withBashHints(
  output: string,
  command: string,
  aftSearchRegistered: boolean,
  projectRoot: string,
  workdir?: string,
): string {
  return maybeAppendGrepSearchHint(
    maybeAppendConflictsHint(output),
    command,
    aftSearchRegistered,
    projectRoot,
    undefined,
    workdir,
  );
}

export function createBashStatusTool(ctx: PluginContext) {
  return {
    name: "bash_status",
    label: "bash_status",
    description: renderDescription(
      [
        "Snapshot of a background bash task; a remote job ID works too. Returns immediately. Never waits. One look to check on a task is fine — never loop it to wait for completion.",
        BASH_STATUS_WAIT_PART,
      ],
      (name) => (bashCompanionRegistered(ctx.config, "bash_watch") ? name : undefined),
    ),
    promptSnippet: "Inspect a background bash task by task_id",
    parameters: BashStatusParams,
    async execute(
      _toolCallId: string,
      params: Static<typeof BashStatusParams>,
      _signal: AbortSignal | undefined,
      _onUpdate: ((update: AgentToolResult<BashStatusDetails>) => void) | undefined,
      extCtx: ExtensionContext,
    ) {
      const bridge = bridgeFor(ctx, extCtx.cwd);
      // bash_status is snapshot-only. wait_for / exit / timeout_ms moved to
      // bash_watch; if the agent passes them here they're silently ignored
      // at the TypeBox schema layer.
      const paging = params.output_offset !== undefined || params.stderr_offset !== undefined;
      const data = await callBashBridge(
        bridge,
        "bash_status",
        {
          task_id: params.task_id,
          output_mode: params.output_mode,
          output_offset: coerceOptionalInt(
            params.output_offset,
            "output_offset",
            0,
            Number.MAX_SAFE_INTEGER,
          ),
          stderr_offset: coerceOptionalInt(
            params.stderr_offset,
            "stderr_offset",
            0,
            Number.MAX_SAFE_INTEGER,
          ),
          extend_timeout: coerceOptionalInt(
            params.extend_timeout,
            "extend_timeout",
            1,
            Number.MAX_SAFE_INTEGER,
          ),
        },
        extCtx,
      );
      if (data.success === false) throw new Error(String(data.message ?? "bash_status failed"));
      const details = data as unknown as BashStatusDetails;
      const text = paging
        ? formatBashOutputPages(data, false)
        : await formatBashStatus(extCtx, params.task_id, details, params.output_mode, {
            role: watchCallerRole(extCtx),
            capMs: resolveBashConfig(ctx.config).watch_sync_max_ms,
          });
      return bashStatusResult(
        [text, data.folder_wait_note, data.timeout_cleanup_warning, data.timeout_extension]
          .filter((line) => typeof line === "string" && line.length > 0)
          .join("\n"),
        details,
      );
    },
  };
}

export function createBashWatchTool(ctx: PluginContext) {
  return {
    name: "bash_watch",
    label: "bash_watch",
    description: renderDescription(bashWatchDescriptionParts("primary"), (name) =>
      name === "bash_status" && !bashCompanionRegistered(ctx.config, "bash_status")
        ? undefined
        : name,
    ),
    promptSnippet: "Wait for or watch a background bash task",
    parameters: BashWatchParams,
    async execute(
      _toolCallId: string,
      params: Static<typeof BashWatchParams>,
      signal: AbortSignal | undefined,
      _onUpdate: ((update: AgentToolResult<BashWatchDetails>) => void) | undefined,
      extCtx: ExtensionContext,
    ) {
      const bridge = bridgeFor(ctx, extCtx.cwd);
      params = {
        ...params,
        task_id: await resolveBashTaskId(params.task_id, (reference) =>
          callBashBridge(bridge, "bash_status", { task_id: reference }, extCtx),
        ),
      };
      const waitFor = parseBashWaitPattern(params.pattern);
      const bashCfg = resolveBashConfig(ctx.config);
      // A worker that may not background also may not park an async watch it
      // will never be woken by; the watch becomes a sync wait like any worker
      // watch without a timeout, up to the worker wait limit.
      const workerForcedSync =
        coerceBoolean(params.background) &&
        !bashCfg.subagent_background &&
        isPiWorkerSession(extCtx);
      if (params.deliver !== undefined && (!coerceBoolean(params.background) || workerForcedSync)) {
        throw new Error(WATCH_EACH_LINE_NEEDS_BACKGROUND);
      }
      if (params.deliver !== undefined && params.deliver !== "each_line") {
        throw new Error("invalid_request: bash_watch deliver must be each_line");
      }
      // Coerce at the boundary: stringified background must enable async mode (coerceBoolean).
      if (coerceBoolean(params.background) && !workerForcedSync) {
        if (!waitFor) {
          throw new Error(
            "invalid_request: Use auto-reminder; bash_watch without pattern in async mode is redundant",
          );
        }
        const notifyParams: Record<string, unknown> = {
          task_id: params.task_id,
          once: coerceBoolean(params.once, true),
        };
        if (params.deliver !== undefined) notifyParams.deliver = params.deliver;
        if (waitFor.kind === "regex") notifyParams.regex = waitFor.source;
        else notifyParams.pattern = waitFor.value;
        const sessionId = resolveSessionId(extCtx);
        markExplicitControl(sessionId, params.task_id, false);
        let registered: Record<string, unknown>;
        try {
          registered = await callBashBridge(bridge, "bash_notify", notifyParams, extCtx);
        } catch (err) {
          unmarkExplicitControl(sessionId, params.task_id);
          throw err;
        }
        if (registered.success === false) {
          unmarkExplicitControl(sessionId, params.task_id);
          const message = String(registered.message ?? "bash_notify failed");
          throw new Error(`${String(registered.code ?? "invalid_request")}: ${message}`);
        }
        const watchDetails = { registered: true, watchId: registered.watch_id } as BashWatchDetails;
        return textResult(
          `Watch registered: ${registered.watch_id} on task ${params.task_id}\nA notification will fire when the pattern matches or the task exits.`,
          watchDetails,
        );
      }
      const syncWaitCap = bashCfg.watch_sync_max_ms;
      const role = watchCallerRole(extCtx);
      const effectiveWaitMs = workerForcedSync
        ? bashCfg.worker_wait_max_ms
        : resolveWatchTimeoutMs(
            coerceConfiguredWatchTimeout(params.timeout_ms, role, syncWaitCap),
            role,
            syncWaitCap,
            bashCfg.worker_wait_max_ms,
          );
      const data = await waitForBashStatus(
        ctx,
        bridge,
        extCtx,
        params.task_id,
        undefined,
        waitFor,
        true,
        effectiveWaitMs,
        role,
        signal,
      );
      // User-message abort: the sync wait was interrupted because the user
      // sent a message. Auto-register the equivalent async watch so the
      // notification still arrives, and return text explaining the conversion.
      if (data.waited?.reason === "user_message") {
        const convertedText = await convertToAsyncWatchOnAbort(
          bridge,
          extCtx,
          params.task_id,
          waitFor,
          coerceBoolean(params.once, true),
          data.waited.elapsed_ms,
          role,
        );
        return textResult(withKillDeadline(convertedText, data, role), {
          waited: data.waited,
        } as BashWatchDetails);
      }
      const text = await formatBashStatus(
        extCtx,
        params.task_id,
        data as unknown as BashStatusDetails,
        undefined,
        { role, capMs: syncWaitCap, completionOnly: waitFor === undefined },
      );
      const folderWait = folderWaitSuffix(data, !isTerminalStatus(data.status));
      return textResult(withKillDeadline(text, data, role) + folderWait, {
        ...data,
        effectiveWaitMs,
      } as BashWatchDetails);
    },
  };
}

/**
 * When a sync bash_watch wait is aborted because the user sent a message,
 * auto-register the equivalent async watch so the notification still arrives.
 * If the original sync watch had a pattern, register an async watch with the
 * same pattern. If it had no pattern (exit-only), the auto-reminder system
 * already handles exit notifications, so just return the conversion message.
 */
async function convertToAsyncWatchOnAbort(
  bridge: AftProjectTransport,
  extCtx: ExtensionContext,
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
  const sessionId = resolveSessionId(extCtx);
  markExplicitControl(sessionId, taskId, false);
  try {
    const registered = await callBashBridge(bridge, "bash_notify", notifyParams, extCtx);
    if (registered.success === false) {
      unmarkExplicitControl(sessionId, taskId);
      return (
        interrupted +
        `Auto-registering an async watch failed (${String(registered.message ?? "unknown error")}). ` +
        reminderFallback
      );
    }
    return (
      interrupted +
      `The wait has been converted to an async watch (${registered.watch_id}). ` +
      interruptedWatchTail(
        role,
        `A notification will fire when the pattern matches or the task exits.`,
      )
    );
  } catch (err) {
    unmarkExplicitControl(sessionId, taskId);
    return (
      interrupted +
      `Auto-registering an async watch failed (${err instanceof Error ? err.message : String(err)}). ` +
      reminderFallback
    );
  }
}

export function createBashWriteTool(ctx: PluginContext) {
  return {
    name: "bash_write",
    label: "bash_write",
    description: renderDescription(BASH_WRITE_DESCRIPTION_PARTS, (name) =>
      bashCompanionRegistered(ctx.config, "bash_status") ? name : undefined,
    ),
    promptSnippet: "Write keystrokes/input to a PTY bash task",
    parameters: BashWriteParams,
    async execute(
      _toolCallId: string,
      params: Static<typeof BashWriteParams>,
      _signal: AbortSignal | undefined,
      _onUpdate: ((update: AgentToolResult<BashWriteDetails>) => void) | undefined,
      extCtx: ExtensionContext,
    ) {
      const bridge = bridgeFor(ctx, extCtx.cwd);
      const data = await callBashBridge(
        bridge,
        "bash_write",
        { task_id: params.task_id, input: params.input },
        extCtx,
      );
      return textResult(
        JSON.stringify({ bytes_written: data.bytes_written }, null, 2),
        data as unknown as BashWriteDetails,
      );
    },
  };
}

export function createBashKillTool(ctx: PluginContext) {
  return {
    name: "bash_kill",
    label: "bash_kill",
    description: renderDescription(
      [
        "Terminate a running background bash task",
        needsTools("bash", [" spawned with ", toolName("bash"), "({ background: true })"]),
        "; a remote job ID works too.",
      ],
      (name) => (toolEnabled(ctx.config, name) ? name : undefined),
    ),
    promptSnippet: "Kill a background bash task by task_id",
    parameters: BashTaskParams,
    async execute(
      _toolCallId: string,
      params: Static<typeof BashTaskParams>,
      _signal: AbortSignal | undefined,
      _onUpdate: ((update: AgentToolResult<BashKillDetails>) => void) | undefined,
      extCtx: ExtensionContext,
    ) {
      const bridge = bridgeFor(ctx, extCtx.cwd);
      const data = await callBashBridge(bridge, "bash_kill", { task_id: params.task_id }, extCtx);
      if (data.success === false) {
        throw new Error((data.message as string | undefined) ?? "bash_kill failed");
      }
      const details = data as unknown as BashKillDetails;
      const warning = [data.kill_state_warning, data.bot_write_revocation_warning]
        .filter((value) => typeof value === "string")
        .map((value) => `\n${value}`)
        .join("");
      if (typeof data.cancel_pending === "string") {
        return bashKillResult(`${data.cancel_pending}${warning}`, details);
      }
      if (details.kill_signaled === true) {
        return bashKillResult(
          `Task ${params.task_id}: kill_signaled · reached ${details.kill_reached ?? 0} live descendants${warning}`,
          details,
        );
      }
      const cancel = details.remote_cancel ? ` · ${details.remote_cancel}` : "";
      return bashKillResult(
        `Task ${params.task_id}: ${details.status}${cancel}${warning}`,
        details,
      );
    },
  };
}

function bashResult(
  output: string,
  details: Partial<BashDetails> & { streaming?: boolean },
): AgentToolResult<BashDetails> {
  return {
    content: [{ type: "text", text: output }],
    details: {
      exit_code: details.exit_code,
      duration_ms: details.duration_ms,
      truncated: details.truncated,
      output_path: details.output_path,
      task_id: details.task_id,
      bg_completions: details.bg_completions,
      ...(details._bash_changed_files ? { _bash_changed_files: details._bash_changed_files } : {}),
    } as BashDetails,
  };
}

function bashStatusResult(
  output: string,
  details: BashStatusDetails,
): AgentToolResult<BashStatusDetails> {
  return {
    content: [{ type: "text", text: output }],
    details,
  };
}

function bashKillResult(
  output: string,
  details: BashKillDetails,
): AgentToolResult<BashKillDetails> {
  return {
    content: [{ type: "text", text: output }],
    details,
  };
}

async function bashStatusSnapshot(
  bridge: AftProjectTransport,
  extCtx: ExtensionContext,
  taskId: string,
  outputMode: string | undefined,
  options?: BridgeRequestOptions,
  cursor?: BashWatchScan["cursor"],
): Promise<Record<string, unknown>> {
  return await callBashBridge(
    bridge,
    "bash_status",
    {
      task_id: taskId,
      output_mode: outputMode,
      output_offset: cursor?.output,
      stderr_offset: cursor?.stderr,
    },
    extCtx,
    options,
  );
}

async function waitForBashStatus(
  ctx: PluginContext,
  bridge: AftProjectTransport,
  extCtx: ExtensionContext,
  taskId: string,
  outputMode: string | undefined,
  waitFor: BashWaitPattern | undefined,
  waitForExit: boolean,
  effectiveWaitMs: number | undefined,
  role: WatchCallerRole,
  abortSignal?: AbortSignal,
): Promise<Record<string, unknown> & { waited: BashStatusWaited }> {
  // The deadline and reported elapsed time include suspend. Backward wall
  // steps cannot extend the wait; large forward steps count as suspend.
  // An undefined wait ends only on exit, a match, a new message, or an abort.
  const startedAt = watchClock.now();
  const deadline =
    effectiveWaitMs === undefined ? Number.POSITIVE_INFINITY : startedAt + effectiveWaitMs;
  const elapsedMs = () => Math.round(watchClock.now() - startedAt);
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
    ? new BashWatchScan(waitFor, (params) => matchRegexWithBridge(bridge, extCtx, params))
    : undefined;
  const bridgeOptions = {
    keepBridgeOnTimeout: true,
    transportTimeoutMs: BASH_TRANSPORT_TIMEOUT_MS,
  };
  await scan?.validate();

  // Pre-mark BEFORE first poll: ingestBgCompletions will suppress any push
  // frame that arrives while we're waiting, so no wake is ever scheduled for
  // this task. Mirrors the OpenCode fix; see bg-notifications.markTaskWaiting.
  const sessionId = resolveSessionId(extCtx);
  // Clear any stale abort flag from a previous turn so it doesn't insta-abort
  // this new wait.
  clearSyncWatchAbort(sessionId);
  // Another wait of this session can clear the flag before this wait reads it.
  let messageHeard = false;
  const stopHearing = onSyncWatchAbort(sessionId, () => {
    messageHeard = true;
  });
  if (waitForExit) markTaskWaiting(sessionId, taskId);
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
          bridge,
          extCtx,
          taskId,
          outputMode,
          bridgeOptions,
          scan?.cursor,
        );
      } catch (err) {
        // A single poll's transport timeout means the bridge is *busy*, not
        // that the task failed — the bridge is kept warm (keepBridgeOnTimeout).
        // Don't abort the whole watch (which surfaces a red failure every
        // poll); honor abort/deadline and otherwise retry. A genuine
        // non-timeout error still propagates.
        if (!isBridgeTransportTimeout(err)) throw err;
        busySince ??= watchClock.now();
        if (messageHeard || isSyncWatchAborted(sessionId)) {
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
      const terminal = isTerminalStatus(data.status);

      const match = await scan?.scan(data);
      if (match) {
        if (waitForExit && terminal) {
          sawTerminal = true;
          consumeBgCompletion(sessionId, taskId);
          await markBgCompletionDelivered(
            { ctx, directory: extCtx.cwd, sessionID: sessionId },
            taskId,
          );
        }
        return withWaited(data, waited("matched", match));
      }

      // An exited task can still have captured output past this page. Scan
      // it all, within the watch's deadline, before reporting the exit.
      const outputPending = scan?.hasMore === true;
      if (terminal && !outputPending) {
        if (waitForExit) {
          sawTerminal = true;
          consumeBgCompletion(sessionId, taskId);
          await markBgCompletionDelivered(
            { ctx, directory: extCtx.cwd, sessionID: sessionId },
            taskId,
          );
        }
        return withWaited(data, waited("exited", scan?.incomplete(true)));
      }

      // User-message abort: if the user sent a message while we were
      // blocking, convert this sync wait to an async watch so the agent's
      // turn ends promptly. The match/exit checks above win over abort.
      if (messageHeard || isSyncWatchAborted(sessionId)) {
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
      if (scan || waitPastDeadline) {
        await pause(waitPastDeadline);
        continue;
      }
      await pauseForWatchNews(elapsedMs(), deadline - watchClock.now(), {
        taskId,
        sessionID: sessionId,
        // markTaskWaiting made the state of this session.
        ends: existingBgReminderFreshness(sessionId),
        messages: { isSyncWatchAborted, onSyncWatchAbort },
        signal: abortSignal,
      });
    }
  } finally {
    stopHearing();
    if (waitForExit && !sawTerminal) unmarkTaskWaiting(sessionId, taskId);
  }
}

async function matchRegexWithBridge(
  bridge: AftProjectTransport,
  extCtx: ExtensionContext,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  try {
    return await callBashBridge(bridge, "bash_regex_match", params, extCtx);
  } catch (err) {
    if (err instanceof BridgeError && err.code === "invalid_regex") {
      throw new Error(`invalid_request: invalid_regex: ${err.message}`);
    }
    throw err;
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

function withWaited(
  data: Record<string, unknown>,
  waited: BashStatusWaited,
): Record<string, unknown> & { waited: BashStatusWaited } {
  return { ...data, waited };
}

function formatWaitSummary(
  taskId: string,
  waited: BashStatusWaited,
  details: BashStatusDetails,
  watchRole: WatchRoleContext,
): string {
  const completionOnlyTimeout =
    waited.reason === "timeout" &&
    watchRole.completionOnly === true &&
    !isTerminalStatus(details.status);
  // Only a primary's watch is bounded by the configured cap.
  const waitedText = formatWatchWaited(
    waited.elapsed_ms,
    waited.limit_ms,
    watchRole.role === "primary" ? watchRole.capMs : undefined,
    completionOnlyTimeout,
    details.remote_not_started,
  );
  if (waited.reason === "matched") {
    const stream = waited.match_stream ? ` in ${waited.match_stream}` : "";
    return `${waitedText}; matched ${JSON.stringify(waited.match ?? "")}${stream} at offset ${waited.match_offset ?? 0}.`;
  }
  if (waited.reason === "timeout" && isTerminalStatus(details.status)) {
    // The task exited, but the watch ran out of time before it scanned all
    // of the captured output: neither "still running" nor "no match" is true.
    return `${waitedText}; ${watchRole.completionOnly ? "task already exited." : TERMINAL_SCAN_INCOMPLETE_TEXT + scanIncompleteText(waited)}`;
  }
  if (completionOnlyTimeout && watchRole.role === "primary") {
    return `${waitedText}. Do other work or end your turn; the completion reminder wakes you.`;
  }
  if (waited.reason === "timeout" && watchRole.role === "worker") {
    // A watch deadline is not a failure of the command, and a delegated
    // worker that reads it as one declares a failed result mid-run. Tell it
    // the command is still running, how long it has run and what it last
    // printed, and how to wait again or stop it.
    const separator = completionOnlyTimeout ? "." : "; timeout reached without match. ";
    return `${waitedText}${separator}${workerWatchStillRunning({
      taskId,
      waitedMs: waited.elapsed_ms,
      ranMs: details.duration_ms,
      output: details.output_preview,
      taskIdArg: "task_id",
      timeoutParam: "timeout_ms",
      completionOnly: completionOnlyTimeout,
      notStarted: details.remote_not_started,
    })}`;
  }
  if (waited.reason === "timeout") {
    // A watch deadline is not a failure of the command; the steer tells the
    // caller so.
    return `${waitedText}; timeout reached without match. ${watchTimeoutSteer(details.remote_not_started)}`;
  }
  if (waited.reason === "unavailable") {
    return `${waitedText}; ${watchUnavailableSteer(watchRole.role)}`;
  }
  if (waited.reason === "aborted") {
    return `${waitedText}; the watch was cancelled. The task keeps running.`;
  }
  const exit = typeof details.exit_code === "number" ? `, exit ${details.exit_code}` : "";
  return `${waitedText}; task exited (${details.status}${exit}).${scanIncompleteText(waited)}`;
}

/** Role and resolved sync cap used to word a bash_watch timeout reply. */
type WatchRoleContext = { role: WatchCallerRole; capMs: number; completionOnly?: boolean };

async function formatBashStatus(
  extCtx: ExtensionContext,
  taskId: string,
  details: BashStatusDetails,
  requestedOutputMode: string | undefined,
  watchRole: WatchRoleContext,
): Promise<string> {
  const personStopped = details.status_reason === "stopped_by_person";
  const stopped = details.status === "killed" && personStopped ? " (stopped by the person)" : "";
  const exit = typeof details.exit_code === "number" ? ` (exit ${details.exit_code})` : "";
  const dur =
    typeof details.duration_ms === "number" ? ` ${Math.round(details.duration_ms / 1000)}s` : "";
  let text =
    formatUnknownPtyExit(taskId, details) ??
    `Task ${taskId}: ${details.status}${stopped}${exit}${dur}`;
  if (details.live_descendants_summary) {
    text += ` · ${details.live_descendants_summary}`;
  }
  if (details.status === "running" && details.remote_job_id) {
    text += ` · remote job ${details.remote_job_id}`;
  }
  // A bash_watch reply (`details.waited` set) already reports the remote
  // phase in its kill-deadline line, so skip it here to avoid printing it twice.
  if (details.remote_phase_note && !details.waited) {
    text += ` · ${details.remote_phase_note}`;
  }
  if (details.remote_result_warning) text += `\n${details.remote_result_warning}`;
  if (details.status === "fate_unknown" && personStopped) text += "\n[stopped by the person]";
  if (details.output_incomplete || (details.status === "failed" && details.status_reason)) {
    const reason = personStopped ? undefined : details.status_reason;
    text += `\n[${reason || "PTY output may be incomplete"}]`;
  }
  if (details.waited)
    text += `
${formatWaitSummary(taskId, details.waited, details, watchRole)}`;
  if (details.mode === "pty") {
    // PTY output is rendered from the raw terminal spill file; never feed it
    // through the piped-output compression/line renderer.
    text += await formatPtyStatus(extCtx, taskId, details, requestedOutputMode);
  } else {
    const preview = isTerminalStatus(details.status)
      ? details.output_preview
      : details.status === "running" && requestedOutputMode === "raw"
        ? details.running_output_preview
        : undefined;
    if (preview) {
      text += `
${preview}`;
    }
    if (details.remote_input_advice && !text.includes(details.remote_input_advice)) {
      text += `\n${details.remote_input_advice}`;
    }
    // A worker whose watch returned while the task still runs has already
    // been told to watch again; adding "don't poll" would contradict it.
    const workerWatchReturned = watchRole.role === "worker" && details.waited !== undefined;
    if (!isTerminalStatus(details.status) && !workerWatchReturned) {
      text += `
${runningTaskStatusHint(watchRole.role)}`;
    }
  }
  return text;
}

async function formatPtyStatus(
  _extCtx: ExtensionContext,
  taskId: string,
  details: BashStatusDetails,
  requestedOutputMode: string | undefined,
): Promise<string> {
  const outputMode = requestedOutputMode ?? "screen";
  const raw = typeof details.pty_raw === "string" ? details.pty_raw : "";
  let suffix = "";
  if (outputMode === "raw") {
    suffix = raw.length > 0 ? `\n${raw}` : "";
  } else if (outputMode === "both") {
    suffix = `\n${JSON.stringify({ screen: details.pty_screen ?? "", raw }, null, 2)}`;
  } else {
    suffix = details.pty_screen ? `\n${details.pty_screen}` : "";
  }
  if (!isTerminalStatus(details.status)) {
    suffix += `\nPTY task is still running. Use bash_status({ task_id: "${taskId}", output_mode: "screen" }) to inspect, bash_write({ task_id: "${taskId}", input: "..." }) to send keystrokes.`;
  }
  return suffix;
}

function renderBashCall(
  command: string | undefined,
  description: string | undefined,
  theme: Theme,
  context: RenderContextLike,
): Text {
  const text = reuseText(context.lastComponent);
  // While arguments are still streaming, keep the "..." placeholder the
  // renderer has always shown rather than a bare title.
  const display = description ?? (command ? shortenCommand(command) : "...");
  text.setText(`${theme.fg("toolTitle", theme.bold("bash"))} ${theme.fg("accent", display)}`);
  return text;
}

function renderBashResult(
  result: AgentToolResult<BashDetails>,
  theme: Theme,
  context: RenderContextLike,
  options: RenderResultOptionsLike = { expanded: true },
): Component {
  // Errors: red text with error details
  if (context.isError) {
    const errorText = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("\n")
      .trim();
    const text = reuseText(context.lastComponent);
    text.setText(`\n${theme.fg("error", errorText || "bash failed")}`);
    return text;
  }

  const details = result.details;
  const exitCode = details?.exit_code;
  const bgCompletions = details?.bg_completions ?? [];

  // Build result display
  const container = reuseContainer(context.lastComponent);
  container.clear();
  container.addChild(new Spacer(1));

  // Output preview is already capped by Rust's coordinated bash-output policy.
  const rawOutput = result.content
    .filter((c) => c.type === "text")
    .map((c) => (c as { text?: string }).text ?? "")
    .join("\n")
    .trim();
  if (rawOutput) {
    container.addChild(new Text(rawOutput, 1, 0));
    container.addChild(new Spacer(1));
  }

  // Exit code indicator
  if (exitCode !== undefined) {
    const exitColor =
      exitCode === 0 ? (details?.remote_result_warning ? "warning" : "success") : "error";
    const exitText = theme.fg(exitColor, `exit ${exitCode}`);
    container.addChild(new Text(exitText, 1, 0));
  }

  // Background completions notification (from Track D metadata)
  if (bgCompletions.length > 0) {
    container.addChild(new Spacer(1));
    for (const bg of bgCompletions) {
      const cmdPreview = bg.command ? bg.command.slice(0, 60) : "unknown command";
      const suffix = (bg.command?.length ?? 0) > 60 ? "..." : "";
      const exitInfo = bg.exit_code !== undefined ? `exit ${bg.exit_code}` : bg.status;
      const statusColor =
        bg.status === "completed" && bg.exit_code === 0 && !bg.remote_result_warning
          ? "success"
          : "warning";
      const line = theme.fg(
        statusColor,
        `Background task ${bg.task_id} completed (${exitInfo}): ${cmdPreview}${suffix}`,
      );
      container.addChild(new Text(line, 1, 0));
    }
  }

  // Duration info (muted)
  if (details?.duration_ms !== undefined) {
    container.addChild(new Spacer(1));
    const durationText = theme.fg("muted", `${details.duration_ms}ms`);
    container.addChild(new Text(durationText, 1, 0));
  }

  // Truncation notice
  if (details?.truncated) {
    container.addChild(new Spacer(1));
    const truncText = theme.fg("warning", "(output truncated)");
    container.addChild(new Text(truncText, 1, 0));
  }

  const firstOutputLine = rawOutput.split(/\r?\n/, 1)[0] || "(no output)";
  const exitSummary = exitCode === undefined ? "completed" : `exit ${exitCode}`;
  return collapsibleResult({
    summary: `${exitSummary}: ${firstOutputLine}`,
    full: container,
    expanded: options.expanded,
    context,
  });
}

function shortenCommand(command: string): string {
  // Truncate long commands for UI display
  if (command.length <= 60) return command;
  return `${command.slice(0, 57)}...`;
}
