import { afterEach, describe, expect, test } from "bun:test";

import type { AftProjectTransport, AftTransportPool } from "@cortexkit/aft-bridge";
import { Effect } from "effect";
import { AftRpc } from "../../src/rpc/contract.js";
import {
  type AftRpcContext,
  indexProgressFromStatus,
  registerAftRpc,
} from "../../src/rpc/register.js";
import {
  __resetRpcNotificationsForTest,
  pushNotification,
  pushStatusChange,
  type RpcStatusChange,
  registerStatusChangeSink,
} from "../../src/shared/rpc-notifications.js";
import { type AftStatusSnapshot, coerceAftStatus } from "../../src/shared/status.js";
import { formatAftStatusSegment } from "../../src/tui/v2-status.js";

type RpcEvent = { name: string; payload: Record<string, unknown> };
type GetStatus = (
  input: { sessionID?: string },
  context?: { signal?: AbortSignal },
) => Promise<Record<string, unknown>>;

class StatusBridge {
  snapshot: Record<string, unknown> | null;
  sends: Array<{
    command: string;
    params: Record<string, unknown> | undefined;
    options: { abortSignal?: AbortSignal } | undefined;
  }> = [];
  private listeners = new Set<(snapshot: Record<string, unknown>) => void>();

  constructor(snapshot: Record<string, unknown> | null) {
    this.snapshot = snapshot;
  }

  getCwd(): string {
    return "/work/project";
  }

  getCachedStatus(): Record<string, unknown> | null {
    return this.snapshot;
  }

  cacheStatusSnapshot(snapshot: Record<string, unknown>): void {
    this.snapshot = snapshot;
  }

  async send(
    command: string,
    params?: Record<string, unknown>,
    options?: { abortSignal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    this.sends.push({ command, params, options });
    return this.snapshot ?? { success: true, status: "ready" };
  }

  async toolCall(): Promise<never> {
    throw new Error("unused");
  }

  subscribeStatus(listener: (snapshot: Record<string, unknown>) => void): () => void {
    this.listeners.add(listener);
    if (this.snapshot) listener(this.snapshot);
    return () => this.listeners.delete(listener);
  }

  publish(snapshot: Record<string, unknown>): void {
    this.snapshot = snapshot;
    for (const listener of this.listeners) listener(snapshot);
  }
}

function hostHarness() {
  let getStatus: GetStatus | undefined;
  let registrations = 0;
  let disposals = 0;
  const clients = {
    tui: [] as RpcEvent[],
    desktop: [] as RpcEvent[],
    sdk: [] as RpcEvent[],
  };
  const context: AftRpcContext = {
    rpc: {
      register(definition, handlers) {
        return Effect.sync(() => {
          expect(definition).toBe(AftRpc);
          registrations += 1;
          getStatus = (input, context) =>
            Effect.runPromise(handlers.getStatus(input), { signal: context?.signal });
          return {
            events: {
              emit(name, payload) {
                return Effect.sync(() => {
                  for (const events of Object.values(clients)) events.push({ name, payload });
                });
              },
            },
            dispose: Effect.sync(() => {
              disposals += 1;
            }),
          };
        });
      },
    },
  };
  return {
    context,
    clients,
    getStatus: () => {
      if (!getStatus) throw new Error("getStatus was not registered");
      return getStatus;
    },
    registrations: () => registrations,
    disposals: () => disposals,
  };
}

function poolHarness(bridge: StatusBridge | null): AftTransportPool {
  return {
    getBridge: () => {
      if (!bridge) throw new Error("cold bridge should not be created by getStatus");
      return bridge;
    },
    getActiveBridgeForRoot: () => bridge,
    activeBridges: () => (bridge ? [bridge] : []),
    toolCall: async () => ({ success: true, text: "ok" }),
    setConfigureOverride: () => {},
    reconfigure: async () => {},
    replaceBinary: async (path) => path,
    isShutdown: () => false,
    shutdown: async () => {},
    closeSession: async () => {},
  } as AftTransportPool;
}

function statusSnapshot(sessionID = "ses_1"): Record<string, unknown> {
  return {
    success: true,
    session: { id: sessionID },
    search_index: { status: "ready", files: 12 },
    semantic_index: {
      status: "loading",
      stage: "embedding",
      entries_done: 4,
      entries_total: 10,
    },
  };
}

async function settleEmits(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

afterEach(() => __resetRpcNotificationsForTest());

describe("registerAftRpc", () => {
  test("keeps cold status reads lazy and round-trips warm status", async () => {
    const coldHost = hostHarness();
    const cold = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(coldHost.context, { directory: "/work/project" }, poolHarness(null)),
      ),
    );
    const coldStatus = await coldHost.getStatus()({ sessionID: "ses_cold" });
    expect(coldStatus).toMatchObject({
      success: true,
      cache_role: "not_initialized",
      startup_state: "not_started",
    });
    expect(formatAftStatusSegment(coerceAftStatus(coldStatus))).toBeNull();
    await cold.dispose();

    const bridge = new StatusBridge(statusSnapshot());
    const warmHost = hostHarness();
    const warm = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(warmHost.context, { directory: "/work/project" }, poolHarness(bridge)),
      ),
    );
    expect(await warmHost.getStatus()({ sessionID: "ses_1" })).toMatchObject({
      success: true,
      session: { id: "ses_1" },
    });
    expect(bridge.sends).toEqual([]);
    await warm.dispose();
  });

  test("emits Location-wide statusInvalidated when a lazy Subc-style transport activates via getBridge().toolCall/send or reconnects", async () => {
    // Subc transports do not expose `subscribeStatus`, and OpenCode 2's
    // LocationBridgeLease reaches them via `getBridge(root).toolCall()` /
    // `getBridge(root).send()` where `getBridge()` returns synchronously before
    // the connection opens. Verify both initial lazy activation (broadcast
    // without sessionID so sibling sessions in the same Location refresh too)
    // and re-activation after returning to `not_started` while reusing the
    // same facade instance.
    let connected = false;
    const subcFacade: AftProjectTransport = {
      async send(command) {
        if (command !== "status") connected = true;
        return {
          ...statusSnapshot("ses_first"),
          cache_role: "main",
          status_bar: { errors: 1, warnings: 2, todos: 3 },
        };
      },
      async toolCall() {
        connected = true;
        return { success: true, text: "ok" };
      },
      getCwd: () => "/work/project",
      getCachedStatus: () => null,
      cacheStatusSnapshot() {},
    };
    const pool = {
      ...poolHarness(null),
      getBridge: () => subcFacade,
      // Mirrors RevivableTransportPool where getActiveBridgeForRoot calls
      // this.getBridge(...) once connected — must not recurse infinitely.
      getActiveBridgeForRoot(dir: string) {
        if (dir !== "/work/project" || !connected) return null;
        return this.getBridge(dir);
      },
    } as AftTransportPool;
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(registerAftRpc(host.context, { directory: "/work/project" }, pool)),
    );

    const before = await host.getStatus()({ sessionID: "ses_first" });
    expect(before).toMatchObject({ startup_state: "not_started" });
    expect(formatAftStatusSegment(coerceAftStatus(before))).toBeNull();
    expect(host.clients.tui).toEqual([]);

    // First lazy tool call goes through getBridge().toolCall() (V2 lease path).
    await pool.getBridge("/work/project").toolCall("ses_first", "aft_outline", {});
    await settleEmits();

    expect(host.clients.tui).toEqual([{ name: "statusInvalidated", payload: {} }]);

    const after = await host.getStatus()({ sessionID: "ses_first" });
    expect(formatAftStatusSegment(coerceAftStatus(after))).toBe("AFT E1 W2 | T3");

    // A second call while still active must not spam duplicate invalidations.
    await pool.getBridge("/work/project").toolCall("ses_first", "aft_outline", {});
    await settleEmits();
    expect(host.clients.tui).toHaveLength(1);

    // If the connection drops back to `not_started` and later reconnects on
    // the same facade via `.send()`, a fresh invalidation must fire.
    connected = false;
    expect(await host.getStatus()({ sessionID: "ses_second" })).toMatchObject({
      startup_state: "not_started",
    });
    await pool.getBridge("/work/project").send("ping");
    await settleEmits();
    expect(host.clients.tui).toHaveLength(2);
    expect(host.clients.tui[1]).toEqual({ name: "statusInvalidated", payload: {} });

    // A concurrent getStatus() observing the cold->active transition while a
    // tool call is still in flight must also emit the Location-wide broadcast
    // so sibling sessions that previously saw `not_started` refresh.
    connected = false;
    expect(await host.getStatus()({ sessionID: "ses_a" })).toMatchObject({
      startup_state: "not_started",
    });
    connected = true;
    await host.getStatus()({ sessionID: "ses_b" });
    await settleEmits();
    expect(host.clients.tui).toHaveLength(3);
    expect(host.clients.tui[2]).toEqual({ name: "statusInvalidated", payload: {} });

    await registered.dispose();
  });

  test("does not resubscribe or emit after dispose when an in-flight toolCall settles late", async () => {
    let subscriptions = 0;
    let resolveCall!: () => void;
    const bridge: AftProjectTransport & {
      subscribeStatus(listener: (snapshot: Record<string, unknown>) => void): () => void;
    } = {
      async send() {
        return statusSnapshot();
      },
      toolCall() {
        return new Promise((resolve) => {
          resolveCall = () => resolve({ success: true, text: "ok" });
        });
      },
      getCwd: () => "/work/project",
      getCachedStatus: () => null,
      cacheStatusSnapshot() {},
      subscribeStatus() {
        subscriptions += 1;
        return () => {
          subscriptions -= 1;
        };
      },
    };
    let active: typeof bridge | null = null;
    const pool = {
      ...poolHarness(null),
      getBridge: () => bridge,
      getActiveBridgeForRoot: () => active,
    } as AftTransportPool;
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(registerAftRpc(host.context, { directory: "/work/project" }, pool)),
    );

    const inflight = pool.getBridge("/work/project").toolCall("ses_late", "aft_outline", {});
    expect(subscriptions).toBe(1);

    await registered.dispose();
    expect(subscriptions).toBe(0);

    active = bridge;
    resolveCall();
    await inflight;
    await settleEmits();
    expect(subscriptions).toBe(0);
    expect(host.clients.tui).toEqual([]);
  });

  test("threads RPC cancellation into an uncached status request", async () => {
    const bridge = new StatusBridge(statusSnapshot("ses_other"));
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: "/work/project" }, poolHarness(bridge)),
      ),
    );
    const controller = new AbortController();
    const handler = host.getStatus();

    await handler({ sessionID: "ses_requested" }, { signal: controller.signal });

    expect(bridge.sends).toEqual([
      {
        command: "status",
        params: { session_id: "ses_requested" },
        options: { abortSignal: controller.signal },
      },
    ]);
    await registered.dispose();
  });

  test("fans index progress to TUI, Desktop, and headless SDK clients", async () => {
    const bridge = new StatusBridge(null);
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: "/work/project" }, poolHarness(bridge)),
      ),
    );

    bridge.publish(statusSnapshot("ses_progress"));
    await host.getStatus()({ sessionID: "ses_progress" });
    await settleEmits();

    for (const events of Object.values(host.clients)) {
      expect(events).toContainEqual({
        name: "indexProgress",
        payload: {
          index: "semantic",
          status: "loading",
          sessionID: "ses_progress",
          stage: "embedding",
          completed: 4,
          total: 10,
        },
      });
    }
    await registered.dispose();
  });

  test("a Location in a linked worktree reads status and footer counts from the worktree's bridge", async () => {
    // The host hands a Location its own directory plus the project's canonical
    // directory, which for a linked git worktree is the main checkout. Tools
    // in that Location run on the worktree's bridge, so status must too.
    const withCounts = (sessionID: string, errors: number) => ({
      ...statusSnapshot(sessionID),
      cache_role: "main",
      status_bar: {
        errors,
        warnings: 0,
        todos: 0,
      },
    });
    const worktreeBridge = new StatusBridge(withCounts("ses_wt", 1));
    const mainBridge = new StatusBridge(withCounts("ses_wt", 9));
    const bridges = new Map([
      ["/work/linked", worktreeBridge],
      ["/work/main", mainBridge],
    ]);
    const askedRoots: string[] = [];
    const pool = {
      ...poolHarness(null),
      getActiveBridgeForRoot: (root: string) => {
        askedRoots.push(root);
        return bridges.get(root) ?? null;
      },
      activeBridges: () => [...bridges.values()],
    } as AftTransportPool;
    const location = {
      directory: "/work/linked",
      project: { directory: "/work/linked", canonical: "/work/main" },
    };
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(registerAftRpc(host.context, location, pool)),
    );

    const status = await host.getStatus()({ sessionID: "ses_wt" });
    expect(status).toMatchObject({ status_bar: { errors: 1 } });
    // The V2 footer renders its counts from this same status response.
    expect(formatAftStatusSegment(status as AftStatusSnapshot)).toBe("AFT E1 W0 | T0");
    expect(askedRoots).not.toContain("/work/main");
    await registered.dispose();
  });

  test("maps the private dialog notification onto the typed event without a socket", async () => {
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: "/work/project" }, poolHarness(null)),
      ),
    );

    pushNotification(
      "action",
      { action: "show-status-dialog", sessionId: "ses_dialog" },
      "ses_dialog",
    );
    await settleEmits();
    expect(host.clients.tui).toContainEqual({
      name: "showStatusDialog",
      payload: { sessionID: "ses_dialog" },
    });
    await registered.dispose();
  });

  test("routes a tagged status invalidation only to the owning Location", async () => {
    const owner = { directory: "/work/project", workspaceID: "owner" };
    const other = { ...owner, workspaceID: "other" };
    const sessionID = "ses_location_invalidation";
    const session = { get: () => Effect.succeed({ location: owner }) };
    const ownerHost = hostHarness();
    const otherHost = hostHarness();
    const ownerRpc = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(
          { ...ownerHost.context, location: owner, session },
          owner,
          poolHarness(null),
        ),
      ),
    );
    const otherRpc = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(
          { ...otherHost.context, location: other, session },
          other,
          poolHarness(null),
        ),
      ),
    );
    const legacyEvents: RpcStatusChange[] = [];
    const unregister = registerStatusChangeSink({ send: (event) => legacyEvents.push(event) });
    try {
      pushStatusChange(sessionID);
      await new Promise<void>((resolve) => setImmediate(resolve));

      expect(ownerHost.clients.tui).toEqual([
        { name: "statusInvalidated", payload: { sessionID } },
      ]);
      expect(otherHost.clients.tui).toEqual([]);
      expect(legacyEvents).toEqual([{ sessionId: sessionID }]);

      pushStatusChange();
      await settleEmits();
      expect(ownerHost.clients.tui.at(-1)).toEqual({ name: "statusInvalidated", payload: {} });
      expect(otherHost.clients.tui).toEqual([{ name: "statusInvalidated", payload: {} }]);
      expect(legacyEvents).toEqual([{ sessionId: sessionID }, {}]);
    } finally {
      unregister();
      await ownerRpc.dispose();
      await otherRpc.dispose();
    }
  });

  test("re-registers after Location reload and disposes each supervisor registration", async () => {
    const host = hostHarness();
    const first = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: "/work/project" }, poolHarness(null)),
      ),
    );
    await first.emitIndexProgress({ index: "search", status: "building", completed: 1 });
    await first.dispose();

    const reloaded = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: "/work/project" }, poolHarness(null)),
      ),
    );
    await reloaded.emitIndexProgress({ index: "search", status: "ready", completed: 12 });
    await reloaded.dispose();

    expect(host.registrations()).toBe(2);
    expect(host.disposals()).toBe(2);
    expect(host.clients.sdk.filter(({ name }) => name === "indexProgress")).toEqual([
      { name: "indexProgress", payload: { index: "search", status: "building", completed: 1 } },
      { name: "indexProgress", payload: { index: "search", status: "ready", completed: 12 } },
    ]);
  });

  test("extracts progress payloads from status snapshots", () => {
    expect(indexProgressFromStatus(statusSnapshot("ses_extract"))).toEqual([
      { index: "search", status: "ready", sessionID: "ses_extract", completed: 12 },
      {
        index: "semantic",
        status: "loading",
        sessionID: "ses_extract",
        stage: "embedding",
        completed: 4,
        total: 10,
      },
    ]);
  });
});
