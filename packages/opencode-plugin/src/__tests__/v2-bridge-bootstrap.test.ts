/// <reference path="../bun-test.d.ts" />

/**
 * OpenCode 2 boot coverage for the shared bridge bootstrap.
 *
 * The OpenCode 2 runtime entry once built its bridge environment by hand and
 * never resolved ONNX Runtime, so every bridge it spawned lacked
 * `_ort_dylib_dir` and fell back to a bare `dlopen("libonnxruntime.dylib")`.
 * These tests boot the real V2 entry (with the real Location lifecycle and a
 * real BridgePool) and read the configure payload of the first bridge the pool
 * builds, which is exactly what `BinaryBridge.spawnProcess` turns into
 * `ORT_DYLIB_PATH` for the child. A parity test then boots the OpenCode 1
 * entry and the OpenCode 2 entry against the same config and compares the
 * first-bridge configure payloads key by key and value by value.
 */

import { afterEach, describe, expect, mock, spyOn, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as bridge from "@cortexkit/aft-bridge";
import { SubcClient } from "@cortexkit/subc-client";
import { Effect } from "effect";
import { withHermeticGitEnv } from "../../../../tests/helpers/git-env.js";
import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import { RetirementStandIn } from "../../../aft-bridge/src/__tests__/test-utils/retirement-stand-in.js";
import { makeServerEffect } from "../entry/server-runtime.mjs";
import * as logger from "../logger.js";

type OpenCodePlugin = typeof import("../index.js").default;
type Overrides = Record<string, unknown>;
type PoolOptionsLike = { projectConfigLoader?: (root: string) => Overrides };

let releaseEnv: (() => void) | undefined;
let tempDir: string | undefined;
let importCounter = 0;

afterEach(() => {
  releaseEnv?.();
  releaseEnv = undefined;
  if (tempDir) rmSync(tempDir, { recursive: true, force: true });
  tempDir = undefined;
  mock.restore();
});

/** Let background resolutions (ONNX Runtime, LSP installs) settle. */
function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 20));
}

function v2Host(directory: string) {
  return {
    permission: { assert: () => Effect.void },
    location: { directory, project: { directory, canonical: directory } },
    tool: { transform: () => Effect.void },
  };
}

/** Everything V2 does beyond the bridge environment is inert here. */
const inertV2Surface = {
  registerRpc: () => Effect.succeed({ dispose: async () => {} }),
  registerTools: () => Effect.void,
  toolConsumers: () => ({}),
};

/** Real Location lifecycle over a real BridgePool; bridges are built but never spawned. */
function realBridgePoolAcquire(pools: bridge.BridgePool[]) {
  return (directory: string, options: bridge.AftTransportFactoryOptions) =>
    bridge.acquireBridge(directory, options, {
      createPool: async (factory) => {
        const pool = new bridge.BridgePool(
          factory.binaryPath,
          factory.poolOptions,
          factory.configOverrides,
        );
        pools.push(pool);
        return pool as unknown as bridge.AftTransportPool;
      },
    });
}

function firstBridgeConfigure(pool: bridge.AftTransportPool, root: string): Overrides {
  const built = pool.getBridge(root) as unknown as { configOverrides: Overrides };
  return { ...built.configOverrides };
}

test("OpenCode 2 Locations switch to the same standalone owner and report it once", async () => {
  tempDir = mkdtempSync(join(tmpdir(), "aft-v2-plugin-retirement-"));
  const project = join(tempDir, "project");
  const other = join(tempDir, "other");
  const connection = join(tempDir, "subc.json");
  mkdirSync(project);
  mkdirSync(other);
  writeFileSync(connection, "{}");
  releaseEnv = await acquireEnv({
    OPENCODE_CONFIG_DIR: join(tempDir, "opencode"),
    XDG_CONFIG_HOME: join(tempDir, "config"),
    XDG_DATA_HOME: join(tempDir, "data"),
  });
  const service = new RetirementStandIn("1.0.0-alpha.1");
  const connect = spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
  const ownProgram = spyOn(bridge.BinaryBridge.prototype, "toolCall").mockResolvedValue({
    success: true,
    text: "OpenCode's own program",
  });
  const warn = spyOn(logger, "warn").mockImplementation(() => {});
  const resolveBinary = mock(async () => "/aft/plugin");
  const pools: bridge.AftTransportPool[] = [];
  const registrations: bridge.EditRegistration[] = [];
  const start = makeServerEffect({
    ...inertV2Surface,
    loadConfig: () => ({ indexes: { semantic: false }, subc: { connection_file: connection } }),
    configLoadErrors: () => [],
    migrateConfigLocations: () => [],
    resolveVersion: () => "test",
    resolveBinary,
    resolveStorageRoot: () => join(tempDir as string, "storage"),
    buildConfigureParams: () => ({}),
    buildToolMap: () => ({}),
    registerRpc: (
      _context: unknown,
      _location: unknown,
      pool: bridge.AftTransportPool,
      ctx: { editRegistration: bridge.EditRegistration },
    ) => {
      pools.push(pool);
      registrations.push(ctx.editRegistration);
      return Effect.succeed({ dispose: async () => {} });
    },
    registerPromptHook: () => Effect.void,
    registerToolHooks: () => Effect.void,
    registerWorkflowHints: () => Effect.void,
    startLiveConfigReload: () => ({ stop: () => {} }),
  });
  try {
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          yield* start(v2Host(project));
          expect(resolveBinary).not.toHaveBeenCalled();
          expect(bridge.getStandaloneBridgeOwner(pools[0])).toBeUndefined();
          const first = yield* Effect.promise(() =>
            pools[0]
              .getBridge(project)
              .toolCall("one", "read", {}, { editRegistration: registrations[0] }),
          );
          expect(first.text).toBe("OpenCode's own program");
          expect(registrations[0]?.lease).toBeDefined();
          yield* start(v2Host(other));
          const second = yield* Effect.promise(() =>
            pools[1]
              .getBridge(other)
              .toolCall("two", "read", {}, { editRegistration: registrations[1] }),
          );
          expect(second.text).toBe("OpenCode's own program");
          const owner = bridge.getStandaloneBridgeOwner(pools[0]);
          expect(owner).toBeDefined();
          expect(bridge.getStandaloneBridgeOwner(pools[1])).toBe(owner);
          expect(ownProgram).toHaveBeenCalledTimes(2);
          expect(service.binds).toEqual([]);
          expect(connect).toHaveBeenCalledTimes(1);
          expect(
            warn.mock.calls
              .flat()
              .filter((message) => String(message).includes("now runs AFT 1.0")),
          ).toEqual([
            "The CortexKit service now runs AFT 1.0, which this plugin can't use. AFT goes on with its own program. To move to the new version, run `ck setup --with aft`.",
          ]);
        }),
      ),
    );
  } finally {
    // Logger spies can be shared by other startup tests in this Bun process.
    warn.mockClear();
    warn.mockRestore();
    connect.mockRestore();
    ownProgram.mockRestore();
  }
});

describe.serial("OpenCode Setup ownership", () => {
  test("V2 skips all startup work with a matching marker, and starts normally without it", async () => {
    tempDir = mkdtempSync(join(tmpdir(), "aft-v2-ownership-"));
    const configHome = join(tempDir, "config");
    const settings = join(configHome, "opencode");
    const dataHome = join(tempDir, "data");
    releaseEnv = await acquireEnv({
      OPENCODE_CONFIG_DIR: undefined,
      XDG_CONFIG_HOME: configHome,
      XDG_DATA_HOME: dataHome,
    });
    const markers = join(dataHome, "cortexkit", "setup", "own-apps");
    const marker = join(markers, "opencode2.json");
    const sample = JSON.parse(
      readFileSync(
        new URL("../../../../test-vectors/own-app-v1/new-plugin.json", import.meta.url),
        "utf8",
      ),
    );
    mkdirSync(markers, { recursive: true });
    writeFileSync(marker, JSON.stringify({ ...sample, config_dirs: [settings] }));

    const warn = spyOn(logger, "warn").mockImplementation(() => {});
    const loadConfig = mock(() => ({ indexes: { semantic: false }, lsp: { auto_install: false } }));
    const migrateConfigLocations = mock(() => []);
    const resolveBinary = mock(async () => "/never-spawned-aft");
    const acquireBridge = mock(async () => ({ setConfigureOverride: () => {} }));
    const registerTools = mock(() => Effect.void);
    const registerRpc = mock(inertV2Surface.registerRpc);
    const registerPromptHook = mock(() => Effect.void);
    const registerToolHooks = mock(() => Effect.void);
    const registerWorkflowHints = mock(() => Effect.void);
    const startLiveConfigReload = mock(() => ({ stop: () => {} }));
    const steppingAside = () => [
      ...(((globalThis as Record<symbol, unknown>)[Symbol.for("cortexkit.steps-aside/v1")] as
        | Set<string>
        | undefined) ?? []),
    ];
    let whileRunning: string[] = [];
    const start = () =>
      Effect.runPromise(
        Effect.scoped(
          makeServerEffect({
            ...inertV2Surface,
            loadConfig,
            configLoadErrors: () => [],
            migrateConfigLocations,
            resolveVersion: () => "test",
            resolveBinary,
            resolveStorageRoot: () => join(dataHome, "storage"),
            buildConfigureParams: () => ({}),
            isOrtAutoDownloadSupported: () => false,
            acquireBridge,
            releaseBridge: async () => {},
            buildToolMap: () => ({}),
            registerTools,
            registerRpc,
            registerPromptHook,
            registerToolHooks,
            registerWorkflowHints,
            startLiveConfigReload,
          })(v2Host(settings)).pipe(
            Effect.andThen(
              Effect.sync(() => {
                whileRunning = steppingAside();
              }),
            ),
          ),
        ),
      );
    const startup = [
      migrateConfigLocations,
      resolveBinary,
      acquireBridge,
      registerTools,
      registerRpc,
      registerPromptHook,
      registerToolHooks,
      registerWorkflowHints,
      startLiveConfigReload,
    ];

    await start();
    expect(loadConfig).not.toHaveBeenCalled();
    for (const step of startup) expect(step).not.toHaveBeenCalled();
    const steppedAside = [
      "The new CortexKit plugin does this now. You can remove this one from your settings.",
    ];
    expect(warn.mock.calls).toEqual([steppedAside]);
    // CortexKit's new plugin works in this folder only while it finds this entry.
    expect(whileRunning).toEqual([`@cortexkit/aft-opencode\n${settings}`]);
    expect(steppingAside()).toEqual([]);

    const now = Date.now();
    writeFileSync(
      marker,
      JSON.stringify({
        ...sample,
        config_dirs: [settings],
        state: "moving",
        until_ms: now + 60_000,
      }),
    );
    await start();
    expect(whileRunning).toEqual([]);
    expect(loadConfig).not.toHaveBeenCalled();
    warn.mockClear();

    rmSync(marker);
    await start();
    expect(whileRunning).toEqual([]);
    expect(loadConfig).toHaveBeenCalledTimes(2);
    for (const step of startup) expect(step).toHaveBeenCalledTimes(1);
    // A normal start can have warnings of its own.
    expect(warn.mock.calls.filter(([line]) => line === steppedAside[0])).toHaveLength(0);
  });
});

describe.serial("OpenCode 2 boot resolves ONNX Runtime through the shared bootstrap", () => {
  test("V2 failed tool construction releases the acquired pool and consumers", async () => {
    let releases = 0;
    let disposals = 0;
    const pool = { setConfigureOverride: () => {} };
    const dependencies = {
      ...inertV2Surface,
      loadConfig: () => ({ indexes: { semantic: false }, disabled_tools: [] }),
      configLoadErrors: () => [],
      migrateConfigLocations: () => [],
      resolveVersion: () => "test",
      resolveBinary: async () => "/never-spawned-aft",
      resolveStorageRoot: () => "/isolated/storage",
      buildConfigureParams: () => ({}),
      isOrtAutoDownloadSupported: () => false,
      acquireBridge: async () => pool,
      releaseBridge: async (released: unknown) => {
        expect(released).toBe(pool);
        releases++;
      },
      toolConsumers: () => ({
        dispose: () => {
          disposals++;
        },
      }),
      buildToolMap: () => {
        throw new Error("tool construction failed");
      },
    };
    await expect(
      Effect.runPromise(Effect.scoped(makeServerEffect(dependencies)(v2Host("/project")))),
    ).rejects.toThrow("tool construction failed");
    expect(releases).toBe(1);
    expect(disposals).toBe(1);
  });

  test("the first bridge the V2 entry builds carries _ort_dylib_dir", async () => {
    tempDir = mkdtempSync(join(tmpdir(), "aft-v2-ort-"));
    const project = join(tempDir, "project");
    mkdirSync(project, { recursive: true });
    const ortCalls: string[] = [];
    const pools: bridge.BridgePool[] = [];
    let configure: Overrides | undefined;

    const dependencies = {
      ...inertV2Surface,
      loadConfig: () => ({ indexes: { semantic: true }, disabled_tools: [] }),
      // The stubbed loadConfig never resets the real parse-failure registry, so
      // a parse failure recorded by an earlier test file in this process would
      // otherwise put this boot in the config error state.
      configLoadErrors: () => [],
      migrateConfigLocations: () => [],
      resolveVersion: () => "0.0.0-test",
      resolveBinary: async () => join(tempDir as string, "never-spawned-aft"),
      resolveStorageRoot: () => join(tempDir as string, "storage"),
      buildConfigureParams: (_directory: string, state: Overrides) => ({ ...state, config: [] }),
      ensureOnnxRuntime: async (storageDir: string) => {
        ortCalls.push(storageDir);
        return "/managed/onnxruntime/1.24.4";
      },
      isOrtAutoDownloadSupported: () => true,
      acquireBridge: realBridgePoolAcquire(pools),
      releaseBridge: bridge.releaseBridge,
      buildToolMap: () => ({}),
    };

    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          yield* makeServerEffect(dependencies)(v2Host(project));
          yield* Effect.promise(async () => {
            await settle();
            expect(pools).toHaveLength(1);
            configure = firstBridgeConfigure(pools[0] as never, project);
          });
        }),
      ),
    );

    expect(ortCalls).toEqual([join(tempDir, "storage")]);
    expect(configure?._ort_dylib_dir).toBe("/managed/onnxruntime/1.24.4");
    expect(configure?.harness).toBe("opencode");
    expect(configure?.storage_dir).toBe(join(tempDir, "storage"));
  });
});

/**
 * Stands in for the transport pool in both entries and reproduces how
 * BridgePool assembles the first bridge's configure payload: constructor
 * overrides, then runtime overrides, then the per-project loader.
 */
class RecordingPool {
  readonly runtime: Overrides = {};
  constructor(
    private readonly constructed: Overrides,
    private readonly options: PoolOptionsLike,
  ) {}
  setConfigureOverride(key: string, value: unknown): void {
    if (value === undefined) delete this.runtime[key];
    else this.runtime[key] = value;
  }
  firstSpawnConfigure(root: string): Overrides {
    return {
      ...this.constructed,
      ...this.runtime,
      ...(this.options.projectConfigLoader?.(root) ?? {}),
    };
  }
  getBridge(): never {
    throw new Error("no bridge spawns during the parity boot");
  }
  getActiveBridgeForRoot() {
    return null;
  }
  activeBridges() {
    return [];
  }
  async toolCall(): Promise<never> {
    throw new Error("no tool calls during the parity boot");
  }
  async reconfigure(): Promise<void> {}
  async replaceBinary(path: string): Promise<string> {
    return path;
  }
  async closeSession(): Promise<void> {}
  isShutdown() {
    return false;
  }
  async shutdown(): Promise<void> {}
}

describe.serial("OpenCode 1 and OpenCode 2 share bridge bootstrap configuration", () => {
  test("V1 ignores Setup ownership and the first bridge matches V2 apart from wake recovery and edit registration", async () => {
    tempDir = mkdtempSync(join(tmpdir(), "aft-v1-v2-parity-"));
    const project = join(tempDir, "project");
    mkdirSync(project, { recursive: true });
    const configHome = join(tempDir, "config");
    const settings = join(configHome, "opencode");
    const markerDir = join(tempDir, "data", "cortexkit", "setup", "own-apps");
    const marker = join(markerDir, "opencode2.json");
    const sample = JSON.parse(
      readFileSync(
        new URL("../../../../test-vectors/own-app-v1/new-plugin.json", import.meta.url),
        "utf8",
      ),
    );
    mkdirSync(markerDir, { recursive: true });
    writeFileSync(marker, JSON.stringify({ ...sample, config_dirs: [settings] }));
    mkdirSync(join(configHome, "cortexkit"), { recursive: true });
    writeFileSync(
      join(configHome, "cortexkit", "aft.jsonc"),
      JSON.stringify({ indexes: { semantic: true }, lsp: { auto_install: false } }),
    );
    releaseEnv = await acquireEnv({
      AFT_CACHE_DIR: undefined,
      AFT_STORAGE_DIR: undefined,
      AFT_BINARY_PATH: undefined,
      HOME: join(tempDir, "home"),
      OPENCODE_CONFIG_DIR: settings,
      XDG_CONFIG_HOME: configHome,
      XDG_CACHE_HOME: join(tempDir, "cache"),
      XDG_DATA_HOME: join(tempDir, "data"),
    });

    // The shared bootstrap's production dependencies stay real; only the
    // effects that would download, spawn, or migrate are stubbed underneath.
    spyOn(bridge, "findBinarySync").mockImplementation(() => join(tempDir as string, "aft"));
    spyOn(bridge, "ensureOnnxRuntime").mockImplementation(async () => "/managed/onnxruntime");
    const ownership = spyOn(bridge, "readOwnApp");

    const v1Pools: RecordingPool[] = [];
    spyOn(bridge, "createAftTransportPool").mockImplementation(async (options) => {
      const pool = new RecordingPool(options.configOverrides ?? {}, options.poolOptions);
      v1Pools.push(pool);
      return pool as unknown as bridge.AftTransportPool;
    });
    const mod = await import(`../index.js?v1-v2-parity=${importCounter++}`);
    const plugin = mod.default as OpenCodePlugin;
    const hooks = (await plugin({
      directory: project,
      client: {},
    } as Parameters<OpenCodePlugin>[0])) as {
      dispose?: () => Promise<void>;
      tool?: Record<string, unknown>;
    };
    await settle();
    expect(v1Pools).toHaveLength(1);
    expect(hooks.tool?.aft_outline).toBeDefined();
    expect(ownership).not.toHaveBeenCalled();
    const v1Configure = (v1Pools[0] as RecordingPool).firstSpawnConfigure(project);
    await hooks.dispose?.();
    rmSync(marker);

    const v2Pools: RecordingPool[] = [];
    let v2Configure: Overrides | undefined;
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          yield* makeServerEffect({
            ...inertV2Surface,
            acquireBridge: (directory: string, options: bridge.AftTransportFactoryOptions) =>
              bridge.acquireBridge(directory, options, {
                createPool: async (factory) => {
                  const pool = new RecordingPool(
                    factory.configOverrides ?? {},
                    factory.poolOptions,
                  );
                  v2Pools.push(pool);
                  return pool as unknown as bridge.AftTransportPool;
                },
              }),
          })(v2Host(project));
          yield* Effect.promise(async () => {
            await settle();
            expect(v2Pools).toHaveLength(1);
            v2Configure = (v2Pools[0] as RecordingPool).firstSpawnConfigure(project);
          });
        }),
      ),
    );

    expect(v1Configure).not.toHaveProperty("retain_unrouted_completions");
    // OpenCode 1 registers its edit tool once for the process. OpenCode 2 does
    // it per project, so there each request says it instead of the process start.
    const { edit_slot_survives: v1EditSlot, ...sharedConfigure } = v1Configure;
    expect(typeof v1EditSlot).toBe("boolean");
    expect(v2Configure).toEqual({
      ...sharedConfigure,
      retain_unrouted_completions: true,
      edit_registration_per_request: true,
    });
    for (const key of ["lsp_paths_extra", "lsp_auto_install_binaries", "lsp_inflight_installs"]) {
      expect(v1Configure).not.toHaveProperty(key);
    }
    // The keys this parity exists for; a regression in either entry that drops
    // one fails the equality above, these name what went missing.
    for (const key of [
      "_ort_dylib_dir",
      "harness",
      "storage_dir",
      "bash_permissions",
      "aft_search_registered",
      "edit_slot_survives",
      "config",
    ]) {
      expect(v1Configure).toHaveProperty(key);
    }
  });
});

describe.serial("OpenCode 2 live config reload", () => {
  test("each Location swaps its tool context config and stops the watch with the Location", async () => {
    tempDir = mkdtempSync(join(tmpdir(), "aft-v2-live-config-"));
    const project = join(tempDir, "project");
    mkdirSync(project, { recursive: true });
    const pools: bridge.BridgePool[] = [];
    let toolContext: { config: Record<string, unknown> } | undefined;
    let reloadOptions:
      | {
          directory: string;
          getConfig(): Record<string, unknown>;
          setConfig(config: Record<string, unknown>): void;
        }
      | undefined;
    let stopped = 0;

    const dependencies = {
      ...inertV2Surface,
      loadConfig: () => ({ disabled_tools: [] }),
      configLoadErrors: () => [],
      migrateConfigLocations: () => [],
      resolveVersion: () => "0.0.0-test",
      resolveBinary: async () => join(tempDir as string, "never-spawned-aft"),
      resolveStorageRoot: () => join(tempDir as string, "storage"),
      buildConfigureParams: (_directory: string, state: Overrides) => ({ ...state, config: [] }),
      ensureOnnxRuntime: async () => null,
      isOrtAutoDownloadSupported: () => false,
      acquireBridge: realBridgePoolAcquire(pools),
      releaseBridge: bridge.releaseBridge,
      buildToolMap: (context: { config: Record<string, unknown> }) => {
        toolContext = context;
        return {};
      },
      startLiveConfigReload: (options: NonNullable<typeof reloadOptions>) => {
        reloadOptions = options;
        return {
          reload: () => null,
          stop: () => {
            stopped += 1;
          },
        };
      },
    };

    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          yield* makeServerEffect(dependencies)(v2Host(project));
          yield* Effect.sync(() => {
            expect(reloadOptions?.directory).toBe(project);
            const swapped = {
              disabled_tools: [],
              file_access: { outside_project: "refuse" as const },
            };
            reloadOptions?.setConfig(swapped);
            // Tools read the Location's tool context on every call.
            expect(toolContext?.config).toBe(swapped);
            expect(reloadOptions?.getConfig()).toBe(swapped);
            expect(stopped).toBe(0);
          });
        }),
      ),
    );

    expect(stopped).toBe(1);
  });
});

test("V2 linked-worktree boot preserves Location storage and shell permission overrides end to end", async () => {
  tempDir = mkdtempSync(join(tmpdir(), "aft-v2-linked-"));
  const main = join(tempDir, "main");
  const worktree = join(tempDir, "linked");
  mkdirSync(main);
  const git = (...args: string[]) =>
    execFileSync("git", args, { cwd: main, env: withHermeticGitEnv(), stdio: "pipe" });
  git("init");
  git(
    "-c",
    "user.name=Fixture",
    "-c",
    "user.email=fixture@example.invalid",
    "commit",
    "--allow-empty",
    "-m",
    "fixture",
  );
  git("worktree", "add", "-b", "linked", worktree);
  const storage = join(tempDir, "location-storage");
  const pools: bridge.BridgePool[] = [];
  let configure: Overrides | undefined;
  const host = v2Host(worktree);
  host.location.project.canonical = main;
  const dependencies = {
    ...inertV2Surface,
    loadConfig: () => ({}),
    configLoadErrors: () => [],
    migrateConfigLocations: () => [],
    resolveVersion: () => "0.0.0-test",
    resolveBinary: async () => "never-spawned-aft",
    resolveStorageRoot: () => storage,
    buildConfigureParams: (_root: string, state: Overrides) => ({
      ...state,
      bash_permissions: { sentinel: "location" },
      config: [],
    }),
    ensureOnnxRuntime: async () => null,
    isOrtAutoDownloadSupported: () => true,
    acquireBridge: realBridgePoolAcquire(pools),
    releaseBridge: bridge.releaseBridge,
    buildToolMap: () => ({}),
  };
  await Effect.runPromise(
    Effect.scoped(
      Effect.gen(function* () {
        yield* makeServerEffect(dependencies)(host);
        configure = firstBridgeConfigure(pools[0] as never, worktree);
      }),
    ),
  );
  expect(configure?.storage_dir).toBe(storage);
  expect(configure?.bash_permissions).toEqual({ sentinel: "location" });
});
