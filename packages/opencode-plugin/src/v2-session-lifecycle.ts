import { isTerminalStatus } from "@cortexkit/aft-bridge";
import type { ToolDomain } from "@opencode/plugin/effect/tool";
import { Cause, Effect, Stream } from "effect";
import {
  bgCompletionConsumed,
  markHeldBgCompletions,
  sessionBgStates,
} from "./bg-notifications.js";
import { error as logError, warn } from "./logger.js";
import { releaseSessionState } from "./shared/session-cleanup.js";
import {
  clearSessionDirectory,
  closeDeletedSessionRoutes,
  getSessionDirectoryForDeletedEvent,
  getSessionDirectoryForEvent,
  V2_SESSION_LOOKUP_TIMEOUT_MS,
} from "./shared/session-directory.js";
import { resolveSubagentStatus } from "./shared/subagent-detect.js";
import { v2HostReportsEverySubagentTurn, v2SubagentIsUnreported } from "./shared/v2-context.js";
import { callBashBridge } from "./tools/_shared.js";
import type { PluginContext } from "./types.js";
import { V2SubagentLaunches } from "./v2-subagent-launches.js";

interface SessionWatches {
  stopped: boolean;
  stopEpoch: number;
  revertEpoch: number;
  /** A turn is running, as far as the host's execution events have said. */
  running: boolean;
  /** AFT started the current or next turn with a background result. */
  woken: boolean;
  /**
   * Tasks a deliberate stop killed, or that ended while the subagent was
   * stopped. Their results wait for a tool result even after it is resumed.
   */
  stoppedTasks: Set<string>;
  tasks: Map<string, () => Promise<void>>;
  settling?: { promise: Promise<void>; resolve: () => void };
  wakes: Set<string>;
  watches: Map<string, { taskId: string; cancel: () => Promise<unknown> }>;
}

/** Hold a racing wake until the host classifies an interrupted tool's execution. */
export function noteV2ToolAbort(client: unknown, sessionID: string): void {
  const state = stateFor(client, sessionID);
  if (!state || state.settling) return;
  let resolve = () => {};
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  state.settling = { promise, resolve };
}

export async function awaitV2ExecutionSettlement(
  client: unknown,
  sessionID: string,
): Promise<void> {
  await stateFor(client, sessionID, false)?.settling?.promise;
}
const locations = new WeakMap<
  object,
  { sessions: Map<string, SessionWatches>; launches: V2SubagentLaunches }
>();
/**
 * Sessions the host has deleted, per Location. A background spawn or watch
 * registration can answer after the delete event; without this record that
 * late reply would recreate the session's entry and nothing would remove it
 * again. Capped so the record itself cannot grow without bound.
 */
const deletedSessions = new WeakMap<object, Set<string>>();
const DELETED_SESSIONS_MAX = 1_000;

function sessionDeleted(client: unknown, sessionID: string): boolean {
  return (
    !!client && typeof client === "object" && deletedSessions.get(client)?.has(sessionID) === true
  );
}

/**
 * True once the host has deleted this session in this Location. Wake routes
 * use it to drop a late completion without recreating per-session state.
 */
export function v2SessionDeleted(client: unknown, sessionID: string): boolean {
  return sessionDeleted(client, sessionID);
}

function rememberDeleted(client: object, sessionID: string): void {
  let deleted = deletedSessions.get(client);
  if (!deleted) {
    deleted = new Set();
    deletedSessions.set(client, deleted);
  }
  deleted.add(sessionID);
  if (deleted.size > DELETED_SESSIONS_MAX) {
    const oldest = deleted.values().next().value;
    if (oldest !== undefined) deleted.delete(oldest);
  }
}

/** Test-only visibility into retained session entries, including task-kill closures. */
export function _v2SessionCountForTest(client: object): number {
  return locations.get(client)?.sessions.size ?? 0;
}

/** Test-only count of the background tasks that a session still owns. */
export function _v2TaskCountForTest(client: object, sessionID: string): number {
  return locations.get(client)?.sessions.get(sessionID)?.tasks.size ?? 0;
}

function newSessionWatches(): SessionWatches {
  return {
    stopped: false,
    stopEpoch: 0,
    revertEpoch: 0,
    running: false,
    woken: false,
    stoppedTasks: new Set(),
    tasks: new Map(),
    wakes: new Set(),
    watches: new Map(),
  };
}

function stateFor(client: unknown, sessionID: string, create = true): SessionWatches | undefined {
  if (!client || typeof client !== "object") return;
  const sessions = locations.get(client)?.sessions;
  if (!sessions) return;
  let state = sessions.get(sessionID);
  if (!state && sessionDeleted(client, sessionID)) {
    // A deleted session gets a detached, already-stopped state: late task and
    // watch registrations see `stopped` and kill or cancel what they started,
    // and the state is never stored, so it cannot leak.
    return create ? { ...newSessionWatches(), stopped: true } : undefined;
  }
  if (!state && create) {
    state = newSessionWatches();
    sessions.set(sessionID, state);
  }
  return state;
}

export function v2SubagentStopped(client: unknown, sessionID: string): boolean {
  return stateFor(client, sessionID, false)?.stopped === true;
}

export function v2LaunchRevertStaged(client: unknown, sessionID: string): boolean {
  return (
    !!client &&
    typeof client === "object" &&
    locations.get(client)?.launches.staged(sessionID) === true
  );
}

export function v2RevertHoldsWake(client: unknown, sessionID: string, taskId: string): boolean {
  if (!client || typeof client !== "object") return false;
  const launches = locations.get(client)?.launches;
  return launches?.staged(sessionID) === true || launches?.silenced(sessionID, taskId) === true;
}

export function v2SubagentWakeBlocked(client: unknown, sessionID: string, taskId: string): boolean {
  if (v2RevertHoldsWake(client, sessionID, taskId)) return true;
  const state = stateFor(client, sessionID, false);
  if (!state) return sessionDeleted(client, sessionID);
  if (!state.stopped && state.wakes.has(taskId)) return false;
  if (state.stopped) state.stoppedTasks.add(taskId);
  return state.stoppedTasks.has(taskId);
}

export function v2StopEpoch(client: unknown, sessionID: string): number {
  return stateFor(client, sessionID)?.stopEpoch ?? 0;
}

export function v2RevertEpoch(client: unknown, sessionID: string): number {
  return stateFor(client, sessionID)?.revertEpoch ?? 0;
}

/** The parts of a tool call that a later request for its session needs. */
interface SessionRuntime {
  hostVersion?: 2;
  sessionID: string;
  directory: string;
  worktree?: string;
  directoryIsSessionRoot?: boolean;
}

/**
 * A copy to keep after the call. The host's context of a call also holds its
 * signal and the chat of its step, so to keep the context keeps all of these
 * in memory for as long as the task or the watch.
 *
 * Make a function to keep only in a function that never gets the context, as
 * `killLater` and `cancelLater` do. In Bun, a function made in an async
 * function keeps all parameters of that function, also those it doesn't use.
 */
function runtimeToKeep(call: SessionRuntime): SessionRuntime {
  const { hostVersion, sessionID, directory, worktree, directoryIsSessionRoot } = call;
  return { hostVersion, sessionID, directory, worktree, directoryIsSessionRoot };
}

async function killBackgroundTask(
  ctx: PluginContext,
  runtime: SessionRuntime,
  taskId: string,
): Promise<void> {
  stateFor(ctx.client, runtime.sessionID, false)?.stoppedTasks.add(taskId);
  const result = await callBashBridge(
    ctx,
    runtime,
    "bash_kill",
    { task_id: taskId },
    { abortSignal: undefined },
  );
  if (result.success === false) throw new Error(String(result.message ?? "bash_kill failed"));
  // The reply may carry completions that recreate per-session notification
  // state; a deleted session must not keep any.
  if (sessionDeleted(ctx.client, runtime.sessionID)) {
    releaseSessionState(runtime.sessionID);
    return;
  }
  // A kill reply can drain the completion before its push callback runs.
  // Keep that existing notice queued for a resumed tool result too.
  markHeldBgCompletions(runtime.sessionID);
}

function killLater(ctx: PluginContext, runtime: SessionRuntime, taskId: string) {
  return () => killBackgroundTask(ctx, runtime, taskId);
}

/** Only a command's spawning call records ownership; watching another session's task does not. */
export async function trackV2BackgroundTask(
  ctx: PluginContext,
  call: SessionRuntime,
  taskId: string,
  startedEpoch: number,
  startedRevertEpoch = v2RevertEpoch(ctx.client, call.sessionID),
): Promise<void> {
  const state = stateFor(ctx.client, call.sessionID);
  if (!state) return;
  const kill = killLater(ctx, runtimeToKeep(call), taskId);
  // A background spawn can answer after its tool was interrupted, even after
  // a new execution started. A deliberate stop still owns that late task.
  if (state.stopped || state.stopEpoch !== startedEpoch) {
    await kill();
    return;
  }
  // The host can commit the launch revert while a spawn reply is still on its way.
  if (state.revertEpoch !== startedRevertEpoch && ctx.client && typeof ctx.client === "object")
    locations.get(ctx.client)?.launches.silence(call.sessionID, taskId);
  state.tasks.set(taskId, kill);
}

/**
 * Ends the ownership of a task whose end the agent got from bash_status,
 * bash_watch or bash_kill, because a stop has nothing to kill. Its completion
 * may never be delivered, so nothing else would. Wakes and watches stay.
 * A task stays while a process that it started still runs, or while AFT can't
 * tell, because a stop must kill that process.
 */
export function noteV2TaskStatus(
  client: unknown,
  sessionID: string,
  taskId: string,
  data: Record<string, unknown>,
): void {
  const { status, live_descendants: left, live_descendants_unavailable: unchecked } = data;
  if (!isTerminalStatus(status) || status === "fate_unknown") return;
  if (!Array.isArray(left) || left.length > 0 || unchecked) return;
  const state = stateFor(client, sessionID, false);
  if (!state) return;
  state.tasks.delete(taskId);
  // The agent can name a remote task by its job ID.
  if (typeof data.task_id === "string") state.tasks.delete(data.task_id);
  if (typeof client === "object" && client) pruneLaunch(client, sessionID, state);
}

async function killStoppedBackgroundTasks(
  client: object,
  sessionID: string,
  ctx?: PluginContext,
  startedBeforeMs?: number,
  deletedEvent?: { location?: unknown },
): Promise<void> {
  const kills: Array<Promise<void>> = [];
  const visited = new Set<string>();
  const dispatch = (taskId: string, kill: () => Promise<void>) => {
    if (visited.has(taskId)) return;
    visited.add(taskId);
    kills.push(
      kill().catch((error) => {
        warn(
          `[bash] failed to kill stopped session ${sessionID}'s task ${taskId}: ${String(error)}`,
        );
      }),
    );
  };
  const state = stateFor(client, sessionID, false);
  if (state) {
    const tasks = [...state.tasks];
    state.tasks.clear();
    for (const [taskId, kill] of tasks) {
      dispatch(taskId, kill);
    }
  }
  const directory = ctx
    ? deletedEvent
      ? getSessionDirectoryForDeletedEvent(client, sessionID, deletedEvent.location)
      : await getSessionDirectoryForEvent(
          client,
          sessionID,
          (client as { location: { directory: string } }).location.directory,
        )
    : null;
  if (ctx && directory) {
    // Persisted tasks survive a plugin reload. Bind the query and each kill
    // as the stopped owner; task records do not prove parent-child links.
    // Deletion uses the event's Location or a cached ref, never a fresh
    // directory lookup for a record the host has removed.
    const runtime = {
      sessionID,
      directory,
      directoryIsSessionRoot: true,
    };
    try {
      const result = await callBashBridge(
        ctx,
        runtime,
        "bash_owned_tasks",
        { started_before_ms: startedBeforeMs },
        { abortSignal: undefined },
      );
      if (result.success === false)
        throw new Error(String(result.message ?? "bash_owned_tasks failed"));
      for (const taskId of Array.isArray(result.task_ids) ? result.task_ids : []) {
        if (typeof taskId === "string")
          dispatch(taskId, () => killBackgroundTask(ctx, runtime, taskId));
      }
    } catch (error) {
      warn(`[bash] failed to enumerate stopped session ${sessionID}'s tasks: ${String(error)}`);
    }
  }
  await Promise.all(kills);
}

function stopSubagent(
  client: object,
  sessionID: string,
  ctx?: PluginContext,
  stoppedAt?: number,
): void {
  const state = stateFor(client, sessionID);
  if (!state || state.stopped) return;
  state.running = false;
  state.woken = false;
  state.stopped = true;
  state.stopEpoch += 1;
  state.wakes.clear();
  state.settling?.resolve();
  state.settling = undefined;
  // A result held during the turn may have already left the live task map.
  // It can still be replayed after a prompt clears the session's stopped flag.
  const pending = sessionBgStates.get(sessionID);
  for (const result of pending?.pendingCompletions ?? []) state.stoppedTasks.add(result.task_id);
  for (const match of pending?.pendingPatternMatches ?? []) state.stoppedTasks.add(match.task_id);
  locations.get(client)?.launches.forget(sessionID);
  const watches = [...state.watches.values()];
  state.watches.clear();
  // Capture the targets, but do not delay lifecycle events for a resumed turn.
  void Promise.all([
    killStoppedBackgroundTasks(client, sessionID, ctx, stoppedAt),
    ...watches.map((watch) =>
      watch.cancel().catch((error) => {
        warn(
          `[bash_watch] failed to cancel stopped session ${sessionID}'s watch on ${watch.taskId}: ${String(error)}`,
        );
      }),
    ),
  ]);
}

export function allowV2WatchWake(client: unknown, sessionID: string, taskId: string): void {
  const state = stateFor(client, sessionID);
  if (state && !state.stopped) state.wakes.add(taskId);
}

export function v2WatchWakeAllowed(client: unknown, sessionID: string, taskId: string): boolean {
  const state = stateFor(client, sessionID, false);
  return state !== undefined && !state.stopped && state.wakes.has(taskId);
}

/**
 * Decides what happens to a background result or watch match of a subagent:
 * "wake" admits it to the session, which starts a turn if none is running;
 * "hold" keeps it for the next tool result; "read" means the agent already has
 * the result, so it only needs acknowledging.
 *
 * Unless the agent asked for the wake with a watch, a subagent is woken only
 * where OpenCode passes the new turn's answer to its parent. Otherwise nobody
 * would read that turn. Rejects when the host can't look up the session, so the
 * caller retries as it does for a failed admission.
 */
export async function decideV2SubagentNotice(
  client: unknown,
  sessionID: string,
  taskId: string,
): Promise<"wake" | "hold" | "read"> {
  // No state means this process hasn't seen the session run, for example after
  // a restart, so it can't tell whether the subagent was stopped on purpose.
  const state = stateFor(client, sessionID, false);
  if (!state) return "hold";
  if (v2RevertHoldsWake(client, sessionID, taskId)) return "hold";
  if (v2WatchWakeAllowed(client, sessionID, taskId)) {
    if (!state.running) state.woken = true;
    return "wake";
  }
  if (!v2HostReportsEverySubagentTurn(client)) return "hold";
  const decide = () => {
    if (v2SubagentWakeBlocked(client, sessionID, taskId)) return "hold";
    // While a turn runs, a consumed task can also be one a watch still waits for.
    if (bgCompletionConsumed(sessionID, taskId)) return state.running ? "hold" : "read";
    // A running turn gets the result with its next tool result. A turn AFT
    // started takes it at once, so results that end together share that turn.
    return state.running && !state.woken ? "hold" : "wake";
  };
  const early = decide();
  if (early !== "wake") return early;
  if (await isUnreportedSubagent(client, sessionID)) return "hold";
  // The subagent may have started a turn or been stopped during the lookup.
  const decision = decide();
  if (decision === "wake") state.woken = true;
  return decision;
}

async function isUnreportedSubagent(client: unknown, sessionID: string): Promise<boolean> {
  const host = client as {
    session: {
      get(input: {
        sessionID: string;
      }): Effect.Effect<{ metadata?: Record<string, unknown> } | undefined, unknown>;
    };
  };
  const session = await Effect.runPromise(
    Effect.timeout(host.session.get({ sessionID }), V2_SESSION_LOOKUP_TIMEOUT_MS),
  );
  return v2SubagentIsUnreported(sessionID, session);
}

/**
 * Whether a background result wakes this subagent after its turn, so that it
 * may be told so. False when the host can't say.
 */
export async function v2SubagentIsWoken(client: unknown, sessionID: string): Promise<boolean> {
  if (!v2HostReportsEverySubagentTurn(client)) return false;
  return isUnreportedSubagent(client, sessionID).then(
    (unreported) => !unreported,
    () => false,
  );
}

export function forgetV2Watch(
  client: unknown,
  sessionID: string,
  taskId: string,
  keepWakePermission = false,
): void {
  const state = stateFor(client, sessionID, false);
  if (!state) return;
  if (!keepWakePermission) state.wakes.delete(taskId);
  state.tasks.delete(taskId);
  for (const [watchId, watch] of state.watches) {
    if (watch.taskId === taskId) state.watches.delete(watchId);
  }
  if (typeof client === "object" && client) pruneLaunch(client, sessionID, state);
}

function pruneLaunch(client: object, sessionID: string, state: SessionWatches): void {
  const pending = sessionBgStates.get(sessionID);
  if (
    !state.running &&
    state.tasks.size === 0 &&
    state.watches.size === 0 &&
    !pending?.pendingCompletions.length &&
    !pending?.pendingPatternMatches.length
  ) {
    // A watch may have kept permission to wake after its terminal command was parked.
    for (const taskId of state.wakes) {
      if (bgCompletionConsumed(sessionID, taskId)) state.wakes.delete(taskId);
    }
    locations.get(client)?.launches.forget(sessionID);
  }
}

function finalizeLaunchRevert(
  launches: V2SubagentLaunches,
  sessionID: string,
  state?: SessionWatches,
): void {
  if (!state) return;
  state.revertEpoch += 1;
  const pending = sessionBgStates.get(sessionID);
  for (const taskId of state.tasks.keys()) launches.silence(sessionID, taskId);
  for (const taskId of state.wakes) launches.silence(sessionID, taskId);
  for (const watch of state.watches.values()) launches.silence(sessionID, watch.taskId);
  for (const result of pending?.pendingCompletions ?? [])
    launches.silence(sessionID, result.task_id);
  for (const match of pending?.pendingPatternMatches ?? [])
    launches.silence(sessionID, match.task_id);
}

function cancelLater(ctx: PluginContext, runtime: SessionRuntime, taskId: string, watchId: string) {
  return () =>
    callBashBridge(
      ctx,
      runtime,
      "bash_unnotify",
      { task_id: taskId, watch_id: watchId },
      { abortSignal: undefined },
    );
}

export async function trackV2Watch(
  ctx: PluginContext,
  call: SessionRuntime,
  taskId: string,
  watchId: unknown,
): Promise<void> {
  const { sessionID } = call;
  const state = stateFor(ctx.client, sessionID);
  if (!state || typeof watchId !== "string") return;
  const cancel = cancelLater(ctx, runtimeToKeep(call), taskId, watchId);
  // Registration may finish after the execution's stop event was pulled.
  if (state.stopped) {
    await cancel();
    if (sessionDeleted(ctx.client, sessionID)) releaseSessionState(sessionID);
    return;
  }
  state.wakes.add(taskId);
  state.watches.set(watchId, { taskId, cancel });
}

/**
 * Own the lazy host subscription before any tool can register a watch.
 * `onTurnEnd` runs when a session's turn succeeds or fails, on hosts where a
 * subagent can be woken. A result can also be retried after a parent revert is cleared.
 */
export function registerV2SessionLifecycle(
  context: unknown,
  ctx?: PluginContext,
  onTurnEnd?: (sessionID: string, releasedRevert?: boolean) => Promise<void>,
) {
  const host = context as {
    tool?: ToolDomain;
    event?: {
      subscribe?: () => Stream.Stream<
        {
          type: string;
          created?: number;
          durable?: { seq: number };
          location?: { directory: string; workspaceID?: string };
          data: {
            sessionID?: string;
            reason?: string;
            inboxID?: string;
            assistantMessageID?: string;
            revert?: { messageID?: string };
            to?: string;
            info?: { kind?: string; status?: string; childSessionID?: string };
          };
        },
        unknown
      >;
    };
  };
  return Effect.gen(function* () {
    if (!host.event?.subscribe || !context || typeof context !== "object") return;
    const sessions = new Map<string, SessionWatches>();
    const launches = new V2SubagentLaunches();
    locations.set(context, { sessions, launches });
    const retryHeld = (sessionID: string, releasedRevert?: boolean) => {
      void onTurnEnd?.(sessionID, releasedRevert).catch((error) =>
        warn(
          `[bash_completion] delivering held results of session ${sessionID} failed: ${String(error)}`,
        ),
      );
    };
    yield* Effect.addFinalizer(() =>
      Effect.sync(() => {
        for (const state of sessions.values()) state.settling?.resolve();
        locations.delete(context);
      }),
    );
    // toPull acquires the subscription; the scoped consumer starts pulling it
    // before registration returns, rather than merely constructing a Stream.
    const pull = yield* Stream.toPull(host.event.subscribe());
    if (typeof host.tool?.hook === "function") {
      yield* host.tool.hook("execute.after", (event) =>
        Effect.sync(() => {
          if (event.tool !== "subagent" || event.status !== "completed") return;
          // Calls supplying a session ID continue an existing child, not launch it.
          if ((event.input as { sessionID?: unknown } | null)?.sessionID) return;
          const output = event.result.output as { sessionID?: unknown } | undefined;
          const childID = output?.sessionID;
          if (typeof childID !== "string" || childID !== event.result.metadata?.sessionID) return;
          launches.launched(childID, event.sessionID, event.messageID);
          const state = sessions.get(childID);
          if (state) pruneLaunch(context, childID, state);
        }),
      );
    }
    yield* Effect.forkScoped(
      Effect.forever(
        pull.pipe(
          Effect.flatMap((events) =>
            Effect.forEach(
              events,
              (event) =>
                Effect.promise(async () => {
                  if (event.type === "experimental.job.updated") {
                    // This is the child job, not a shell or another job owned by its parent.
                    const job = event.data.info;
                    if (
                      job?.kind === "subagent" &&
                      job.status === "cancelled" &&
                      job.childSessionID
                    )
                      stopSubagent(context, job.childSessionID, ctx, event.created);
                    return;
                  }
                  const sessionID = event.data.sessionID;
                  if (!sessionID) return;
                  const messageID =
                    event.type === "session.inbox.delivered"
                      ? event.data.inboxID
                      : event.type === "session.step.started"
                        ? event.data.assistantMessageID
                        : undefined;
                  if (messageID && event.durable) {
                    launches.message(sessionID, messageID, event.durable.seq);
                    return;
                  }
                  if (
                    event.type === "session.revert.staged" ||
                    event.type === "session.revert.cleared" ||
                    event.type === "session.revert.committed"
                  ) {
                    const committed = event.type === "session.revert.committed";
                    const boundary = committed ? event.data.to : event.data.revert?.messageID;
                    if (boundary || event.type === "session.revert.cleared") {
                      const { released, finalized } = launches.revert(
                        sessionID,
                        boundary,
                        committed,
                      );
                      for (const childID of finalized)
                        finalizeLaunchRevert(launches, childID, sessions.get(childID));
                      for (const childID of released) retryHeld(childID, true);
                    }
                    return;
                  }
                  if (event.type === "session.moved") {
                    clearSessionDirectory(sessionID);
                    return;
                  }
                  if (event.type === "session.deleted") {
                    launches.deleted(sessionID);
                    const state = sessions.get(sessionID);
                    // Collect the in-memory kill targets before the entry is
                    // dropped; killStoppedBackgroundTasks reads them from it.
                    // It also asks the bridge for the tasks this session owns:
                    // after a plugin reload a running command may be known
                    // only there, with no in-memory entry for the session.
                    const kills = killStoppedBackgroundTasks(
                      context,
                      sessionID,
                      ctx,
                      undefined,
                      event,
                    );
                    rememberDeleted(context, sessionID);
                    sessions.delete(sessionID);
                    releaseSessionState(sessionID);
                    // Close the session's transport routes once its cleanup
                    // calls have settled, so they cannot reopen a closed route.
                    // Best effort, as on OpenCode 1: never block the event loop.
                    // The directory record is kept: every Location sees this
                    // deletion, and the owning one may still need it.
                    const closeRoutes = () => {
                      if (!ctx) return;
                      const fallback =
                        event.location?.directory ??
                        (context as { location?: { directory?: string } }).location?.directory;
                      if (!fallback) return;
                      void closeDeletedSessionRoutes(ctx.pool, sessionID, fallback, false).catch(
                        () => {},
                      );
                    };
                    if (!state) {
                      void kills.finally(() => {
                        releaseSessionState(sessionID);
                        closeRoutes();
                      });
                      return;
                    }
                    state.settling?.resolve();
                    state.settling = undefined;
                    state.stopped = true;
                    state.stopEpoch += 1;
                    state.wakes.clear();
                    const watches = [...state.watches.values()];
                    state.watches.clear();
                    // Like a deliberate stop, cleanup must not hold up the
                    // events that follow this one. Kill and cancel replies can
                    // carry completions that recreate notification state, so
                    // release it again once they have settled.
                    void Promise.all([
                      kills,
                      ...watches.map((watch) =>
                        watch
                          .cancel()
                          .catch((error) =>
                            warn(
                              `[bash_watch] failed to cancel deleted session ${sessionID}'s watch on ${watch.taskId}: ${String(error)}`,
                            ),
                          ),
                      ),
                    ]).finally(() => {
                      releaseSessionState(sessionID);
                      closeRoutes();
                    });
                    return;
                  }
                  if (!event.type.startsWith("session.execution.")) return;
                  const state = stateFor(context, sessionID);
                  if (!state) return;
                  if (event.type === "session.execution.started") {
                    state.stopped = false;
                    state.running = true;
                    return;
                  }
                  const ended =
                    event.type === "session.execution.failed" ||
                    event.type === "session.execution.succeeded" ||
                    event.type === "session.execution.interrupted";
                  if (ended) state.woken = false;
                  const deliberateStop =
                    event.type === "session.execution.interrupted" &&
                    (event.data.reason === "user" || event.data.reason === "inactivity");
                  if (!deliberateStop) {
                    if (ended) {
                      state.running = false;
                      state.settling?.resolve();
                      state.settling = undefined;
                      pruneLaunch(context, sessionID, state);
                    }
                    // Other interruptions mean the host is shutting down or
                    // another turn takes over, so there is no idle session to wake.
                    if (
                      ended &&
                      event.type !== "session.execution.interrupted" &&
                      v2HostReportsEverySubagentTurn(context)
                    ) {
                      retryHeld(sessionID);
                    }
                    return;
                  }
                  // Only a proven primary is exempt: a failed lookup must not
                  // leave a stopped worker's tasks and watches alive.
                  if ((await resolveSubagentStatus(context, sessionID)) === false) {
                    state.settling?.resolve();
                    state.settling = undefined;
                    return;
                  }
                  stopSubagent(context, sessionID, ctx, event.created);
                }),
              { discard: true },
            ),
          ),
        ),
      ).pipe(
        Effect.catchCause((cause) =>
          Effect.sync(() => {
            if (!Cause.hasInterruptsOnly(cause)) {
              const directory = (context as { location?: { directory?: string } }).location
                ?.directory;
              // Without this subscription a stopped subagent's background
              // tasks and watches are never cleaned up, so say it stopped.
              logError(
                `AFT V2 session event consumer ended for Location ${directory ?? "(unknown)"}: ${Cause.pretty(cause)}`,
              );
            }
          }),
        ),
      ),
      { startImmediately: true },
    );
  });
}
