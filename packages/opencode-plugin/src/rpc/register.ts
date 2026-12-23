import {
  type AftProjectTransport,
  type AftTransportPool,
  canonicalizeProjectRoot,
  configErrorStatusSnapshot,
} from "@cortexkit/aft-bridge";
import { Effect, type Scope } from "effect";

import {
  type RpcNotification,
  registerNotificationSink,
  registerStatusChangeSink,
} from "../shared/rpc-notifications";
import { getSessionDirectoryForEvent } from "../shared/session-directory";
import { NOT_STARTED_STATUS_TEXT } from "../shared/status";
import { callBashBridge } from "../tools/_shared";
import type { PluginContext } from "../types";
import {
  type AftBackgroundTask,
  type AftBackgroundTaskSession,
  type AftGetStatusInput,
  type AftHostToolOverlapNotice,
  type AftIndexProgress,
  AftRpc,
  type AftRpcSession,
  type AftStopBackgroundTaskInput,
  type AftStopBackgroundTaskResult,
} from "./contract";

type RpcRegistration = {
  dispose: Effect.Effect<void>;
  events: {
    emit(
      name: keyof typeof AftRpc.events,
      payload: Record<string, unknown>,
    ): Effect.Effect<void, unknown>;
  };
};

export type AftRpcContext = {
  location?: AftRpcLocation;
  session?: { get?: unknown };
  rpc: {
    register(
      definition: typeof AftRpc,
      handlers: {
        getStatus(input: AftGetStatusInput): Effect.Effect<Record<string, unknown>, unknown>;
        getBackgroundTasks(
          input: AftBackgroundTaskSession,
        ): Effect.Effect<AftBackgroundTask[], unknown>;
        stopBackgroundTask(
          input: AftStopBackgroundTaskInput,
        ): Effect.Effect<AftStopBackgroundTaskResult, unknown>;
      },
    ): Effect.Effect<RpcRegistration, unknown, Scope.Scope>;
  };
};

export type AftRpcLocation = {
  directory: string;
  workspaceID?: string;
};

export type RegisteredAftRpc = {
  emitStatusInvalidated(payload?: AftRpcSession): Promise<void>;
  emitShowStatusDialog(payload?: AftRpcSession): Promise<void>;
  emitIndexProgress(payload: AftIndexProgress): Promise<void>;
  /** A one-off user notice the OpenCode 2 TUI shows as a toast. */
  emitHostToolOverlap(payload: AftHostToolOverlapNotice): Promise<void>;
  dispose(): Promise<void>;
};

type StatusSubscribableTransport = AftProjectTransport & {
  subscribeStatus(listener: (snapshot: Record<string, unknown>) => void): () => void;
};

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null
    ? (value as Record<string, unknown>)
    : undefined;
}

function finiteNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function nonEmptyString(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

function sessionFromSnapshot(snapshot: Record<string, unknown>): string | undefined {
  return nonEmptyString(asRecord(snapshot.session)?.id);
}

function passiveStatusNeedsRefresh(snapshot: Record<string, unknown>): boolean {
  if (asRecord(snapshot.compression)?.stale === true) return true;
  const bar = asRecord(snapshot.status_bar_values);
  const disabled = bar?.disabled_categories;
  if (Array.isArray(disabled) && disabled.includes("diagnostics")) return false;
  // The manager can become available between sampling diagnostics and counting servers.
  return bar?.diagnostics_reason === "lsp_manager_busy" || snapshot.lsp_servers === null;
}

export function indexProgressFromStatus(snapshot: Record<string, unknown>): AftIndexProgress[] {
  const sessionID = sessionFromSnapshot(snapshot);
  const progress: AftIndexProgress[] = [];
  const search = asRecord(snapshot.search_index);
  if (search && typeof search.status === "string") {
    progress.push({
      index: "search",
      status: search.status,
      ...(sessionID ? { sessionID } : {}),
      ...(finiteNumber(search.files) === undefined
        ? {}
        : { completed: finiteNumber(search.files) }),
    });
  }

  const semantic = asRecord(snapshot.semantic_index);
  if (semantic && typeof semantic.status === "string") {
    const stage = semantic.stage === null ? null : nonEmptyString(semantic.stage);
    const completed = finiteNumber(semantic.entries_done);
    const total = finiteNumber(semantic.entries_total);
    progress.push({
      index: "semantic",
      status: semantic.status,
      ...(sessionID ? { sessionID } : {}),
      ...(stage === undefined ? {} : { stage }),
      ...(completed === undefined ? {} : { completed }),
      ...(total === undefined ? {} : { total }),
    });
  }
  return progress;
}

function isStatusSubscribable(bridge: AftProjectTransport): bridge is StatusSubscribableTransport {
  return typeof (bridge as Partial<StatusSubscribableTransport>).subscribeStatus === "function";
}

/**
 * The root whose bridge answers status for this Location: the Location's own
 * directory, which is the root its tools resolve to (see `projectRootFor`,
 * which uses an OpenCode 2 runtime's `directory`). For a Location in a linked
 * git worktree that is the worktree. The project's canonical directory is the
 * main checkout, whose bridge (if any) holds another checkout's state, so
 * reading it would show the sidebar and footer "not initialized" or the wrong
 * project's counts (issue #387).
 */
function locationRoot(location: AftRpcLocation): string {
  return location.directory;
}

function placeholderStatus(
  startupState: "not_started" | "starting" = "not_started",
): Record<string, unknown> {
  return {
    success: true,
    status: "not_initialized",
    cache_role: "not_initialized",
    startup_state: startupState,
    message: startupState === "starting" ? "AFT is starting..." : NOT_STARTED_STATUS_TEXT,
  };
}

function restoreOwnProperty(
  target: object,
  key: PropertyKey,
  descriptor: PropertyDescriptor | undefined,
): void {
  if (descriptor) Object.defineProperty(target, key, descriptor);
  else Reflect.deleteProperty(target, key);
}

function taskSnapshot(reply: Record<string, unknown>, taskID: string, command: string) {
  if (
    reply.success === false &&
    (reply.code === "task_not_found" || reply.code === "task_erased")
  ) {
    return;
  }
  const { status } = reply;
  if (reply.success === true && reply.task_id === taskID) {
    switch (status) {
      case "starting":
      case "running":
      case "killing":
        return { active: true, status } as const;
      case "completed":
      case "failed":
      case "killed":
      case "timed_out":
      case "fate_unknown":
        return { active: false, status } as const;
    }
  }
  throw new Error(`${command} did not return a task snapshot`);
}

// Track Locations that have already registered RPC in this server process.
// On a server-side plugin reload for the same Location, a mounted TUI footer
// keeps its existing `statusInvalidated` subscription across the swap; emitting
// a one-shot invalidation on re-registration clears stale counts if the
// replacement starts cold (and pulls fresh counts if it starts already warm)
// without emitting spurious events on a cold initial boot.
const registeredLocations = new Set<string>();

/** Clear tracked registrations in tests so separate test cases sharing a path start clean. */
export function __resetRegisteredRpcLocationsForTest(): void {
  registeredLocations.clear();
}

function locationKey(location: AftRpcLocation): string {
  return `${canonicalizeProjectRoot(location.directory)}\0${location.workspaceID ?? ""}`;
}

export function registerAftRpc(
  context: AftRpcContext,
  location: AftRpcLocation,
  pool: AftTransportPool,
  toolContext?: PluginContext,
): Effect.Effect<RegisteredAftRpc, unknown, Scope.Scope> {
  return Effect.gen(function* () {
    const root = locationRoot(location);
    const canonicalRoot = canonicalizeProjectRoot(root);
    const matchesLocationRoot = (candidateRoot: string): boolean =>
      candidateRoot === root ||
      candidateRoot === canonicalRoot ||
      canonicalizeProjectRoot(candidateRoot) === canonicalRoot;
    let observedBridge: AftProjectTransport | null = null;
    let observedBridgeUnsubscribe: (() => void) | null = null;
    const wrappedBridges = new WeakMap<object, AftProjectTransport>();
    let disposed = false;
    let registration!: RpcRegistration;
    const resolveRootState = (
      bridge: AftProjectTransport | null,
    ): "not_started" | "starting" | "ready" => {
      if (!bridge) return "not_started";
      if (bridge.getStartupState) return bridge.getStartupState();
      return bridge.isStarting?.() ? "starting" : "ready";
    };
    const initialBridge = pool.getActiveBridgeForRoot(root);
    let rootState: "not_started" | "starting" | "ready" = resolveRootState(initialBridge);
    // Track whether any ready-state status read failed or was incomplete while the connection
    // stayed up. A subsequent successful `getStatus` from another reader
    // (e.g. sidebar or another session) must NOT clear this flag: the failed
    // reader itself still has no fresh counts until a Location-wide
    // `statusInvalidated` arrives on the next successful tool/command call (or
    // a lifecycle transition supersedes it).
    let statusReadNeedsRefresh = false;

    const emit = async (
      name: keyof typeof AftRpc.events,
      payload: Record<string, unknown>,
    ): Promise<void> => {
      if (disposed) return;
      await Effect.runPromise(registration.events.emit(name, payload));
    };

    const publishStatus = (snapshot: Record<string, unknown>): void => {
      const sessionID = sessionFromSnapshot(snapshot);
      void emit("statusInvalidated", sessionID ? { sessionID } : {}).catch(() => {});
      for (const event of indexProgressFromStatus(snapshot)) {
        void emit("indexProgress", event).catch(() => {});
      }
    };

    const clearObservedBridge = (): void => {
      observedBridgeUnsubscribe?.();
      observedBridgeUnsubscribe = null;
      observedBridge = null;
    };

    const observeBridge = (bridge: AftProjectTransport | null): void => {
      if (disposed || !bridge || !matchesLocationRoot(bridge.getCwd())) {
        return;
      }
      if (!isStatusSubscribable(bridge)) {
        if (observedBridge && observedBridge !== bridge) clearObservedBridge();
        return;
      }
      if (observedBridge === bridge) return;
      clearObservedBridge();
      observedBridge = bridge;
      observedBridgeUnsubscribe = bridge.subscribeStatus(publishStatus);
    };

    const syncRootActivation = (
      activeBridge?: AftProjectTransport | null,
      options?: { callSucceeded?: boolean },
    ): void => {
      if (disposed) return;
      const resolved =
        activeBridge !== undefined ? activeBridge : pool.getActiveBridgeForRoot(root);
      const nextState = resolveRootState(resolved);
      if (nextState === "not_started") {
        clearObservedBridge();
        statusReadNeedsRefresh = false;
        if (rootState !== "not_started") {
          rootState = "not_started";
          void emit("statusInvalidated", {}).catch(() => {});
        }
        return;
      }
      observeBridge(resolved);
      if (rootState !== nextState) {
        rootState = nextState;
        statusReadNeedsRefresh = false;
        // When a Location transitions between `not_started`, `starting`, and
        // `ready` (including Subc transports that do not expose `subscribeStatus`
        // and reconnects that reuse the same facade), broadcast a Location-wide
        // invalidation so every mounted footer/sidebar refreshes without remount.
        void emit("statusInvalidated", {}).catch(() => {});
        return;
      }
      if (nextState === "ready" && statusReadNeedsRefresh && options?.callSucceeded) {
        statusReadNeedsRefresh = false;
        void emit("statusInvalidated", {}).catch(() => {});
      }
    };

    const wrapTransport = (bridge: AftProjectTransport): AftProjectTransport => {
      const existing = wrappedBridges.get(bridge);
      if (existing) return existing;
      const wrapped = new Proxy(bridge, {
        get(target, prop, receiver) {
          if (prop === "toolCall") {
            return async (...args: Parameters<AftProjectTransport["toolCall"]>) => {
              let succeeded = false;
              try {
                const reply = await target.toolCall(...args);
                succeeded = matchesLocationRoot(target.getCwd()) && reply?.success !== false;
                return reply;
              } finally {
                syncRootActivation(undefined, { callSucceeded: succeeded });
              }
            };
          }
          if (prop === "send") {
            return async (...args: Parameters<AftProjectTransport["send"]>) => {
              let succeeded = false;
              try {
                const reply = await target.send(...args);
                succeeded =
                  matchesLocationRoot(target.getCwd()) &&
                  args[0] !== "status" &&
                  reply?.success !== false;
                return reply;
              } finally {
                syncRootActivation(undefined, { callSucceeded: succeeded });
              }
            };
          }
          const value = Reflect.get(target, prop, receiver);
          return typeof value === "function" ? value.bind(target) : value;
        },
      });
      wrappedBridges.set(bridge, wrapped);
      return wrapped;
    };

    const getStatus = (
      input: AftGetStatusInput,
    ): Effect.Effect<Record<string, unknown>, unknown> => {
      const passive = input.passive === true;
      const sessionID = input.sessionID || "rpc";
      const readStatus = (
        allowRetryOnReplacement: boolean,
      ): Effect.Effect<Record<string, unknown>, unknown> =>
        Effect.suspend(() => {
          const bridge = pool.getActiveBridgeForRoot(root);
          const state = resolveRootState(bridge);
          if (!bridge || state === "not_started") {
            syncRootActivation(null);
            return Effect.succeed(placeholderStatus("not_started"));
          }
          syncRootActivation(bridge);
          if (state === "starting") {
            return Effect.succeed(placeholderStatus("starting"));
          }

          // An invalidation can arrive without a push replacing the full
          // cache (notably on Subc). Passive readers share state in the TUI,
          // never through the cache used by the explicit status dialog.
          const cached = passive ? null : bridge.getCachedStatus();
          if (cached && sessionFromSnapshot(cached) === sessionID) {
            return Effect.succeed({ success: true, ...cached });
          }
          const requestToken = bridge.getStatusCacheToken ? bridge.getStatusCacheToken() : bridge;
          const params = passive ? { session_id: sessionID, passive } : { session_id: sessionID };
          return Effect.tryPromise({
            try: (signal) => bridge.send("status", params, { abortSignal: signal }),
            catch: (error) => {
              // If a status request failed (without being cancelled by the
              // reader) while this exact transport generation is still active
              // and ready, mark a pending refresh for the next successful tool
              // call. Do NOT clear this on another reader's successful status
              // read (e.g. sidebar or another session), because the failed
              // reader itself still has no fresh counts until the next
              // `statusInvalidated` event arrives.
              const isAbortError = error instanceof Error && error.name === "AbortError";
              const currentBridge = pool.getActiveBridgeForRoot(root);
              const currentToken = currentBridge
                ? currentBridge.getStatusCacheToken
                  ? currentBridge.getStatusCacheToken()
                  : currentBridge
                : null;
              if (
                !isAbortError &&
                currentBridge !== null &&
                currentBridge === bridge &&
                requestToken != null &&
                currentToken === requestToken &&
                resolveRootState(currentBridge) === "ready"
              ) {
                statusReadNeedsRefresh = true;
              }
              return error;
            },
          }).pipe(
            Effect.flatMap((response) => {
              // The TUI can outlive this registration across a server reload,
              // even if the replacement leases the very same warm bridge.
              if (passive && disposed) return Effect.fail(new Error("AFT Location disposed"));
              const currentBridge = pool.getActiveBridgeForRoot(root);
              const currentToken = currentBridge
                ? currentBridge.getStatusCacheToken
                  ? currentBridge.getStatusCacheToken()
                  : currentBridge
                : null;
              const isCurrentGeneration =
                currentBridge !== null &&
                currentBridge === bridge &&
                requestToken != null &&
                currentToken === requestToken;
              if (!isCurrentGeneration) {
                // The transport/connection/root generation changed while this
                // status request was in flight. Discard the stale reply instead
                // of caching or returning it; re-read once against the current
                // generation (or return the current placeholder if inactive).
                if (allowRetryOnReplacement) {
                  return readStatus(false);
                }
                const currentState = resolveRootState(currentBridge);
                return Effect.succeed(
                  placeholderStatus(currentState === "starting" ? "starting" : "not_started"),
                );
              }
              // Subc has no status push. Retry on the next successful tool call, not a timer.
              if (response.success === false || (passive && passiveStatusNeedsRefresh(response))) {
                statusReadNeedsRefresh = true;
              } else if (!passive) {
                currentBridge.cacheStatusSnapshot(response, requestToken);
              }
              return Effect.succeed(response);
            }),
          );
        });
      return readStatus(true);
    };

    const ownsSession = async (sessionID: string): Promise<boolean> => {
      if (
        typeof context.session?.get !== "function" ||
        context.location?.directory !== root ||
        context.location.workspaceID !== location.workspaceID
      ) {
        return false;
      }
      return (await getSessionDirectoryForEvent(context, sessionID, root)) === root;
    };

    // Only the bound session's active task IDs may reach the status and kill
    // commands; those commands also support broader task lookups for agents.
    const ownedTasks = async (sessionID: string, signal: AbortSignal) => {
      if (!toolContext || !(await ownsSession(sessionID))) {
        throw new Error("AFT background task session could not be verified");
      }
      const runtime = {
        sessionID,
        directory: root,
        directoryIsSessionRoot: true,
        effectAbort: signal,
      };
      const { success, task_ids: ids } = await callBashBridge(
        toolContext,
        runtime,
        "bash_owned_tasks",
      );
      if (
        success !== true ||
        !Array.isArray(ids) ||
        !ids.every((id): id is string => !!nonEmptyString(id))
      ) {
        throw new Error("bash_owned_tasks did not return active task IDs");
      }
      const status = (id: string) =>
        callBashBridge(toolContext, { ...runtime, observeBashStatus: true }, "bash_status", {
          task_id: id,
        });
      return { ids, runtime, status, context: toolContext };
    };

    registration = yield* context.rpc.register(AftRpc, {
      getStatus,
      getBackgroundTasks: ({ sessionID }) =>
        Effect.tryPromise(async (signal) => {
          const { ids, status } = await ownedTasks(sessionID, signal);
          const tasks = await Promise.all(
            ids.map(async (id): Promise<AftBackgroundTask | undefined> => {
              const reply = await status(id);
              if (!taskSnapshot(reply, id, "bash_status")?.active) return;
              const command = nonEmptyString(reply.command);
              const workdir = nonEmptyString(reply.workdir);
              const elapsedMs = finiteNumber(reply.elapsed_ms);
              return {
                id,
                ...(command === undefined ? {} : { command }),
                ...(workdir === undefined ? {} : { workdir }),
                ...(elapsedMs === undefined || elapsedMs < 0 ? {} : { elapsedMs }),
              };
            }),
          );
          return tasks.filter((task) => task !== undefined);
        }),
      stopBackgroundTask: ({ sessionID, taskID }) =>
        Effect.tryPromise(async (signal): Promise<AftStopBackgroundTaskResult> => {
          const { ids, runtime, status, context } = await ownedTasks(sessionID, signal);
          if (!ids.includes(taskID)) return { outcome: "not-active" };
          const before = taskSnapshot(await status(taskID), taskID, "bash_status");
          if (!before) return { outcome: "not-active" };
          if (before.status === "fate_unknown") {
            throw new Error("Background task outcome is unknown");
          }
          if (!before.active) return { outcome: "finished" };

          const reply = await callBashBridge(context, runtime, "bash_kill", { task_id: taskID });
          const after = taskSnapshot(reply, taskID, "bash_kill");
          if (!after) return { outcome: "not-active" };
          // A pending remote cancel isn't confirmation, and a natural exit can
          // win the race with the kill. Use the terminal result, not `success`.
          if (after.active || after.status === "fate_unknown") {
            throw new Error("Background task stop was not confirmed");
          }
          return { outcome: after.status === "killed" ? "stopped" : "finished" };
        }),
    });

    const ownGetBridge = Object.getOwnPropertyDescriptor(pool, "getBridge");
    const ownGetBridgeCanonical = Object.getOwnPropertyDescriptor(
      pool,
      "getBridgeForCanonicalRoot",
    );
    const ownSendCanonical = Object.getOwnPropertyDescriptor(pool, "sendForCanonicalRoot");
    const ownToolCall = Object.getOwnPropertyDescriptor(pool, "toolCall");
    const ownToolCallCanonical = Object.getOwnPropertyDescriptor(pool, "toolCallForCanonicalRoot");
    const getBridge = pool.getBridge;
    const getBridgeForCanonicalRoot = pool.getBridgeForCanonicalRoot;
    const sendForCanonicalRoot = pool.sendForCanonicalRoot;
    const toolCall = pool.toolCall;
    const toolCallForCanonicalRoot = pool.toolCallForCanonicalRoot;
    let inGetBridge = false;
    const observeAndWrapBridge = (bridge: AftProjectTransport): AftProjectTransport => {
      // Avoid re-entering `getActiveBridgeForRoot` when a pool's own
      // `getActiveBridgeForRoot` internally calls `this.getBridge(...)`
      // (e.g. RevivableTransportPool facade lookup).
      if (!inGetBridge) {
        inGetBridge = true;
        try {
          syncRootActivation();
        } finally {
          inGetBridge = false;
        }
      }
      // Keep status subscription attached to a matching-root facade returned
      // by `getBridge` (e.g. standalone BinaryBridge before its first spawn,
      // where `getActiveBridgeForRoot` is still null) so initial status pushes
      // arrive as soon as the process starts.
      observeBridge(bridge);
      return wrapTransport(bridge);
    };
    Object.defineProperty(pool, "getBridge", {
      configurable: true,
      writable: true,
      value(projectRoot: string) {
        const bridge = getBridge.call(pool, projectRoot);
        return observeAndWrapBridge(bridge);
      },
    });
    if (typeof getBridgeForCanonicalRoot === "function") {
      Object.defineProperty(pool, "getBridgeForCanonicalRoot", {
        configurable: true,
        writable: true,
        value(
          projectRoot: Parameters<NonNullable<AftTransportPool["getBridgeForCanonicalRoot"]>>[0],
        ) {
          const bridge = getBridgeForCanonicalRoot.call(pool, projectRoot);
          return observeAndWrapBridge(bridge);
        },
      });
    }
    if (typeof sendForCanonicalRoot === "function") {
      Object.defineProperty(pool, "sendForCanonicalRoot", {
        configurable: true,
        writable: true,
        async value(...args: Parameters<NonNullable<AftTransportPool["sendForCanonicalRoot"]>>) {
          let succeeded = false;
          try {
            const reply = await sendForCanonicalRoot.apply(pool, args);
            succeeded =
              matchesLocationRoot(args[0]) && args[1] !== "status" && reply?.success !== false;
            return reply;
          } finally {
            observeBridge(pool.getActiveBridgeForRoot(args[0]));
            syncRootActivation(undefined, { callSucceeded: succeeded });
          }
        },
      });
    }
    Object.defineProperty(pool, "toolCall", {
      configurable: true,
      writable: true,
      async value(...args: Parameters<AftTransportPool["toolCall"]>) {
        let succeeded = false;
        try {
          const reply = await toolCall.apply(pool, args);
          succeeded = matchesLocationRoot(args[0]) && reply?.success !== false;
          return reply;
        } finally {
          observeBridge(pool.getActiveBridgeForRoot(args[0]));
          syncRootActivation(undefined, { callSucceeded: succeeded });
        }
      },
    });
    if (typeof toolCallForCanonicalRoot === "function") {
      Object.defineProperty(pool, "toolCallForCanonicalRoot", {
        configurable: true,
        writable: true,
        async value(
          ...args: Parameters<NonNullable<AftTransportPool["toolCallForCanonicalRoot"]>>
        ) {
          let succeeded = false;
          try {
            const reply = await toolCallForCanonicalRoot.apply(pool, args);
            succeeded = matchesLocationRoot(args[0]) && reply?.success !== false;
            return reply;
          } finally {
            observeBridge(pool.getActiveBridgeForRoot(args[0]));
            syncRootActivation(undefined, { callSucceeded: succeeded });
          }
        },
      });
    }
    observeBridge(initialBridge);
    // Drive readiness/reconnect transitions directly from Location-level pool
    // lifecycle signals (forwarded through LocationBridgeLease and
    // RevivableTransportPool), so an in-flight first call under Subc, a
    // standalone spawn/configure transition, or a disconnect/reconnect with no
    // intermediate getStatus() still refreshes mounted footers immediately.
    const unsubscribeActivations = pool.subscribeBridgeActivations?.((activatedRoot) => {
      if (disposed || !matchesLocationRoot(activatedRoot)) return;
      syncRootActivation();
    });
    const unsubscribeEvictions = pool.subscribeBridgeEvictions?.((evictedRoot) => {
      if (disposed || !matchesLocationRoot(evictedRoot)) return;
      syncRootActivation();
    });

    const removeNotificationSink = registerNotificationSink({
      send(notification: RpcNotification) {
        if (notification.type !== "action") return;
        if (notification.payload.action !== "show-status-dialog") return;
        const sessionID = notification.sessionId ?? nonEmptyString(notification.payload.sessionId);
        void emit("showStatusDialog", sessionID ? { sessionID } : {}).catch(() => {});
      },
    });
    const forwardStatusChange = async (sessionID: string | undefined): Promise<void> => {
      // The compatibility bus is process-wide. Only sessionless invalidations
      // belong to every Location; a tagged one needs host ownership proof.
      if (sessionID === undefined) await emit("statusInvalidated", {});
      else if (await ownsSession(sessionID)) await emit("statusInvalidated", { sessionID });
    };
    const removeStatusChangeSink = registerStatusChangeSink({
      send({ sessionId }) {
        void forwardStatusChange(sessionId).catch(() => {});
      },
    });

    const locKey = locationKey(location);
    const isReloadRegistration = registeredLocations.has(locKey);
    registeredLocations.add(locKey);
    if (isReloadRegistration) {
      void emit("statusInvalidated", {}).catch(() => {});
    }

    return {
      emitStatusInvalidated: (payload = {}) => emit("statusInvalidated", payload),
      emitShowStatusDialog: (payload = {}) => emit("showStatusDialog", payload),
      emitIndexProgress: (payload) => emit("indexProgress", payload),
      emitHostToolOverlap: (payload) => emit("hostToolOverlap", payload),
      async dispose() {
        if (disposed) return;
        disposed = true;
        statusReadNeedsRefresh = false;
        removeNotificationSink();
        removeStatusChangeSink();
        unsubscribeActivations?.();
        unsubscribeEvictions?.();
        clearObservedBridge();
        restoreOwnProperty(pool, "getBridge", ownGetBridge);
        if (typeof getBridgeForCanonicalRoot === "function") {
          restoreOwnProperty(pool, "getBridgeForCanonicalRoot", ownGetBridgeCanonical);
        }
        if (typeof sendForCanonicalRoot === "function") {
          restoreOwnProperty(pool, "sendForCanonicalRoot", ownSendCanonical);
        }
        restoreOwnProperty(pool, "toolCall", ownToolCall);
        if (typeof toolCallForCanonicalRoot === "function") {
          restoreOwnProperty(pool, "toolCallForCanonicalRoot", ownToolCallCanonical);
        }
        await Effect.runPromise(registration.dispose);
      },
    };
  });
}

/**
 * Status endpoint for the config error state. There is no bridge to observe,
 * so every status request answers with the configuration error, which the
 * sidebar and footer render as one line.
 */
export function registerAftConfigErrorRpc(
  context: AftRpcContext,
  message: string,
  location?: AftRpcLocation,
): Effect.Effect<RegisteredAftRpc, unknown, Scope.Scope> {
  return Effect.gen(function* () {
    let disposed = false;
    const registration = yield* context.rpc.register(AftRpc, {
      getStatus: () => Effect.succeed(configErrorStatusSnapshot(message)),
      getBackgroundTasks: () => Effect.fail(new Error("AFT background tasks unavailable")),
      stopBackgroundTask: () => Effect.fail(new Error("AFT background tasks unavailable")),
    });
    const emit = async (
      name: keyof typeof AftRpc.events,
      payload: Record<string, unknown>,
    ): Promise<void> => {
      if (disposed) return;
      await Effect.runPromise(registration.events.emit(name, payload));
    };
    const resolvedLocation = location ?? context.location;
    if (resolvedLocation) {
      const locKey = locationKey(resolvedLocation);
      const isReloadRegistration = registeredLocations.has(locKey);
      registeredLocations.add(locKey);
      if (isReloadRegistration) {
        void emit("statusInvalidated", {}).catch(() => {});
      }
    }
    return {
      emitStatusInvalidated: (payload = {}) => emit("statusInvalidated", payload),
      emitShowStatusDialog: (payload = {}) => emit("showStatusDialog", payload),
      emitIndexProgress: (payload) => emit("indexProgress", payload),
      emitHostToolOverlap: (payload) => emit("hostToolOverlap", payload),
      async dispose() {
        if (disposed) return;
        disposed = true;
        await Effect.runPromise(registration.dispose);
      },
    };
  });
}
