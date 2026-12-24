import { afterEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  type AftProjectTransport,
  type AftTransportPool,
  acquireBridge,
  BridgePool,
  RevivableTransportPool,
  releaseBridge,
  SubcTransportPool,
} from "@cortexkit/aft-bridge";
import { SocketClosedError } from "@cortexkit/subc-client";
import { Effect } from "effect";
import { type AftGetStatusInput, AftRpc } from "../../src/rpc/contract.js";
import {
  __resetRegisteredRpcLocationsForTest,
  type AftRpcContext,
  indexProgressFromStatus,
  registerAftConfigErrorRpc,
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
  input: AftGetStatusInput,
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

afterEach(() => {
  __resetRpcNotificationsForTest();
  __resetRegisteredRpcLocationsForTest();
});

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
    // the same facade via `.send()`, loss invalidates stale status and
    // reconnect emits a fresh invalidation.
    connected = false;
    expect(await host.getStatus()({ sessionID: "ses_second" })).toMatchObject({
      startup_state: "not_started",
    });
    await settleEmits();
    expect(host.clients.tui).toHaveLength(2);
    expect(host.clients.tui[1]).toEqual({ name: "statusInvalidated", payload: {} });
    await pool.getBridge("/work/project").send("ping");
    await settleEmits();
    expect(host.clients.tui).toHaveLength(3);
    expect(host.clients.tui[2]).toEqual({ name: "statusInvalidated", payload: {} });

    // A concurrent getStatus() observing the cold->active transition while a
    // tool call is still in flight must also emit the Location-wide broadcast
    // so sibling sessions that previously saw `not_started` refresh.
    connected = false;
    expect(await host.getStatus()({ sessionID: "ses_a" })).toMatchObject({
      startup_state: "not_started",
    });
    await settleEmits();
    expect(host.clients.tui).toHaveLength(4);
    connected = true;
    await host.getStatus()({ sessionID: "ses_b" });
    await settleEmits();
    expect(host.clients.tui).toHaveLength(5);
    expect(host.clients.tui[4]).toEqual({ name: "statusInvalidated", payload: {} });

    await registered.dispose();
  });

  for (const reapingEnabled of [false, true]) {
    test(`LocationBridgeLease over SubcTransportPool (reaper=${reapingEnabled}) emits statusInvalidated while first call is in flight and refreshes status across disconnect/reconnect without intermediate getStatus`, async () => {
      const projectRoot = mkdtempSync(join(tmpdir(), "aft-subc-lease-rpc-"));
      const envelope = (flat: Record<string, unknown>) => ({
        content: [{ type: "text", text: flat.text ?? "" }],
        isError: flat.success === false,
        structuredContent: flat,
      });

      let resolveInflight!: () => void;
      let firstCallEntered!: () => void;
      const firstCallStarted = new Promise<void>((resolve) => {
        firstCallEntered = resolve;
      });
      let resolveReconnectInflight!: () => void;
      let reconnectCallEntered!: () => void;
      const reconnectCallStarted = new Promise<void>((resolve) => {
        reconnectCallEntered = resolve;
      });
      let connectCount = 0;
      let closedClients = 0;
      let statusRequestCount = 0;
      let lastStatusArgs: unknown;
      let failNextRequestWithSocketClosed = false;
      let failNextStatusRead = false;
      let skipNextDiagnostics = false;

      const makeFakeClient = (generation: number) => {
        let nextChannel = 1;
        const client = {
          async routeOpen() {
            const ch = nextChannel++;
            return { channel: ch, epoch: ch };
          },
          async request(_route: unknown, rawBody: unknown) {
            const body = rawBody as { name?: string; arguments?: { session_id?: string } };
            if (body?.name === "status") {
              statusRequestCount += 1;
              lastStatusArgs = body.arguments;
              if (failNextStatusRead) {
                failNextStatusRead = false;
                throw new Error("transient status read failure");
              }
              if (skipNextDiagnostics) {
                skipNextDiagnostics = false;
                return envelope({
                  ...statusSnapshot(body.arguments?.session_id),
                  cache_role: "main",
                  lsp_servers: 1,
                  status_bar_values: {
                    diagnostics: "pending",
                    diagnostics_reason: "lsp_manager_busy",
                    errors: null,
                    warnings: null,
                    todos: 3,
                  },
                });
              }
              return envelope({
                ...statusSnapshot(body.arguments?.session_id ?? "ses_live"),
                cache_role: "main",
                status_bar: { errors: generation, warnings: 2, todos: 3 },
              });
            }
            if (failNextRequestWithSocketClosed) {
              failNextRequestWithSocketClosed = false;
              throw new SocketClosedError("daemon restarted");
            }
            if (generation === 1 && body?.name === "aft_outline") {
              firstCallEntered();
              await new Promise<void>((resolve) => {
                resolveInflight = resolve;
              });
            }
            if (generation === 2 && body?.name === "aft_outline") {
              reconnectCallEntered();
              await new Promise<void>((resolve) => {
                resolveReconnectInflight = resolve;
              });
            }
            return envelope({ success: true, text: "ok" });
          },
          subscribe() {
            return {
              closed: new Promise<void>(() => {}),
              unsubscribe() {},
            };
          },
          async closeRouteChannel() {},
          close() {
            closedClients += 1;
          },
        };
        return client;
      };

      const subcPool = new SubcTransportPool({
        connectionFile: "/fake/subc-connection.json",
        harness: "opencode",
        reapingEnabled,
        demandCheck: () => true,
        connect: async () => {
          connectCount += 1;
          return makeFakeClient(connectCount) as never;
        },
      });
      const revivable = new RevivableTransportPool(subcPool, async () => subcPool);
      const lease = await acquireBridge(
        projectRoot,
        {
          harness: "opencode",
          binaryPath: "/fixture/aft",
          poolOptions: {},
          configOverrides: {},
          subcConnectionFile: "/fake/subc-connection.json",
        },
        { createPool: async () => revivable },
      );

      // Register a throwing lifecycle listener ahead of RPC to verify listener
      // isolation never suppresses downstream listeners or client.close().
      const unsubThrowing = lease.subscribeBridgeEvictions?.(() => {
        throw new Error("boom in eviction listener");
      });

      const host = hostHarness();
      const registered = await Effect.runPromise(
        Effect.scoped(registerAftRpc(host.context, { directory: projectRoot }, lease)),
      );

      try {
        // Cold state before any tool call: hidden footer, no invalidations yet.
        const before = await host.getStatus()({ sessionID: "ses_live" });
        expect(before).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(before))).toBeNull();
        expect(host.clients.tui).toEqual([]);

        // Scenario 1: First long-running tool call is still in flight on a
        // retained Subc facade. Once Subc connects, Location-level activation
        // fires immediately without waiting for the tool call to settle.
        const retainedFacade = lease.getBridge(projectRoot);
        const inflight = retainedFacade.toolCall("ses_live", "aft_outline", {});
        await firstCallStarted;
        await settleEmits();

        expect(connectCount).toBe(1);
        expect(host.clients.tui).toEqual([{ name: "statusInvalidated", payload: {} }]);
        const activeBeforeDrop = lease.getActiveBridgeForRoot(projectRoot);
        const tokenBeforeDrop = activeBeforeDrop?.getStatusCacheToken?.();
        expect(activeBeforeDrop).not.toBeNull();
        expect(tokenBeforeDrop).not.toBeNull();

        const during = await host.getStatus()({ sessionID: "ses_live" });
        expect(formatAftStatusSegment(coerceAftStatus(during))).toBe("AFT E1 W2 | T3");
        expect(statusRequestCount).toBe(1);

        // Completing the first call must not emit a redundant activation event.
        resolveInflight();
        await inflight;
        await settleEmits();
        expect(host.clients.tui).toHaveLength(1);

        // Scenario 2: Bridge disconnects and later reconnects on the SAME
        // retained facade (never re-calling `lease.getBridge()`, which could
        // reset state on its own) with NO intermediate getStatus() read while
        // disconnected. Loss immediately invalidates mounted footers so stale
        // counts do not linger on screen, and reconnect fires a fresh
        // invalidation so same-session status reads fetch the new connection's
        // counts.
        failNextRequestWithSocketClosed = true;
        await expect(retainedFacade.toolCall("ses_live", "aft_outline", {})).rejects.toThrow();
        await settleEmits();
        expect(closedClients).toBe(1);
        expect(lease.getActiveBridgeForRoot(projectRoot)).toBeNull();
        expect(retainedFacade.getCachedStatus()).toBeNull();
        expect(host.clients.tui).toHaveLength(2);
        expect(host.clients.tui[1]).toEqual({ name: "statusInvalidated", payload: {} });

        // Next call reconnects directly on the same retained facade (no getStatus() in between).
        // Hold the reconnecting call in flight so we prove the transport reconnect
        // event itself emits statusInvalidated (not the wrapped call's finally block).
        const reconnectCall = retainedFacade.toolCall("ses_live", "aft_outline", {});
        await reconnectCallStarted;
        await settleEmits();
        expect(connectCount).toBe(2);
        expect(host.clients.tui).toHaveLength(3);
        expect(host.clients.tui[2]).toEqual({ name: "statusInvalidated", payload: {} });
        const activeAfterReconnect = lease.getActiveBridgeForRoot(projectRoot);
        expect(activeAfterReconnect?.getStatusCacheToken?.()).not.toBe(tokenBeforeDrop);
        // A late cache write carrying the old token must be rejected on the new connection.
        retainedFacade.cacheStatusSnapshot(during, tokenBeforeDrop);
        expect(retainedFacade.getCachedStatus()).toBeNull();

        resolveReconnectInflight();
        await reconnectCall;
        await settleEmits();
        // Completing the reconnect call must not emit a duplicate invalidation.
        expect(host.clients.tui).toHaveLength(3);

        // Scenario 3: First status read after reconnect fails while the connection
        // stays up, AND a second reader (e.g. sidebar or another session) reads
        // status successfully before the next tool call. That sibling read must
        // NOT cancel the footer's retry — the next successful tool call on the
        // same connection still emits statusInvalidated so the failed footer
        // gets fresh counts.
        failNextStatusRead = true;
        await expect(host.getStatus()({ sessionID: "ses_live" })).rejects.toThrow(
          "transient status read failure",
        );
        expect(statusRequestCount).toBe(2);
        expect(host.clients.tui).toHaveLength(3);

        // Second reader (e.g. sidebar / another session) succeeds in between:
        // first an uncached read for another session, then a cached hit for it.
        const siblingOtherSession = await host.getStatus()({ sessionID: "ses_sidebar" });
        expect(statusRequestCount).toBe(3);
        expect(formatAftStatusSegment(coerceAftStatus(siblingOtherSession))).toBe("AFT E2 W2 | T3");
        // Same-session sibling reader (e.g. sidebar in `ses_live`) also succeeds.
        const siblingSameSession = await host.getStatus()({ sessionID: "ses_live" });
        expect(statusRequestCount).toBe(4);
        expect(formatAftStatusSegment(coerceAftStatus(siblingSameSession))).toBe("AFT E2 W2 | T3");
        // Cached hit on `ses_live` must also not cancel the pending footer invalidation.
        const siblingCached = await host.getStatus()({ sessionID: "ses_live" });
        expect(statusRequestCount).toBe(4);
        expect(formatAftStatusSegment(coerceAftStatus(siblingCached))).toBe("AFT E2 W2 | T3");
        expect(host.clients.tui).toHaveLength(3);

        // Next successful tool call emits statusInvalidated so the failed footer refreshes.
        await retainedFacade.toolCall("ses_live", "aft_zoom", {});
        await settleEmits();
        expect(host.clients.tui).toHaveLength(4);
        expect(host.clients.tui[3]).toEqual({ name: "statusInvalidated", payload: {} });

        const afterReconnect = await host.getStatus()({ sessionID: "ses_live" });
        expect(statusRequestCount).toBe(4);
        expect(formatAftStatusSegment(coerceAftStatus(afterReconnect))).toBe("AFT E2 W2 | T3");

        // The Subc facade can keep a same-session full snapshot indefinitely.
        // A passive invalidation must read through it, without replacing it.
        const full = retainedFacade.getCachedStatus();
        expect(full).not.toBeNull();
        await host.getStatus()({ sessionID: "ses_live", passive: true });
        expect(statusRequestCount).toBe(5);
        expect(lastStatusArgs).toEqual({ session_id: "ses_live", passive: true });
        expect(retainedFacade.getCachedStatus()).toBe(full);

        // A further successful call after the invalidation was sent must not keep re-invalidating.
        await retainedFacade.toolCall("ses_live", "aft_zoom", {});
        await settleEmits();
        expect(host.clients.tui).toHaveLength(4);

        // The manager was busy for diagnostics but free for the later server
        // count. Subc has no push to recover the missing counts.
        skipNextDiagnostics = true;
        const input = { sessionID: "ses_live", passive: true };
        const busy = await host.getStatus()(input);
        expect(busy.lsp_servers).toBe(1);
        expect(formatAftStatusSegment(coerceAftStatus(busy))).toBe("AFT E? W? | T3");
        expect(host.clients.tui).toHaveLength(4);
        await retainedFacade.toolCall("ses_live", "aft_zoom", {});
        await settleEmits();
        expect(host.clients.tui.slice(4)).toEqual([{ name: "statusInvalidated", payload: {} }]);
        const recovered = await host.getStatus()(input);
        expect(statusRequestCount).toBe(7);
        expect(formatAftStatusSegment(coerceAftStatus(recovered))).toBe("AFT E2 W2 | T3");
        await retainedFacade.toolCall("ses_live", "aft_zoom", {});
        await settleEmits();
        expect(host.clients.tui).toHaveLength(5);
        expect(retainedFacade.getCachedStatus()).toBe(full);
      } finally {
        unsubThrowing?.();
        await registered.dispose();
        await releaseBridge(lease);
        rmSync(projectRoot, { recursive: true, force: true });
      }
    });
  }

  for (const passive of [false, true]) {
    test(`discards a late reply across pool replacement and retries with the same status view (passive=${passive})`, () =>
      verifyStatusReplacement(passive));
  }

  async function verifyStatusReplacement(passive: boolean) {
    const projectRoot = mkdtempSync(join(tmpdir(), "aft-late-status-replace-"));
    const envelope = (flat: Record<string, unknown>) => ({
      content: [{ type: "text", text: flat.text ?? "" }],
      isError: flat.success === false,
      structuredContent: flat,
    });

    let releaseOldStatus!: () => void;
    let oldStatusInflight!: () => void;
    const oldStatusReached = new Promise<void>((resolve) => {
      oldStatusInflight = resolve;
    });
    let poolIndex = 0;
    const statusRequestsByPool = new Map<number, number>();
    const statusViews: Array<boolean | undefined> = [];

    const buildPool = (id: number) =>
      new SubcTransportPool({
        connectionFile: "/fake/subc-connection.json",
        harness: "opencode",
        reapingEnabled: false,
        demandCheck: () => true,
        connect: async () => {
          let nextChannel = 1;
          return {
            async routeOpen() {
              const ch = nextChannel++;
              return { channel: ch, epoch: ch };
            },
            async request(_route: unknown, rawBody: unknown) {
              const body = rawBody as { name?: string; arguments?: { passive?: boolean } };
              if (body?.name === "status") {
                statusViews.push(body.arguments?.passive);
                statusRequestsByPool.set(id, (statusRequestsByPool.get(id) ?? 0) + 1);
                if (id === 1) {
                  oldStatusInflight();
                  await new Promise<void>((resolve) => {
                    releaseOldStatus = resolve;
                  });
                }
                return envelope({
                  ...statusSnapshot("ses_replace"),
                  cache_role: "main",
                  status_bar: { errors: id * 10, warnings: 0, todos: 0 },
                });
              }
              return envelope({ success: true, text: "ok" });
            },
            subscribe() {
              return {
                closed: new Promise<void>(() => {}),
                unsubscribe() {},
              };
            },
            async closeRouteChannel() {},
            close() {},
          } as never;
        },
      });

    const initialPool = buildPool(++poolIndex);
    const revivable = new RevivableTransportPool(initialPool, async () => buildPool(++poolIndex));
    const lease = await acquireBridge(
      projectRoot,
      {
        harness: "opencode",
        binaryPath: "/fixture/aft",
        poolOptions: {},
        configOverrides: {},
        subcConnectionFile: "/fake/subc-connection.json",
      },
      { createPool: async () => revivable },
    );

    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(registerAftRpc(host.context, { directory: projectRoot }, lease)),
    );

    try {
      const facade = lease.getBridge(projectRoot);
      await facade.toolCall("ses_replace", "aft_outline", {});
      await settleEmits();

      // Start a status read on pool #1 (clientConnectionEpoch = 1) and hold it in flight.
      const staleStatusPromise = host.getStatus()({ sessionID: "ses_replace", passive });
      await oldStatusReached;

      // Shut down pool #1 and revive pool #2 (whose fresh clientConnectionEpoch is ALSO 1).
      await initialPool.shutdown("replaced");
      await settleEmits();
      await facade.toolCall("ses_replace", "aft_outline", {});
      await settleEmits();
      expect(poolIndex).toBe(2);

      // Now let the old pool #1 status response arrive late. Neither the
      // returned RPC reply nor pool #2's cache may use the stale pool #1 data
      // even though both pools have epoch === 1.
      releaseOldStatus();
      const resolvedReply = await staleStatusPromise;
      expect(statusRequestsByPool.get(2)).toBe(1);
      expect(statusViews).toEqual(passive ? [true, true] : [undefined, undefined]);
      expect(formatAftStatusSegment(coerceAftStatus(resolvedReply))).toBe("AFT E20 W0 | T0");

      // An explicit read after a passive retry must still fetch full details.
      if (passive) expect(facade.getCachedStatus()).toBeNull();
      const full = await host.getStatus()({ sessionID: "ses_replace" });
      expect(statusRequestsByPool.get(2)).toBe(passive ? 2 : 1);
      expect(statusViews.at(-1)).toBeUndefined();
      expect(formatAftStatusSegment(coerceAftStatus(full))).toBe("AFT E20 W0 | T0");
    } finally {
      await registered.dispose();
      await releaseBridge(lease);
      rmSync(projectRoot, { recursive: true, force: true });
    }
  }

  test.skipIf(process.platform === "win32")(
    "real BinaryBridge over RevivableTransportPool + LocationBridgeLease handles cold omission, configure timeout/failure, crash respawn, child death invalidation, and late status across replacement",
    async () => {
      const projectRoot = mkdtempSync(join(tmpdir(), "aft-real-binary-rpc-"));
      const scriptPath = join(projectRoot, "fake-aft.js");
      const gateFile = join(projectRoot, "configure-gate");
      const failConfigureFile = join(projectRoot, "configure-fail");
      const statusGateFile = join(projectRoot, "status-gate");
      const statusEnteredFile = join(projectRoot, "status-entered");
      const readyMarker = join(projectRoot, "configure-entered");
      const bootCounterFile = join(projectRoot, "boot-count");
      const pidFile = join(projectRoot, "child-pid");
      writeFileSync(
        scriptPath,
        `#!/usr/bin/env node
const fs = require("node:fs");
const readline = require("node:readline");
const gateFile = ${JSON.stringify(gateFile)};
const failConfigureFile = ${JSON.stringify(failConfigureFile)};
const statusGateFile = ${JSON.stringify(statusGateFile)};
const statusEnteredFile = ${JSON.stringify(statusEnteredFile)};
const readyMarker = ${JSON.stringify(readyMarker)};
const bootCounterFile = ${JSON.stringify(bootCounterFile)};
const pidFile = ${JSON.stringify(pidFile)};
let boot = 1;
try { boot = Number(fs.readFileSync(bootCounterFile, "utf8")) + 1; } catch {}
fs.writeFileSync(bootCounterFile, String(boot));
fs.writeFileSync(pidFile, String(process.pid));
process.on("SIGTERM", () => process.exit(143));
process.on("SIGUSR1", () => process.exit(1));
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const req = JSON.parse(line);
  if (req.command === "configure") {
    fs.writeFileSync(readyMarker, String(boot));
    const reply = () => {
      const fail = fs.existsSync(failConfigureFile);
      process.stdout.write(JSON.stringify({ id: req.id, success: !fail, ...(fail ? { message: "configure rejected" } : {}) }) + "\\n");
    };
    if (fs.existsSync(gateFile)) {
      const timer = setInterval(() => {
        if (!fs.existsSync(gateFile)) {
          clearInterval(timer);
          reply();
        }
      }, 10);
      return;
    }
    reply();
    return;
  }
  if (req.command === "status") {
    fs.writeFileSync(statusEnteredFile, String(boot));
    const reply = () => {
      process.stdout.write(JSON.stringify({
        id: req.id,
        success: true,
        version: "0.99.0",
        cache_role: "main",
        session: { id: req.session_id || "rpc", tracked_files: req.passive === true ? null : 7 },
        search_index: { status: "ready", files: 1 },
        semantic_index: { status: "ready", stage: null, entries_done: 1, entries_total: 1 },
        status_bar: { errors: boot, warnings: 0, todos: 0 },
      }) + "\\n");
    };
    if (fs.existsSync(statusGateFile)) {
      const timer = setInterval(() => {
        if (!fs.existsSync(statusGateFile)) {
          clearInterval(timer);
          reply();
        }
      }, 10);
      return;
    }
    reply();
    return;
  }
  if (req.command === "crash_now") {
    process.exit(1);
  }
  if (req.command === "die_sigterm") {
    process.exit(143);
  }
  process.stdout.write(JSON.stringify({ id: req.id, success: true, text: "ok" }) + "\\n");
});
`,
      );
      chmodSync(scriptPath, 0o755);

      const makeFakePool = () =>
        new BridgePool(scriptPath, {
          idleTimeoutMs: Infinity,
          maxRestarts: 2,
          timeoutMs: 5_000,
        });
      let currentConcretePool = makeFakePool();
      const revivable = new RevivableTransportPool(currentConcretePool, async () => {
        currentConcretePool = makeFakePool();
        return currentConcretePool;
      });
      const lease = await acquireBridge(
        projectRoot,
        {
          harness: "opencode",
          binaryPath: scriptPath,
          poolOptions: { idleTimeoutMs: Infinity, maxRestarts: 2 },
          configOverrides: {},
        },
        { createPool: async () => revivable },
      );

      const host = hostHarness();
      const registered = await Effect.runPromise(
        Effect.scoped(registerAftRpc(host.context, { directory: projectRoot }, lease)),
      );

      const waitUntil = async (predicate: () => boolean, timeoutMs = 4_000) => {
        const deadline = Date.now() + timeoutMs;
        while (!predicate()) {
          if (Date.now() > deadline) throw new Error("timed out waiting for condition");
          await new Promise((resolve) => setTimeout(resolve, 15));
        }
      };

      try {
        // 1. Cold state before any spawn: getBridge() alone keeps footer omitted.
        const bridge = lease.getBridge(projectRoot);
        const cold = await host.getStatus()({ sessionID: "ses_bin" });
        expect(cold).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(cold))).toBeNull();
        expect(host.clients.tui).toEqual([]);

        // 2. Explicit `configure` that times out while child stays alive ->
        // emits invalidation to `starting` and then invalidates back to
        // `not_started` on timeout without requiring an intermediate getStatus().
        writeFileSync(gateFile, "hold");
        await expect(
          bridge.send("configure", { project_root: projectRoot }, { timeoutMs: 80 }),
        ).rejects.toThrow();
        await settleEmits();
        expect(host.clients.tui).toHaveLength(2);
        const afterTimeout = await host.getStatus()({ sessionID: "ses_bin" });
        expect(afterTimeout).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(afterTimeout))).toBeNull();

        // Drain the timed-out configure reply, then verify failed auto-configure
        // also leaves `starting` via RevivableTransportPool without getting stuck.
        writeFileSync(failConfigureFile, "fail");
        rmSync(gateFile, { force: true });
        await new Promise((resolve) => setTimeout(resolve, 40));
        const beforeAutoFail = host.clients.tui.length;
        await expect(bridge.toolCall("ses_bin", "aft_outline", {})).rejects.toThrow();
        await settleEmits();
        expect(host.clients.tui.length).toBeGreaterThanOrEqual(beforeAutoFail + 2);
        const afterAutoFail = await host.getStatus()({ sessionID: "ses_bin" });
        expect(afterAutoFail).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(afterAutoFail))).toBeNull();
        rmSync(failConfigureFile, { force: true });

        // 3. Explicit `configure` held in flight -> emits invalidation and
        // reports "AFT starting…", then publishes readiness once configure succeeds.
        const beforeExplicit = host.clients.tui.length;
        writeFileSync(gateFile, "hold");
        const explicitConfigure = bridge.send("configure", { project_root: projectRoot });
        await waitUntil(() => {
          try {
            return Number(require("node:fs").readFileSync(readyMarker, "utf8")) === 1;
          } catch {
            return false;
          }
        });
        await settleEmits();
        expect(host.clients.tui.length).toBe(beforeExplicit + 1);
        const starting = await host.getStatus()({ sessionID: "ses_bin" });
        expect(starting).toMatchObject({ startup_state: "starting" });
        expect(formatAftStatusSegment(coerceAftStatus(starting))).toBe("AFT starting…");

        rmSync(gateFile, { force: true });
        await explicitConfigure;
        await settleEmits();
        expect(host.clients.tui.length).toBe(beforeExplicit + 2);
        const ready = await host.getStatus()({ sessionID: "ses_bin" });
        expect(formatAftStatusSegment(coerceAftStatus(ready))).toBe("AFT E1 W0 | T0");
        const passive = await host.getStatus()({ sessionID: "ses_bin", passive: true });
        expect(passive.session).toEqual({ id: "ses_bin", tracked_files: null });
        expect(bridge.getCachedStatus()?.session).toEqual({ id: "ses_bin", tracked_files: 7 });

        // 4. Crash with NO wrapped call in flight (external SIGUSR1 -> exit(1) ->
        // auto-respawn of an unconfigured idle child). Loss must immediately
        // invalidate the mounted footer via the transport loss event, AND the
        // idle respawned child (with no configure in flight) must NOT stay stuck
        // at "AFT starting…".
        const beforeCrash = host.clients.tui.length;
        const boot1Pid = Number(require("node:fs").readFileSync(pidFile, "utf8"));
        process.kill(boot1Pid, "SIGUSR1");
        await waitUntil(() => host.clients.tui.length >= beforeCrash + 1);
        await settleEmits();
        expect(host.clients.tui.length).toBe(beforeCrash + 1);
        // Wait for auto-restart (100ms backoff) to spawn boot #2 without configuring it.
        await waitUntil(() => {
          try {
            return Number(require("node:fs").readFileSync(bootCounterFile, "utf8")) >= 2;
          } catch {
            return false;
          }
        });
        await settleEmits();
        const afterCrashRespawn = await host.getStatus()({ sessionID: "ses_bin" });
        expect(afterCrashRespawn).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(afterCrashRespawn))).toBeNull();

        // 5. Subsequent tool call configures boot #2 and brings counts back.
        await bridge.toolCall("ses_bin", "aft_outline", {});
        await settleEmits();
        const recovered = await host.getStatus()({ sessionID: "ses_bin" });
        expect(formatAftStatusSegment(coerceAftStatus(recovered))).toBe("AFT E2 W0 | T0");

        // 6. Real BinaryBridge replacement via `replaceBinary()` while an old
        // status read is held in flight: the old process is left to drain so
        // its reply actually arrives AFTER boot #3 is live and ready. Neither
        // the returned RPC response nor boot #3's cache may keep boot #2's
        // stale counts.
        writeFileSync(statusGateFile, "hold");
        const heldStatus = host.getStatus()({ sessionID: "ses_late_bin" });
        await waitUntil(() => {
          try {
            return Number(require("node:fs").readFileSync(statusEnteredFile, "utf8")) === 2;
          } catch {
            return false;
          }
        });
        await lease.replaceBinary(scriptPath);
        await settleEmits();
        // Start and configure boot #3 while boot #2's status request is still gated.
        await bridge.toolCall("ses_late_bin", "aft_outline", {});
        await settleEmits();
        // Now release boot #2's old status reply. Both the returned reply of
        // `heldStatus` and a subsequent cached read must report boot #3 (E3).
        rmSync(statusGateFile, { force: true });
        const lateResult = await heldStatus;
        expect(formatAftStatusSegment(coerceAftStatus(lateResult))).toBe("AFT E3 W0 | T0");
        const boot3Status = await host.getStatus()({ sessionID: "ses_late_bin" });
        expect(formatAftStatusSegment(coerceAftStatus(boot3Status))).toBe("AFT E3 W0 | T0");

        // 7. Ordinary child death with NO wrapped call in flight (external
        // SIGTERM -> caught exit 143, no eviction from pool) must immediately
        // notify loss via the transport event and invalidate the mounted footer.
        const countBeforeDeath = host.clients.tui.length;
        const boot3Pid = Number(require("node:fs").readFileSync(pidFile, "utf8"));
        process.kill(boot3Pid, "SIGTERM");
        await waitUntil(() => host.clients.tui.length >= countBeforeDeath + 1);
        await settleEmits();
        expect(host.clients.tui.length).toBe(countBeforeDeath + 1);
        const afterDeath = await host.getStatus()({ sessionID: "ses_bin" });
        expect(afterDeath).toMatchObject({ startup_state: "not_started" });
        expect(formatAftStatusSegment(coerceAftStatus(afterDeath))).toBeNull();
      } finally {
        await registered.dispose();
        await releaseBridge(lease);
        rmSync(projectRoot, { recursive: true, force: true });
      }
    },
  );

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

  test("incomplete passive data retries on the next tool success, not another status read", async () => {
    const bridge = new StatusBridge(null);
    const pool = poolHarness(bridge);
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(registerAftRpc(host.context, { directory: bridge.getCwd() }, pool)),
    );
    const input = { sessionID: "ses_1", passive: true };
    const disabled = {
      diagnostics: "pending",
      diagnostics_reason: "lsp_manager_busy",
      disabled_categories: ["diagnostics"],
    };
    for (const busy of [
      { compression: { stale: true } },
      { compression: { stale: true }, status_bar_values: disabled },
      { lsp_servers: null },
    ]) {
      const before = host.clients.tui.length;
      bridge.send = async () => ({ ...statusSnapshot(), ...busy });
      await host.getStatus()(input);
      bridge.send = async () => statusSnapshot();
      await host.getStatus()(input);
      expect(host.clients.tui).toHaveLength(before);
      await pool.toolCall(bridge.getCwd(), "ses_1", "aft_outline", {});
      await pool.toolCall(bridge.getCwd(), "ses_1", "aft_outline", {});
      await settleEmits();
      expect(host.clients.tui.slice(before)).toEqual([{ name: "statusInvalidated", payload: {} }]);
    }
    // Neither passive slot needs a diagnostics retry for a disabled category.
    for (const lsp_servers of [1, null]) {
      const before = host.clients.tui.length;
      bridge.send = async () => ({ ...statusSnapshot(), lsp_servers, status_bar_values: disabled });
      await host.getStatus()(input);
      await pool.toolCall(bridge.getCwd(), input.sessionID, "aft_outline", {});
      await settleEmits();
      expect(host.clients.tui).toHaveLength(before);
    }
    // Missing applicability evidence and over-budget checkpoint counts can
    // persist indefinitely; neither is a reason to retry on every tool.
    const before = host.clients.tui.length;
    bridge.send = async () => ({
      ...statusSnapshot(),
      lsp_servers: 1,
      status_bar_values: {
        diagnostics: "pending",
        diagnostics_reason: "applicability_unknown",
        errors: null,
        warnings: null,
      },
      checkpoints_total: null,
      session: { id: input.sessionID, checkpoints: null, tracked_files: null },
    });
    await host.getStatus()(input);
    await pool.toolCall(bridge.getCwd(), input.sessionID, "aft_outline", {});
    await settleEmits();
    expect(host.clients.tui).toHaveLength(before);
    await registered.dispose();
  });

  test("a late passive read from a disposed registration cannot republish stale counts", async () => {
    const bridge = new StatusBridge(null);
    const host = hostHarness();
    const registered = await Effect.runPromise(
      Effect.scoped(
        registerAftRpc(host.context, { directory: bridge.getCwd() }, poolHarness(bridge)),
      ),
    );
    let finish!: () => void;
    const started = new Promise<void>((resolve) => {
      bridge.send = () =>
        new Promise((reply) => {
          finish = () => reply(statusSnapshot());
          resolve();
        });
    });
    const read = host.getStatus()({ sessionID: "ses_1", passive: true });
    await started;
    await registered.dispose();
    finish();
    await expect(read).rejects.toThrow("Location disposed");
    expect(bridge.getCachedStatus()).toBeNull();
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

  test("server-side plugin reload keeps the same footer mounted, clears old counts on cold replacement, restores fresh counts when it comes back, and isolates old lease from live second Location", async () => {
    const projectRootA = mkdtempSync(join(tmpdir(), "aft-reload-loc-a-"));
    const projectRootB = mkdtempSync(join(tmpdir(), "aft-reload-loc-b-"));
    const activationListeners = new Set<(root: string) => void>();
    const evictionListeners = new Set<(root: string) => void>();
    const statusListenersByRoot = new Map<
      string,
      Set<(snapshot: Record<string, unknown>) => void>
    >();
    const activeByRoot = new Map<string, AftProjectTransport>();

    const makeBridgeForRoot = (root: string, initialErrors: number) => {
      let cached: Record<string, unknown> | null = null;
      let currentErrors = initialErrors;
      const listeners = new Set<(snapshot: Record<string, unknown>) => void>();
      statusListenersByRoot.set(root, listeners);
      const bridge: AftProjectTransport & {
        subscribeStatus(listener: (snapshot: Record<string, unknown>) => void): () => void;
        publish(snapshot: Record<string, unknown>): void;
        setErrors(next: number): void;
      } = {
        getCwd: () => root,
        getCachedStatus: () => cached,
        cacheStatusSnapshot(snapshot: Record<string, unknown>) {
          cached = snapshot;
        },
        getStartupState: () => (activeByRoot.has(root) ? "ready" : "not_started"),
        async send(_command: string, params?: Record<string, unknown>) {
          return {
            ...statusSnapshot(String(params?.session_id ?? "rpc")),
            cache_role: "main",
            status_bar: { errors: currentErrors, warnings: 0, todos: 0 },
          };
        },
        async toolCall() {
          cached = null;
          activeByRoot.set(root, bridge);
          for (const listener of activationListeners) listener(root);
          return { success: true, text: "ok" };
        },
        subscribeStatus(listener) {
          listeners.add(listener);
          return () => {
            listeners.delete(listener);
          };
        },
        publish(snapshot) {
          cached = snapshot;
          for (const listener of listeners) listener(snapshot);
        },
        setErrors(next: number) {
          currentErrors = next;
          cached = null;
        },
      };
      return bridge;
    };

    const bridgeA = makeBridgeForRoot(projectRootA, 1);
    const bridgeB = makeBridgeForRoot(projectRootB, 2);
    const sharedPool: AftTransportPool = {
      getBridge(root: string) {
        return root === projectRootB ? bridgeB : bridgeA;
      },
      getActiveBridgeForRoot(root: string) {
        return activeByRoot.get(root) ?? null;
      },
      activeBridges() {
        return [...activeByRoot.values()];
      },
      async toolCall(root: string) {
        return (root === projectRootB ? bridgeB : bridgeA).toolCall("ses", "aft_outline", {});
      },
      setConfigureOverride() {},
      async reconfigure() {},
      async replaceBinary(path: string) {
        return path;
      },
      isShutdown: () => false,
      async shutdown() {},
      async closeSession() {},
      subscribeBridgeActivations(listener) {
        activationListeners.add(listener);
        return () => {
          activationListeners.delete(listener);
        };
      },
      subscribeBridgeEvictions(listener) {
        evictionListeners.add(listener);
        return () => {
          evictionListeners.delete(listener);
        };
      },
    };

    // Realistic Location RPC host: a single mounted TUI footer stays subscribed
    // to this Location's RPC channel across a server-side plugin reload, and
    // each `statusInvalidated` event triggers the footer's own `getStatus` fetch
    // against whichever server registration is currently active.
    const makeLocationHost = () => {
      let currentGetStatus: GetStatus | undefined;
      const subscribers = new Set<(event: RpcEvent) => void>();
      const history: RpcEvent[] = [];
      let registrations = 0;
      let disposals = 0;
      const context: AftRpcContext = {
        rpc: {
          register(definition, handlers) {
            return Effect.sync(() => {
              expect(definition).toBe(AftRpc);
              registrations += 1;
              let active = true;
              const handler: GetStatus = (input, ctx) =>
                Effect.runPromise(handlers.getStatus(input), { signal: ctx?.signal });
              currentGetStatus = handler;
              return {
                events: {
                  emit(name, payload) {
                    return Effect.sync(() => {
                      if (!active) return;
                      const event = { name, payload };
                      history.push(event);
                      for (const subscriber of subscribers) subscriber(event);
                    });
                  },
                },
                dispose: Effect.sync(() => {
                  active = false;
                  disposals += 1;
                  if (currentGetStatus === handler) currentGetStatus = undefined;
                }),
              };
            });
          },
        },
      };
      return {
        context,
        history,
        registrations: () => registrations,
        disposals: () => disposals,
        getStatus: (input: { sessionID?: string }) => {
          if (!currentGetStatus) throw new Error("getStatus not registered");
          return currentGetStatus(input);
        },
        subscribe(listener: (event: RpcEvent) => void) {
          subscribers.add(listener);
          return () => {
            subscribers.delete(listener);
          };
        },
      };
    };

    // Mount one persistent footer listener per Location (mirrors `useAftStatus`
    // in `src/tui/v2.tsx`: initial fetch on mount, then automatic re-fetch on
    // every matching `statusInvalidated` event with no manual reloads).
    const mountPersistentFooter = (
      host: ReturnType<typeof makeLocationHost>,
      sessionID: string,
    ) => {
      let segment: string | null = null;
      let fetches = 0;
      let pending: Promise<void> = Promise.resolve();
      const refresh = () => {
        pending = pending.then(async () => {
          fetches += 1;
          const snapshot = await host.getStatus({ sessionID });
          segment = formatAftStatusSegment(coerceAftStatus(snapshot));
        });
        return pending;
      };
      const unsubscribe = host.subscribe((event) => {
        if (event.name !== "statusInvalidated") return;
        const eventSession = event.payload.sessionID;
        if (eventSession === undefined || eventSession === sessionID) {
          void refresh();
        }
      });
      return {
        mount: () => refresh(),
        settle: async () => {
          await settleEmits();
          await pending;
          await settleEmits();
          await pending;
        },
        segment: () => segment,
        fetches: () => fetches,
        unmount: () => unsubscribe(),
      };
    };

    const createPool = async () => sharedPool;
    const leaseOldA = await acquireBridge(
      projectRootA,
      { harness: "opencode", binaryPath: "/fixture/aft", poolOptions: {}, configOverrides: {} },
      { createPool },
    );
    const leaseB = await acquireBridge(
      projectRootB,
      { harness: "opencode", binaryPath: "/fixture/aft", poolOptions: {}, configOverrides: {} },
      { createPool },
    );

    const hostA = makeLocationHost();
    const hostB = makeLocationHost();
    const rpcOldA = await Effect.runPromise(
      Effect.scoped(registerAftRpc(hostA.context, { directory: projectRootA }, leaseOldA)),
    );
    const rpcB = await Effect.runPromise(
      Effect.scoped(registerAftRpc(hostB.context, { directory: projectRootB }, leaseB)),
    );

    const footerA = mountPersistentFooter(hostA, "ses_a");
    const footerB = mountPersistentFooter(hostB, "ses_b");

    let leaseNewA: AftTransportPool | null = null;
    let rpcNewA: Awaited<
      ReturnType<typeof Effect.runPromise<Awaited<ReturnType<typeof registerAftRpc>>>>
    > | null = null;
    try {
      // Cold mount: both persistent footers start hidden.
      await footerA.mount();
      await footerB.mount();
      expect(footerA.segment()).toBeNull();
      expect(footerB.segment()).toBeNull();

      // Activate both Locations before reload -> footers automatically render counts.
      await leaseOldA.getBridge(projectRootA).toolCall("ses_a", "aft_outline", {});
      await leaseB.getBridge(projectRootB).toolCall("ses_b", "aft_outline", {});
      await footerA.settle();
      await footerB.settle();
      expect(footerA.segment()).toBe("AFT E1 W0 | T0");
      expect(footerB.segment()).toBe("AFT E2 W0 | T0");

      const oldALeaseEvents: string[] = [];
      const unsubOldALease = leaseOldA.subscribeBridgeActivations?.((r) =>
        oldALeaseEvents.push(`act:${r}`),
      );
      const unsubOldAEvict = leaseOldA.subscribeBridgeEvictions?.((r) =>
        oldALeaseEvents.push(`evict:${r}`),
      );

      // Server-side plugin reload for Location A while the SAME `footerA` stays mounted:
      // dispose old RPC + release old lease, and have the replacement start COLD
      // (bridge for root A not active yet).
      await rpcOldA.dispose();
      await releaseBridge(leaseOldA);
      activeByRoot.delete(projectRootA);
      bridgeA.setErrors(11);

      leaseNewA = await acquireBridge(
        projectRootA,
        { harness: "opencode", binaryPath: "/fixture/aft", poolOptions: {}, configOverrides: {} },
        { createPool },
      );
      rpcNewA = await Effect.runPromise(
        Effect.scoped(registerAftRpc(hostA.context, { directory: projectRootA }, leaseNewA)),
      );
      // Do NOT manually fetch on `footerA`: the reload registration itself must
      // invalidate the mounted footer so it clears old counts (`E1`) -> `null`.
      await footerA.settle();
      expect(footerA.segment()).toBeNull();
      // Sibling Location B stays untouched and keeps its live counts.
      expect(footerB.segment()).toBe("AFT E2 W0 | T0");

      // Now bring Location A back via a tool call on the new lease, and push
      // updates on both roots. The SAME mounted `footerA` must automatically
      // show the fresh counts (`E11`), `footerB` updates to `E22`, and the old
      // Location A lease receives zero lifecycle or status events.
      await leaseNewA.getBridge(projectRootA).toolCall("ses_a", "aft_outline", {});
      bridgeB.publish({
        ...statusSnapshot("ses_b"),
        cache_role: "main",
        status_bar: { errors: 22, warnings: 0, todos: 0 },
      });
      await footerA.settle();
      await footerB.settle();

      expect(oldALeaseEvents).toEqual([]);
      expect(statusListenersByRoot.get(projectRootA)?.size).toBe(1);
      expect(footerA.segment()).toBe("AFT E11 W0 | T0");
      expect(footerB.segment()).toBe("AFT E22 W0 | T0");

      // Verify a subsequent eviction + re-activation on root A still never wakes
      // the disposed old lease while continuing to drive the mounted footer.
      activeByRoot.delete(projectRootA);
      for (const listener of evictionListeners) listener(projectRootA);
      await footerA.settle();
      expect(footerA.segment()).toBeNull();
      bridgeA.setErrors(15);
      activeByRoot.set(projectRootA, bridgeA);
      for (const listener of activationListeners) listener(projectRootA);
      await footerA.settle();
      expect(footerA.segment()).toBe("AFT E15 W0 | T0");
      expect(oldALeaseEvents).toEqual([]);

      unsubOldALease?.();
      unsubOldAEvict?.();
    } finally {
      footerA.unmount();
      footerB.unmount();
      await rpcNewA?.dispose();
      if (leaseNewA) await releaseBridge(leaseNewA);
      await rpcOldA.dispose();
      await releaseBridge(leaseOldA);
      await rpcB.dispose();
      await releaseBridge(leaseB);
      rmSync(projectRootA, { recursive: true, force: true });
      rmSync(projectRootB, { recursive: true, force: true });
    }
  });

  test("config-error RPC reloads emit statusInvalidated to clear stale counts and recovery clears the error", async () => {
    const projectRoot = mkdtempSync(join(tmpdir(), "aft-rpc-config-err-reload-"));
    const host = hostHarness();
    const bridge = new StatusBridge({
      ...statusSnapshot("ses_cfg"),
      cache_role: "main",
      status_bar: { errors: 5, warnings: 0, todos: 0 },
    });
    const warmPool = poolHarness(bridge);
    const coldPool = poolHarness(null);

    try {
      // Case 1: warm normal registration -> reload into config-error RPC
      const warmRpc = await Effect.runPromise(
        Effect.scoped(registerAftRpc(host.context, { directory: projectRoot }, warmPool)),
      );
      const before = await host.getStatus()({ sessionID: "ses_cfg" });
      expect(formatAftStatusSegment(coerceAftStatus(before))).toBe("AFT E5 W0 | T0");
      await warmRpc.dispose();

      const eventsBeforeConfigErr = host.clients.tui.length;
      const errRpc = await Effect.runPromise(
        Effect.scoped(
          registerAftConfigErrorRpc(host.context, "Invalid config in aft.jsonc", {
            directory: projectRoot,
          }),
        ),
      );
      await settleEmits();
      expect(host.clients.tui.slice(eventsBeforeConfigErr)).toEqual([
        { name: "statusInvalidated", payload: {} },
      ]);
      const duringErr = await host.getStatus()({ sessionID: "ses_cfg" });
      expect(formatAftStatusSegment(coerceAftStatus(duringErr))).toBe("AFT config error");
      await errRpc.dispose();

      // Case 2: start in config-error state (fresh Location) -> fix & reload to normal RPC
      __resetRegisteredRpcLocationsForTest();
      const freshHost = hostHarness();
      const initialErrRpc = await Effect.runPromise(
        Effect.scoped(
          registerAftConfigErrorRpc(freshHost.context, "Invalid config in aft.jsonc", {
            directory: projectRoot,
          }),
        ),
      );
      await settleEmits();
      // Initial boot (not a reload) does not emit a spurious invalidation.
      expect(freshHost.clients.tui).toEqual([]);
      expect(
        formatAftStatusSegment(
          coerceAftStatus(await freshHost.getStatus()({ sessionID: "ses_cfg" })),
        ),
      ).toBe("AFT config error");
      await initialErrRpc.dispose();

      const recoveredRpc = await Effect.runPromise(
        Effect.scoped(registerAftRpc(freshHost.context, { directory: projectRoot }, coldPool)),
      );
      await settleEmits();
      expect(freshHost.clients.tui).toEqual([{ name: "statusInvalidated", payload: {} }]);
      expect(
        formatAftStatusSegment(
          coerceAftStatus(await freshHost.getStatus()({ sessionID: "ses_cfg" })),
        ),
      ).toBeNull();
      await recoveredRpc.dispose();
    } finally {
      rmSync(projectRoot, { recursive: true, force: true });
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
