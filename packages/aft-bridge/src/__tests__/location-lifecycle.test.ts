import { describe, expect, test } from "bun:test";
import { mkdtempSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { BridgeTransportUnavailableError, BridgeTransportUnknownOutcomeError } from "../bridge.js";
import {
  acquireBridge,
  captureEditRegistration,
  getBridgeLifecycleTopology,
  releaseBridge,
  sampleBridgeLifecycleCensus,
} from "../location-lifecycle.js";
import { BridgePool } from "../pool.js";
import type { AftProjectTransport, AftTransportPool } from "../transport.js";
import type { AftTransportFactoryOptions } from "../transport-factory.js";
import { cachedExecutable } from "./test-utils/cached-executable.js";

class FakePool implements AftTransportPool {
  healthResponse: Record<string, unknown> = { success: true };
  readonly bridge = {
    send: async (_command?: string, _params?: Record<string, unknown>) => this.healthResponse,
    toolCall: async () => ({ success: true, text: "ok" }),
    getCwd: () => "/fixture",
    getCachedStatus: () => null,
    cacheStatusSnapshot: () => {},
  } satisfies AftProjectTransport;
  shutdownCalls = 0;
  toolCallCalls = 0;
  private shutdownState = false;

  getBridge(): AftProjectTransport {
    return this.bridge;
  }

  getActiveBridgeForRoot(): AftProjectTransport | null {
    return this.shutdownState ? null : this.bridge;
  }

  activeBridges(): AftProjectTransport[] {
    return this.shutdownState ? [] : [this.bridge];
  }

  async toolCall() {
    this.toolCallCalls += 1;
    return { success: true, text: "ok" };
  }

  setConfigureOverride(_key?: string, _value?: unknown): void {}

  async reconfigure(): Promise<void> {}

  async replaceBinary(path: string): Promise<string> {
    return path;
  }

  isShutdown(): boolean {
    return this.shutdownState;
  }

  async shutdown(): Promise<void> {
    this.shutdownCalls += 1;
    this.shutdownState = true;
  }

  async closeSession(): Promise<void> {}
}

function options(subc = false): AftTransportFactoryOptions {
  return {
    harness: "opencode",
    binaryPath: "/fixture/aft",
    poolOptions: {},
    configOverrides: {},
    ...(subc ? { subcConnectionFile: "/fixture/subc-connection.json" } : {}),
  };
}

describe("Location bridge lifecycle", () => {
  test("shutdown classifies an in-flight Location call as outcome unknown", async () => {
    const projectRoot = mkdtempSync(join(tmpdir(), "aft-location-lease-shutdown-"));
    const script = cachedExecutable(`#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({
        type: "progress",
        request_id: req.id,
        kind: "stdout",
        chunk: "request received",
      }) + "\\n");
    }
  }
});
`);
    const pool = new BridgePool(script, {
      idleTimeoutMs: Infinity,
      timeoutMs: 10_000,
      maxRestarts: 0,
    });
    const location = await acquireBridge(projectRoot, options(true), {
      createPool: async () => pool,
    });
    let markStarted: (() => void) | undefined;
    const started = new Promise<void>((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error("stub transport did not receive the call")),
        5_000,
      );
      markStarted = () => {
        clearTimeout(timer);
        resolve();
      };
    });
    const outcome = location
      .toolCall(
        projectRoot,
        { sessionID: "lease-shutdown" },
        "read",
        {},
        {
          onProgress: () => markStarted?.(),
        },
      )
      .then(
        () => null,
        (error: unknown) => error,
      );

    try {
      await started;
      await location.shutdown();
      expect(await outcome).toBeInstanceOf(BridgeTransportUnknownOutcomeError);
    } finally {
      await releaseBridge(location);
      rmSync(projectRoot, { recursive: true, force: true });
    }
  });

  test("a released lease rejects before dispatch as transport unavailable", async () => {
    const pool = new FakePool();
    const location = await acquireBridge("/fixture/released-lease", options(true), {
      createPool: async () => pool,
    });

    await releaseBridge(location);
    const outcome = await Promise.resolve()
      .then(() => location.toolCall("/fixture/released-lease", {}, "read", {}))
      .then(
        () => null,
        (error: unknown) => error,
      );

    expect(outcome).toBeInstanceOf(BridgeTransportUnavailableError);
    expect(outcome).not.toBeInstanceOf(BridgeTransportUnknownOutcomeError);
    expect(pool.toolCallCalls).toBe(0);
  });

  test("two standalone Locations share one owner until the last release", async () => {
    const created: FakePool[] = [];
    const createPool = async () => {
      const pool = new FakePool();
      created.push(pool);
      return pool;
    };
    const first = await acquireBridge("/fixture/a", options(), { createPool });
    const second = await acquireBridge("/fixture/b", options(), { createPool });

    expect(created).toHaveLength(1);
    expect(getBridgeLifecycleTopology()).toEqual({
      daemonProcesses: 1,
      routes: 2,
      subcClients: 0,
      locations: 2,
    });
    created[0]!.healthResponse = {
      runtime: { live_watchers: 3, listen_ports: 0, open_routes: 2 },
      lsp: { children_total: 4 },
    };
    expect(await sampleBridgeLifecycleCensus({ settleMs: 0 })).toEqual({
      watchers: 3,
      listenPorts: 0,
      routes: 2,
      lspChildren: 4,
      daemonProcesses: 1,
    });

    await releaseBridge(first);
    expect(created[0]?.shutdownCalls).toBe(0);
    expect(getBridgeLifecycleTopology().routes).toBe(1);

    await releaseBridge(second);
    expect(created[0]?.shutdownCalls).toBe(1);
    expect(getBridgeLifecycleTopology()).toEqual({
      daemonProcesses: 0,
      routes: 0,
      subcClients: 0,
      locations: 0,
    });
    expect(await sampleBridgeLifecycleCensus({ settleMs: 0 })).toEqual({
      watchers: 0,
      listenPorts: 0,
      routes: 0,
      lspChildren: 0,
      daemonProcesses: 0,
    });
  });

  test("a rotated owner keeps root events, edit release and binary replacement local to its pool", async () => {
    const root = "/fixture/same-root";
    const pools = new Map<string, FakePool>();
    const callbacks = new Map<string, AftTransportFactoryOptions["poolOptions"]>();
    const events = new Map<string, { activate(): void; evict(): void }>();
    const replaces: string[] = [];
    const registrations: Array<[string, unknown]> = [];
    const createPool = async (received: AftTransportFactoryOptions) => {
      const path = received.binaryPath;
      if (path === null) throw new Error("fixture expected a standalone path");
      let activate: ((root: string) => void) | undefined;
      let evict: ((root: string) => void) | undefined;
      const pool = Object.assign(new FakePool(), {
        subscribeBridgeActivations: (listener: (root: string) => void) => {
          activate = listener;
          return () => {
            activate = undefined;
          };
        },
        subscribeBridgeEvictions: (listener: (root: string) => void) => {
          evict = listener;
          return () => {
            evict = undefined;
          };
        },
      });
      pool.bridge.send = async (command, params) => {
        if (command === "release_edit_registration") registrations.push([path, params?.lease]);
        return { runtime: { live_watchers: 1 } };
      };
      pool.replaceBinary = async (replacement) => {
        replaces.push(`${path}->${replacement}`);
        return replacement;
      };
      pools.set(path, pool);
      callbacks.set(path, received.poolOptions);
      events.set(path, { activate: () => activate?.(root), evict: () => evict?.(root) });
      return pool;
    };
    const leases: AftTransportPool[] = [];
    async function acquire(path: string) {
      const lease: AftTransportPool = await acquireBridge(
        root,
        {
          ...options(),
          binaryPath: path,
          poolOptions: { onVersionMismatch: () => lease.replaceBinary(`${path}-compatible`) },
        },
        { createPool },
      );
      leases.push(lease);
      return lease;
    }
    try {
      const first = await acquire("old");
      const stillOld = await acquire("old");
      const current = await acquire("new");
      const seen: string[] = [];
      stillOld.subscribeBridgeActivations?.((root) => seen.push(`old active ${root}`));
      stillOld.subscribeBridgeEvictions?.((root) => seen.push(`old evicted ${root}`));
      current.subscribeBridgeActivations?.((root) => seen.push(`new active ${root}`));
      current.subscribeBridgeEvictions?.((root) => seen.push(`new evicted ${root}`));
      events.get("old")?.activate();
      events.get("new")?.evict();
      expect(seen).toEqual([`old active ${root}`, `new evicted ${root}`]);
      expect(await sampleBridgeLifecycleCensus({ settleMs: 0 })).toMatchObject({
        daemonProcesses: 2,
        watchers: 2,
      });

      const registration = captureEditRegistration(first, false);
      await releaseBridge(first);
      expect(registrations).toEqual([["old", registration?.lease]]);
      expect(pools.get("old")?.shutdownCalls).toBe(0);
      await callbacks.get("old")?.onVersionMismatch?.("0.1.0", "0.2.0");
      await callbacks.get("new")?.onVersionMismatch?.("0.1.0", "0.2.0");
      expect(replaces).toEqual(["old->old-compatible", "new->new-compatible"]);
      await releaseBridge(stillOld);
      expect(pools.get("old")?.shutdownCalls).toBe(1);
      expect(pools.get("new")?.shutdownCalls).toBe(0);
    } finally {
      await Promise.all(leases.map(releaseBridge));
    }
  });

  test("duplicate release is idempotent and cannot retire a sibling Location", async () => {
    const pool = new FakePool();
    const createPool = async () => pool;
    const first = await acquireBridge("/fixture/a", options(), { createPool });
    const second = await acquireBridge("/fixture/b", options(), { createPool });

    await Promise.all([releaseBridge(first), releaseBridge(first)]);
    expect(pool.shutdownCalls).toBe(0);
    expect(getBridgeLifecycleTopology().locations).toBe(1);

    await releaseBridge(second);
    expect(pool.shutdownCalls).toBe(1);
  });

  test("canonical aliases share the same serialized acquisition lock", async () => {
    const root = mkdtempSync(join(tmpdir(), "aft-location-lifecycle-"));
    const target = join(root, "project");
    const alias = join(root, "project-alias");
    const { mkdirSync } = await import("node:fs");
    mkdirSync(target);
    symlinkSync(target, alias, "dir");
    let activeCreations = 0;
    let maximumActiveCreations = 0;
    const pools: FakePool[] = [];
    const createPool = async () => {
      activeCreations += 1;
      maximumActiveCreations = Math.max(maximumActiveCreations, activeCreations);
      await Bun.sleep(10);
      activeCreations -= 1;
      const pool = new FakePool();
      pools.push(pool);
      return pool;
    };

    try {
      const [first, second] = await Promise.all([
        acquireBridge(target, options(true), { createPool }),
        acquireBridge(alias, options(true), { createPool }),
      ]);
      expect(realpathSync(alias)).toBe(realpathSync(target));
      expect(maximumActiveCreations).toBe(1);
      expect(pools).toHaveLength(2);
      expect(getBridgeLifecycleTopology()).toMatchObject({
        daemonProcesses: 0,
        routes: 2,
        subcClients: 2,
      });

      await Promise.all([releaseBridge(first), releaseBridge(second)]);
      expect(pools.map((pool) => pool.shutdownCalls)).toEqual([1, 1]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("one of two leases for the same root cannot discard the survivor's config", async () => {
    let factoryOptions: AftTransportFactoryOptions | undefined;
    const pool = new FakePool();
    const createPool = async (received: AftTransportFactoryOptions) => {
      factoryOptions = received;
      return pool;
    };
    const first = await acquireBridge(
      "/fixture/shared",
      { ...options(), configOverrides: { location: "shared" } },
      { createPool },
    );
    const second = await acquireBridge(
      "/fixture/shared",
      { ...options(), configOverrides: { location: "shared" } },
      { createPool },
    );

    await releaseBridge(first);
    expect(factoryOptions?.poolOptions.projectConfigLoader?.("/fixture/shared")).toEqual({
      location: "shared",
      edit_registration_per_request: true,
    });
    expect(getBridgeLifecycleTopology().routes).toBe(1);

    await releaseBridge(second);
    expect(pool.shutdownCalls).toBe(1);
  });

  test("standalone configure state is selected per canonical Location root", async () => {
    let factoryOptions: AftTransportFactoryOptions | undefined;
    const pool = new FakePool();
    const createPool = async (received: AftTransportFactoryOptions) => {
      factoryOptions = received;
      return pool;
    };
    const first = await acquireBridge(
      "/fixture/a",
      { ...options(), configOverrides: { location: "a" } },
      { createPool },
    );
    const second = await acquireBridge(
      "/fixture/b",
      { ...options(), configOverrides: { location: "b" } },
      { createPool },
    );

    expect(factoryOptions?.poolOptions.projectConfigLoader?.("/fixture/a")).toEqual({
      location: "a",
      edit_registration_per_request: true,
    });
    expect(factoryOptions?.poolOptions.projectConfigLoader?.("/fixture/b")).toEqual({
      location: "b",
      edit_registration_per_request: true,
    });

    await Promise.all([releaseBridge(first), releaseBridge(second)]);
  });

  test("each Location of a shared owner keeps the edit tool it registered", async () => {
    const pool = new FakePool();
    const sent: Array<{ command: string; params?: Record<string, unknown> }> = [];
    pool.bridge.send = async (command?: string, params?: Record<string, unknown>) => {
      sent.push({ command: command as string, params });
      return { success: true };
    };
    const overrides: string[] = [];
    pool.setConfigureOverride = (key?: string) => {
      overrides.push(key as string);
    };
    const createPool = async () => pool;
    const first = await acquireBridge("/fixture/a", options(), { createPool });
    const second = await acquireBridge("/fixture/b", options(), { createPool });

    const standard = captureEditRegistration(first, false);
    const hashline = captureEditRegistration(second, true);
    expect(standard?.format).toBe("standard");
    expect(hashline?.format).toBe("hashline");
    expect(standard?.lease).not.toBe(hashline?.lease);
    // The shared pool has no setting that one of them could decide for both.
    expect(overrides).toEqual([]);

    expect(captureEditRegistration(second, true)).toBe(hashline);
    expect(() => captureEditRegistration(second, false)).toThrow(
      "already registered with the hashline edit format, so it cannot also register the standard one",
    );

    await releaseBridge(first);
    expect(sent).toEqual([
      { command: "release_edit_registration", params: { lease: standard?.lease } },
    ]);
    // The last release stops the process, so there is nothing left to tell it.
    await releaseBridge(second);
    expect(sent).toHaveLength(1);
  });

  test("a Location with its own subc client registers the edit tool on that client", async () => {
    const pool = new FakePool();
    const overrides: Array<[string | undefined, unknown]> = [];
    pool.setConfigureOverride = (key?: string, value?: unknown) => {
      overrides.push([key, value]);
    };
    const location = await acquireBridge("/fixture/subc", options(true), {
      createPool: async () => pool,
    });
    expect(captureEditRegistration(location, true)).toBeUndefined();
    expect(captureEditRegistration(location, true)).toBeUndefined();
    expect(overrides).toEqual([["edit_slot_survives", true]]);
    expect(() => captureEditRegistration(location, false)).toThrow("hashline edit format");
    await releaseBridge(location);
  });

  test("a version mismatch after the creating Location is released goes to a live Location's handler", async () => {
    let factoryOptions: AftTransportFactoryOptions | undefined;
    const pool = new FakePool();
    const createPool = async (received: AftTransportFactoryOptions) => {
      factoryOptions = received;
      return pool;
    };
    const calls: string[] = [];
    const handler = (label: string) => async (binaryVersion: string, minVersion: string) => {
      calls.push(`${label}:${binaryVersion}<${minVersion}`);
      return `/fixture/${label}/aft`;
    };
    const first = await acquireBridge(
      "/fixture/a",
      { ...options(), poolOptions: { onVersionMismatch: handler("a") } },
      { createPool },
    );
    const second = await acquireBridge(
      "/fixture/b",
      { ...options(), poolOptions: { onVersionMismatch: handler("b") } },
      { createPool },
    );

    // The pool was built from the first Location's options. In the plugin that
    // handler swaps the binary through the first Location's own lease, which
    // throws once released, so after release a live Location must answer.
    await releaseBridge(first);
    expect(await factoryOptions?.poolOptions.onVersionMismatch?.("0.1.0", "0.2.0")).toBe(
      "/fixture/b/aft",
    );
    expect(calls).toEqual(["b:0.1.0<0.2.0"]);

    await releaseBridge(second);
    expect(await factoryOptions?.poolOptions.onVersionMismatch?.("0.1.0", "0.2.0")).toBeNull();
    expect(calls).toHaveLength(1);
  });
});
