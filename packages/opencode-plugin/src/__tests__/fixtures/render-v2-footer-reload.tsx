/** @jsxImportSource @opentui/solid */
// Mounts the real OpenCode 2 prompt footer (`setupV2Tui`) with OpenTUI's test
// renderer and drives real server-side plugin reloads (`makeServerEffect`)
// across the same mounted footer component.
//
// Run in its own process with the Solid transform preloaded
// (`bun --preload @opentui/solid/preload`): other test files replace solid-js
// and the OpenTUI JSX runtime with stubs for the whole test process.
//
// Architecture of the RPC wire in this fixture mirrors the real OpenCode 2
// host (`@opencode/client`'s `makeRpc2` + per-Location event stream):
//   - The TUI calls `context.client.rpc(AftRpc)` once on mount and subscribes
//     to `rpc.events.on("statusInvalidated", ...)` through an async-iterable
//     event stream keyed by `rpc.aft.<eventName>` (no custom forwarding hack).
//   - Each Location has its own RPC registry and event bus. Disposing an old
//     server registration stops it from handling `getStatus` or emitting events;
//     a new `context.rpc.register(AftRpc, ...)` installs the replacement
//     registration on that Location's bus.
//   - The real `FooterStatus` / `useAftStatus` component stays mounted across
//     every reload and config-error transition; no manual `getStatus` calls are
//     issued by the test harness after mount.

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  type AftProjectTransport,
  type AftTransportPool,
  acquireBridge,
  releaseBridge,
} from "@cortexkit/aft-bridge";
import { testRender } from "@opentui/solid";
import { Effect, Exit, Scope } from "effect";
import { z } from "zod";
import { makeServerEffect } from "../../entry/server-runtime.mjs";
import type { AftGetStatusInput } from "../../rpc/contract.js";
import { __resetRegisteredRpcLocationsForTest } from "../../rpc/register.js";
import { setupV2Tui } from "../../tui/v2.tsx";

const FRAME_SEPARATOR = "=====frame=====";
const POLL_MS = 20;
const DEADLINE_MS = 8_000;

const scenario = process.env.AFT_RELOAD_SCENARIO ?? "reload-warm-to-cold-and-back";

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

type PublishedEvent = {
  type: string;
  data: Record<string, unknown>;
};

type LocationBus = {
  serverContext: Record<string, unknown>;
  tuiClientRpc: {
    getStatus(
      input: AftGetStatusInput,
      options?: { location?: unknown; signal?: AbortSignal },
    ): Promise<Record<string, unknown>>;
    events: {
      on(
        name: string,
        handler: (event: { data: Record<string, unknown> }) => void | Promise<void>,
        options?: { signal?: AbortSignal },
      ): () => void;
    };
  };
  registrations: () => number;
  disposals: () => number;
  getStatusCalls: () => number;
  emittedEvents: PublishedEvent[];
  registeredTools: () => Array<{ name: string; execute: (...args: unknown[]) => unknown }>;
};

/**
 * Minimal faithful OpenCode 2 Location RPC bus + `makeRpc2`-style client.
 * Mirrors `@opencode/client/dist/chunks/rpc-runtime-*.js`: TUI subscribes once
 * to the Location's event stream (`rpc.aft.<name>`), while server reloads
 * dispose old `context.rpc.register` handles and install new ones.
 */
function createLocationHost(directory: string, id: string): LocationBus {
  let activeGetStatus:
    | ((input: AftGetStatusInput) => Effect.Effect<Record<string, unknown>, unknown>)
    | null = null;
  let registrations = 0;
  let disposals = 0;
  let getStatusCalls = 0;
  const emittedEvents: PublishedEvent[] = [];
  let tools: Array<{ name: string; execute: (...args: unknown[]) => unknown }> = [];

  // Async push queues for active `events.subscribe` iterators (same pattern as
  // OpenCode's SSE/event stream consumed by `makeRpc2`).
  type StreamQueue = {
    buffer: PublishedEvent[];
    notify: (() => void) | null;
    closed: boolean;
  };
  const streams = new Set<StreamQueue>();

  const publish = (type: string, data: Record<string, unknown>) => {
    const evt: PublishedEvent = { type, data };
    emittedEvents.push(evt);
    for (const q of streams) {
      if (q.closed) continue;
      q.buffer.push(evt);
      const wake = q.notify;
      q.notify = null;
      wake?.();
    }
  };

  const subscribeStream = (signal?: AbortSignal): AsyncIterable<PublishedEvent> => ({
    [Symbol.asyncIterator]() {
      const q: StreamQueue = { buffer: [], notify: null, closed: false };
      streams.add(q);
      const close = () => {
        if (q.closed) return;
        q.closed = true;
        streams.delete(q);
        const wake = q.notify;
        q.notify = null;
        wake?.();
      };
      if (signal?.aborted) close();
      else signal?.addEventListener("abort", close, { once: true });

      return {
        async next(): Promise<IteratorResult<PublishedEvent>> {
          while (q.buffer.length === 0 && !q.closed) {
            await new Promise<void>((resolve) => {
              q.notify = resolve;
            });
          }
          const next = q.buffer.shift();
          if (next) return { value: next, done: false };
          return { value: undefined, done: true };
        },
        async return(): Promise<IteratorResult<PublishedEvent>> {
          close();
          return { value: undefined, done: true };
        },
      };
    },
  });

  const serverContext = {
    location: {
      id,
      directory,
      project: { id, directory, canonical: directory },
    },
    permission: {
      assert: () => Effect.void,
      hook: () => Effect.succeed({ dispose: Effect.void }),
      list: () => Effect.succeed([]),
      get: () => Effect.succeed(undefined),
      reply: () => Effect.void,
      rules: () => Effect.void,
    },
    agent: {
      get: () => Effect.succeed({ data: { permissions: [] } }),
    },
    session: {
      get: () => Effect.succeed(undefined),
    },
    tool: {
      transform: (
        register: (editor: {
          add(tool: { name: string; execute: (...args: unknown[]) => unknown }): void;
          remove(name: string): void;
        }) => void,
      ) =>
        Effect.sync(() => {
          tools = [];
          register({
            add(tool) {
              tools.push(tool);
            },
            remove(name) {
              tools = tools.filter((t) => t.name !== name);
            },
          });
        }),
    },
    rpc: {
      register(
        definition: { id: string },
        handlers: {
          getStatus(input: AftGetStatusInput): Effect.Effect<Record<string, unknown>, unknown>;
        },
      ) {
        return Effect.sync(() => {
          registrations += 1;
          let active = true;
          const handler = handlers.getStatus;
          activeGetStatus = handler;
          return {
            events: {
              emit(name: string, payload: Record<string, unknown>) {
                return Effect.sync(() => {
                  if (!active) return;
                  publish(`rpc.${definition.id}.${name}`, payload);
                });
              },
            },
            dispose: Effect.sync(() => {
              if (!active) return;
              active = false;
              disposals += 1;
              if (activeGetStatus === handler) activeGetStatus = null;
            }),
          };
        });
      },
    },
  };

  const tuiClientRpc = {
    async getStatus(
      input: AftGetStatusInput,
      options?: { location?: unknown; signal?: AbortSignal },
    ): Promise<Record<string, unknown>> {
      getStatusCalls += 1;
      if (!activeGetStatus) throw new Error(`RPC getStatus not registered for ${directory}`);
      return await Effect.runPromise(activeGetStatus(input), { signal: options?.signal });
    },
    events: {
      on(
        name: string,
        handler: (event: { data: Record<string, unknown> }) => void | Promise<void>,
        options?: { signal?: AbortSignal },
      ): () => void {
        const type = `rpc.aft.${name}`;
        const controller = new AbortController();
        const signal = options?.signal
          ? AbortSignal.any([controller.signal, options.signal])
          : controller.signal;
        const stream = subscribeStream(signal);
        void (async () => {
          for await (const event of stream) {
            if (signal.aborted) return;
            if (event.type !== type) continue;
            await handler({ data: event.data });
          }
        })().catch(() => {});
        return () => controller.abort();
      },
    },
  };

  return {
    serverContext,
    tuiClientRpc,
    registrations: () => registrations,
    disposals: () => disposals,
    getStatusCalls: () => getStatusCalls,
    emittedEvents,
    registeredTools: () => tools,
  };
}

function makeSnapshot(sessionID: string | undefined, errors: number, warnings = 0, todos = 0) {
  return {
    success: true,
    version: "0.74.0",
    project_root: "/work/project",
    canonical_root: "/work/project",
    cache_role: "main",
    degraded: false,
    degraded_reasons: [],
    features: {},
    search_index: { status: "ready", files: 12, trigrams: 34 },
    semantic_index: { status: "ready", refreshing_count: 0, entries: 10, dimension: 384 },
    disk: { storage_dir: "/cache", trigram_disk_bytes: 1, semantic_disk_bytes: 2 },
    lsp_servers: 0,
    ...(sessionID ? { session: { id: sessionID } } : {}),
    status_bar: { errors, warnings, todos },
    message: "",
  };
}

type FakeBridge = AftProjectTransport & {
  setErrors(next: number): void;
  publishErrors(next: number): void;
  subscribeStatus(listener: (snapshot: Record<string, unknown>) => void): () => void;
};

type SharedPoolHarness = {
  pool: AftTransportPool;
  bridgeFor(root: string): FakeBridge;
  markCold(root: string): void;
  evict(root: string): void;
  activate(root: string): void;
  statusListenerCount(root: string): number;
};

function createSharedPoolHarness(roots: Record<string, number>): SharedPoolHarness {
  const activeByRoot = new Map<string, FakeBridge>();
  const bridgesByRoot = new Map<string, FakeBridge>();
  const statusListenersByRoot = new Map<string, Set<(snapshot: Record<string, unknown>) => void>>();
  const activationListeners = new Set<(root: string) => void>();
  const evictionListeners = new Set<(root: string) => void>();

  for (const [root, initialErrors] of Object.entries(roots)) {
    let errors = initialErrors;
    let cached: Record<string, unknown> | null = null;
    const listeners = new Set<(snapshot: Record<string, unknown>) => void>();
    statusListenersByRoot.set(root, listeners);
    const bridge: FakeBridge = {
      getCwd: () => root,
      getCachedStatus: () => cached,
      cacheStatusSnapshot(snapshot) {
        cached = snapshot;
      },
      async send(command, params) {
        if (command === "status") {
          const sessionID =
            typeof params?.session_id === "string" ? params.session_id : "ses_default";
          return makeSnapshot(sessionID, errors);
        }
        return { success: true };
      },
      async toolCall() {
        const wasActive = activeByRoot.has(root);
        activeByRoot.set(root, bridge);
        if (!wasActive) {
          for (const listener of activationListeners) listener(root);
        }
        return { success: true };
      },
      subscribeStatus(listener) {
        listeners.add(listener);
        return () => {
          listeners.delete(listener);
        };
      },
      setErrors(next: number) {
        errors = next;
        cached = null;
      },
      publishErrors(next) {
        // BinaryBridge replaces its cache with the sessionless broadcast
        // before notifying readers. A fresh status read sees the new counts.
        errors = next;
        const snapshot = makeSnapshot(undefined, errors);
        cached = snapshot;
        for (const listener of listeners) listener(snapshot);
      },
    };
    bridgesByRoot.set(root, bridge);
  }

  const pool: AftTransportPool = {
    getBridge(root: string) {
      const bridge = bridgesByRoot.get(root);
      if (!bridge) throw new Error(`Unknown root: ${root}`);
      return bridge;
    },
    getActiveBridgeForRoot(root: string) {
      return activeByRoot.get(root) ?? null;
    },
    activeBridges() {
      return [...activeByRoot.values()];
    },
    async toolCall(
      root: string,
      sessionID: string,
      toolName: string,
      params: Record<string, unknown>,
    ) {
      const bridge = bridgesByRoot.get(root);
      if (!bridge) throw new Error(`Unknown root: ${root}`);
      return bridge.toolCall(sessionID, toolName, params);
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

  return {
    pool,
    bridgeFor(root: string) {
      const bridge = bridgesByRoot.get(root);
      if (!bridge) throw new Error(`Unknown root: ${root}`);
      return bridge;
    },
    markCold(root: string) {
      activeByRoot.delete(root);
    },
    evict(root: string) {
      activeByRoot.delete(root);
      for (const listener of evictionListeners) listener(root);
    },
    activate(root: string) {
      const bridge = bridgesByRoot.get(root);
      if (!bridge) throw new Error(`Unknown root: ${root}`);
      activeByRoot.set(root, bridge);
      for (const listener of activationListeners) listener(root);
    },
    statusListenerCount(root: string) {
      return statusListenersByRoot.get(root)?.size ?? 0;
    },
  };
}

type MountedFooter = {
  frame(): Promise<string>;
  waitForLine(expected: string | null): Promise<string>;
  destroy(): void;
};

async function mountRealFooter(host: LocationBus, sessionID: string): Promise<MountedFooter> {
  type Claim = { append: string; render(input: { sessionID?: string }): unknown };
  const claims: Claim[] = [];
  const tuiContext = {
    client: { rpc: () => host.tuiClientRpc },
    keymap: { layer() {} },
    ui: {
      dialog: { async alert() {} },
      router: { current: () => ({ type: "session", sessionID }) },
      slot(claim: Claim) {
        claims.push(claim);
        return () => {};
      },
    },
  };
  const cleanup = await setupV2Tui(tuiContext as never);
  const footer = claims.find((claim) => claim.append === "prompt.footer.status");
  if (!footer) throw new Error("setupV2Tui claimed no prompt.footer.status slot");

  const setup = await testRender(
    () => (
      <box flexDirection="column">
        <text>above</text>
        {footer.render({ sessionID }) as never}
        <text>below</text>
      </box>
    ),
    { width: 60, height: 6 },
  );

  const readBetween = (rendered: string): string[] => {
    const lines = rendered.split("\n").map((line) => line.trim());
    const above = lines.indexOf("above");
    const below = lines.indexOf("below");
    if (above < 0 || below <= above) return [];
    return lines.slice(above + 1, below).filter((line) => line.length > 0);
  };

  const frame = async (): Promise<string> => {
    await setup.renderOnce();
    return setup.captureCharFrame();
  };

  const waitForLine = async (expected: string | null): Promise<string> => {
    const deadline = Date.now() + DEADLINE_MS;
    let rendered = await frame();
    while (Date.now() < deadline) {
      const lines = readBetween(rendered);
      const matches =
        expected === null ? lines.length === 0 : lines.length === 1 && lines[0] === expected;
      if (matches) return rendered;
      await sleep(POLL_MS);
      rendered = await frame();
    }
    throw new Error(
      `Timed out waiting for footer=${JSON.stringify(expected)}; last frame:\n${rendered}`,
    );
  };

  return {
    frame,
    waitForLine,
    destroy() {
      cleanup();
      setup.renderer.destroy();
    },
  };
}

/**
 * Start one Location via the real `makeServerEffect`, holding its Effect Scope
 * open until `stop()` is called (which runs all finalizers: RPC dispose, bridge
 * release, live config reload stop).
 */
async function startServerLocation(
  serverEffect: ReturnType<typeof makeServerEffect>,
  host: LocationBus,
): Promise<{ stop: () => Promise<void> }> {
  const scope = await Effect.runPromise(Scope.make());
  await Effect.runPromise(Scope.provide(scope)(serverEffect(host.serverContext)));
  return {
    stop: async () => {
      await Effect.runPromise(Scope.close(scope, Exit.void));
    },
  };
}

function makeServerDeps(
  sharedPool: AftTransportPool,
  onLeaseAcquired?: (directory: string, lease: AftTransportPool) => void,
) {
  const createPool = async () => sharedPool;
  return {
    // Use real `loadAftConfig` + `getConfigLoadErrors` from default dependencies
    // so invalid JSON in `<dir>/.opencode/aft.jsonc` enters the real config
    // error path and fixing the file recovers on reload!
    migrateConfigLocations: () => [],
    deliverLoadNotices: () => {},
    ensureOnnxRuntime: async () => null,
    isOrtAutoDownloadSupported: () => true,
    resolveStorageRoot: () => "/isolated/storage",
    buildConfigureParams: (_dir: string, processState: Record<string, unknown>) => ({
      ...processState,
      config: [],
    }),
    resolveVersion: () => "0.74.0",
    resolveBinary: async () => "/isolated/bin/aft",
    resolvePoolOptions: () => ({ timeoutMs: 30_000 }),
    startLiveConfigReload: () => ({ stop() {} }),
    registerPromptHook: () => Effect.void,
    registerToolHooks: () => Effect.void,
    registerWorkflowHints: () => Effect.void,
    toolConsumers: () => ({}),
    buildToolMap: (toolContext: { pool: AftTransportPool }, _config: unknown) => ({
      aft_probe: {
        description: "Probe tool",
        args: { root: z.string() },
        execute: async ({ root }: { root: string }) => {
          await toolContext.pool.getBridge(root).toolCall("ses_probe", "aft_outline", {});
          return "ok";
        },
      },
    }),
    acquireBridge: async (
      directory: string,
      options: Parameters<typeof acquireBridge>[1],
    ): Promise<AftTransportPool> => {
      const lease = await acquireBridge(directory, options, { createPool });
      onLeaseAcquired?.(directory, lease);
      return lease;
    },
    releaseBridge,
  };
}

function writeProjectConfig(dir: string, content: string): void {
  const cfgDir = join(dir, ".opencode");
  mkdirSync(cfgDir, { recursive: true });
  writeFileSync(join(cfgDir, "aft.jsonc"), content, "utf8");
}

const baseDir = mkdtempSync(join(tmpdir(), "aft-v2-footer-reload-"));
const dirA = join(baseDir, "loc-a");
const dirB = join(baseDir, "loc-b");
mkdirSync(dirA, { recursive: true });
mkdirSync(dirB, { recursive: true });
// Isolate user config dir so host user configs cannot interfere with project config.
process.env.OPENCODE_CONFIG_DIR = join(baseDir, "empty-user-config");
mkdirSync(process.env.OPENCODE_CONFIG_DIR, { recursive: true });

__resetRegisteredRpcLocationsForTest();

const frames: string[] = [];
const pushFrame = (label: string, rendered: string) => {
  frames.push(`LABEL:${label}\n${rendered}`);
};

try {
  if (scenario === "reload-warm-to-cold-and-back") {
    const harness = createSharedPoolHarness({ [dirA]: 1, [dirB]: 2 });
    const leasesByDir = new Map<string, AftTransportPool[]>();
    const serverEffect = makeServerEffect(
      makeServerDeps(harness.pool, (dir, lease) => {
        const list = leasesByDir.get(dir) ?? [];
        list.push(lease);
        leasesByDir.set(dir, list);
      }),
    );

    const hostA = createLocationHost(dirA, "loc-a");
    const hostB = createLocationHost(dirB, "loc-b");

    const runOldA = await startServerLocation(serverEffect, hostA);
    const runB = await startServerLocation(serverEffect, hostB);

    const footerA = await mountRealFooter(hostA, "ses_a");
    const footerB = await mountRealFooter(hostB, "ses_b");

    let runNewA: { stop: () => Promise<void> } | null = null;
    try {
      // 1. Cold start: both real footers render nothing (not even a blank line).
      await sleep(250);
      pushFrame("cold-a", await footerA.waitForLine(null));
      pushFrame("cold-b", await footerB.waitForLine(null));

      // 2. Warm up both Locations via real tool execution -> both footers auto-render counts.
      const leaseOldA = leasesByDir.get(dirA)?.[0];
      const leaseB = leasesByDir.get(dirB)?.[0];
      if (!leaseOldA || !leaseB) throw new Error("Expected initial leases");

      await leaseOldA.getBridge(dirA).toolCall("ses_a", "aft_outline", {});
      await leaseB.getBridge(dirB).toolCall("ses_b", "aft_outline", {});
      pushFrame("warm-a", await footerA.waitForLine("AFT E1 W0 | T0"));
      pushFrame("warm-b", await footerB.waitForLine("AFT E2 W0 | T0"));

      // Track whether old Location A lease receives any lifecycle events after reload.
      const oldALeaseEvents: string[] = [];
      const unsubOldAct = leaseOldA.subscribeBridgeActivations?.((r) =>
        oldALeaseEvents.push(`act:${r}`),
      );
      const unsubOldEvict = leaseOldA.subscribeBridgeEvictions?.((r) =>
        oldALeaseEvents.push(`evict:${r}`),
      );

      // 3. Reload Location A while the SAME real `footerA` stays mounted.
      // Replacement starts cold (`markCold(dirA)`), new count will be E11.
      await runOldA.stop();
      harness.markCold(dirA);
      harness.bridgeFor(dirA).setErrors(11);

      runNewA = await startServerLocation(serverEffect, hostA);
      // No manual getStatus call: the existing mounted footer subscription must
      // automatically clear the stale `AFT E1 W0 | T0` line!
      pushFrame("reloaded-cold-a", await footerA.waitForLine(null));
      // Location B remains live and untouched.
      pushFrame("reloaded-still-b", await footerB.waitForLine("AFT E2 W0 | T0"));

      // 4. Bring Location A back via the new lease & push an update on Location B.
      const leaseNewA = leasesByDir.get(dirA)?.[1];
      if (!leaseNewA) throw new Error("Expected replacement lease for Location A");
      await leaseNewA.getBridge(dirA).toolCall("ses_a", "aft_outline", {});
      harness.bridgeFor(dirB).publishErrors(22);

      pushFrame("recovered-a", await footerA.waitForLine("AFT E11 W0 | T0"));
      pushFrame("updated-b", await footerB.waitForLine("AFT E22 W0 | T0"));

      // 5. Evict and re-activate root A: old lease stays dead, mounted footer reacts.
      harness.evict(dirA);
      pushFrame("evicted-a", await footerA.waitForLine(null));
      harness.bridgeFor(dirA).setErrors(15);
      harness.activate(dirA);
      pushFrame("reactivated-a", await footerA.waitForLine("AFT E15 W0 | T0"));

      if (oldALeaseEvents.length !== 0) {
        throw new Error(
          `Old Location A lease still received events: ${JSON.stringify(oldALeaseEvents)}`,
        );
      }
      if (harness.statusListenerCount(dirA) !== 1) {
        throw new Error(
          `Expected 1 status listener for dirA, got ${harness.statusListenerCount(dirA)}`,
        );
      }
      if (hostA.registrations() !== 2 || hostA.disposals() !== 1) {
        throw new Error(
          `Unexpected Location A RPC lifecycle: registrations=${hostA.registrations()}, disposals=${hostA.disposals()}`,
        );
      }

      unsubOldAct?.();
      unsubOldEvict?.();
    } finally {
      footerA.destroy();
      footerB.destroy();
      await runNewA?.stop();
      await runB.stop();
    }
  } else if (scenario === "reload-warm-into-config-error") {
    const harness = createSharedPoolHarness({ [dirA]: 3, [dirB]: 4 });
    const leasesByDir = new Map<string, AftTransportPool[]>();
    const serverEffect = makeServerEffect(
      makeServerDeps(harness.pool, (dir, lease) => {
        const list = leasesByDir.get(dir) ?? [];
        list.push(lease);
        leasesByDir.set(dir, list);
      }),
    );

    const hostA = createLocationHost(dirA, "loc-a");
    const hostB = createLocationHost(dirB, "loc-b");

    const runOldA = await startServerLocation(serverEffect, hostA);
    const runB = await startServerLocation(serverEffect, hostB);

    const footerA = await mountRealFooter(hostA, "ses_a");
    const footerB = await mountRealFooter(hostB, "ses_b");

    let runErrA: { stop: () => Promise<void> } | null = null;
    try {
      const leaseOldA = leasesByDir.get(dirA)?.[0];
      const leaseB = leasesByDir.get(dirB)?.[0];
      if (!leaseOldA || !leaseB) throw new Error("Expected initial leases");

      // Warm up both Locations.
      await leaseOldA.getBridge(dirA).toolCall("ses_a", "aft_outline", {});
      await leaseB.getBridge(dirB).toolCall("ses_b", "aft_outline", {});
      pushFrame("warm-a", await footerA.waitForLine("AFT E3 W0 | T0"));
      pushFrame("warm-b", await footerB.waitForLine("AFT E4 W0 | T0"));

      // Write invalid JSON config for Location A and reload its server plugin
      // while the SAME real `footerA` stays mounted.
      await runOldA.stop();
      writeProjectConfig(dirA, "{ invalid json");
      runErrA = await startServerLocation(serverEffect, hostA);

      // Existing subscription must automatically update the mounted footer to
      // `AFT config error` with no manual status read.
      pushFrame("config-error-a", await footerA.waitForLine("AFT config error"));
      // Location B remains live and still reacts to status pushes.
      harness.bridgeFor(dirB).publishErrors(44);
      pushFrame("still-live-b", await footerB.waitForLine("AFT E44 W0 | T0"));
    } finally {
      footerA.destroy();
      footerB.destroy();
      await runErrA?.stop();
      await runB.stop();
    }
  } else if (scenario === "start-config-error-then-fix-and-reload") {
    const harness = createSharedPoolHarness({ [dirA]: 7, [dirB]: 8 });
    const leasesByDir = new Map<string, AftTransportPool[]>();
    const serverEffect = makeServerEffect(
      makeServerDeps(harness.pool, (dir, lease) => {
        const list = leasesByDir.get(dir) ?? [];
        list.push(lease);
        leasesByDir.set(dir, list);
      }),
    );

    // Location A starts with an invalid config file; Location B starts healthy.
    writeProjectConfig(dirA, "{ invalid json");

    const hostA = createLocationHost(dirA, "loc-a");
    const hostB = createLocationHost(dirB, "loc-b");

    const runErrA = await startServerLocation(serverEffect, hostA);
    const runB = await startServerLocation(serverEffect, hostB);

    const footerA = await mountRealFooter(hostA, "ses_a");
    const footerB = await mountRealFooter(hostB, "ses_b");

    let runFixedA: { stop: () => Promise<void> } | null = null;
    try {
      // Initial mount: Location A immediately renders the config error; Location B
      // is healthy and warmable.
      pushFrame("initial-error-a", await footerA.waitForLine("AFT config error"));
      const leaseB = leasesByDir.get(dirB)?.[0];
      if (!leaseB) throw new Error("Expected Location B lease");
      await leaseB.getBridge(dirB).toolCall("ses_b", "aft_outline", {});
      pushFrame("warm-b", await footerB.waitForLine("AFT E8 W0 | T0"));

      // Fix Location A's config file and reload while the SAME real `footerA`
      // stays mounted. The reloaded Location starts cold (lazy) -> error clears!
      await runErrA.stop();
      writeProjectConfig(dirA, "{}\n");
      runFixedA = await startServerLocation(serverEffect, hostA);

      pushFrame("cleared-cold-a", await footerA.waitForLine(null));

      // First tool call on recovered Location A activates it -> real counts appear.
      const leaseFixedA = leasesByDir.get(dirA)?.[0];
      if (!leaseFixedA) throw new Error("Expected lease for recovered Location A");
      await leaseFixedA.getBridge(dirA).toolCall("ses_a", "aft_outline", {});
      pushFrame("recovered-warm-a", await footerA.waitForLine("AFT E7 W0 | T0"));

      // Location B remains live across Location A's recovery reload.
      harness.bridgeFor(dirB).publishErrors(88);
      pushFrame("still-live-b", await footerB.waitForLine("AFT E88 W0 | T0"));
    } finally {
      footerA.destroy();
      footerB.destroy();
      await runFixedA?.stop();
      await runB.stop();
    }
  } else {
    throw new Error(`Unknown AFT_RELOAD_SCENARIO: ${scenario}`);
  }

  process.stdout.write(frames.join(`\n${FRAME_SEPARATOR}\n`));
} finally {
  rmSync(baseDir, { recursive: true, force: true });
}
