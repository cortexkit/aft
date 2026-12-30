/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, mock, spyOn, test } from "bun:test";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as bridge from "@cortexkit/aft-bridge";
import { SubcClient, SubcError } from "@cortexkit/subc-client";
/**
 * Pi plugin init must never execute the `aft` binary on the host thread.
 *
 * Pi runs extensions on one JavaScript thread. Asking a cached binary for
 * `--version` blocked it inside `posix_spawn` until the child was loaded,
 * which froze the host for up to a minute when the 85 MB binary had gone
 * cold. These tests boot the real extension against a cached stub `aft` that
 * records every time it is executed, and require that it was never run.
 *
 * Pi's eager bridge warmup (which spawns the bridge process itself, on
 * purpose) is skipped by starting from the home directory, so a recorded exec
 * can only come from binary resolution.
 */
import { linkCachedExecutable } from "../../../aft-bridge/src/__tests__/test-utils/cached-executable.js";
import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import { RetirementStandIn } from "../../../aft-bridge/src/__tests__/test-utils/retirement-stand-in.js";
import { writeBinaryIdentitySidecar } from "../../../aft-bridge/src/binary-identity.js";

type PiPlugin = typeof import("../index.js").default;

const PLUGIN_VERSION: string = (() => {
  try {
    return (require("../../package.json") as { version: string }).version;
  } catch {
    return "0.0.0";
  }
})();

describe.serial.skipIf(process.platform === "win32")(
  "Pi plugin init never executes the aft binary",
  () => {
    let tempDir: string;
    let home: string;
    let prevCwd: string;
    let execLog: string;
    let cachedAft: string;
    let releaseEnv: (() => void) | undefined;

    beforeEach(async () => {
      tempDir = mkdtempSync(join(tmpdir(), "aft-pi-no-exec-"));
      home = join(tempDir, "home");
      execLog = join(tempDir, "exec.log");
      const cacheHome = join(tempDir, "cache");
      releaseEnv = await acquireEnv({
        AFT_CACHE_DIR: undefined,
        AFT_STORAGE_DIR: undefined,
        AFT_BINARY_PATH: undefined,
        PATH: "",
        AFT_TEST_EXEC_LOG: execLog,
        HOME: home,
        PI_CODING_AGENT_DIR: join(tempDir, "agent"),
        // CI runners export XDG_CONFIG_HOME, which would point config reads
        // at the runner's real config instead of this test's.
        XDG_CONFIG_HOME: join(tempDir, "config"),
        XDG_STATE_HOME: join(tempDir, "state"),
        XDG_DATA_HOME: join(tempDir, "data"),
        XDG_CACHE_HOME: cacheHome,
      });

      const versionDir = join(cacheHome, "aft", "bin", `v${PLUGIN_VERSION}`);
      mkdirSync(versionDir, { recursive: true });
      cachedAft = join(versionDir, "aft");
      linkCachedExecutable(
        cachedAft,
        `#!/bin/sh\nprintf '%s\\n' "exec $*" >> "$AFT_TEST_EXEC_LOG"\necho "aft ${PLUGIN_VERSION}"\n`,
      );

      mkdirSync(home, { recursive: true });
      writeUserConfig({ lsp: { auto_install: false }, indexes: { semantic: false } });
      prevCwd = process.cwd();
      process.chdir(home);
    });

    afterEach(() => {
      mock.restore();
      process.chdir(prevCwd);
      releaseEnv?.();
      releaseEnv = undefined;
      rmSync(tempDir, { recursive: true, force: true });
    });

    function writeUserConfig(config: Record<string, unknown>): void {
      const dir = join(tempDir, "config", "cortexkit");
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, "aft.jsonc"), JSON.stringify(config));
    }

    async function loadPlugin(): Promise<PiPlugin> {
      const mod = await import(`../index.js?no-binary-exec-${Date.now()}-${Math.random()}`);
      return mod.default;
    }

    function makePi(): Parameters<PiPlugin>[0] {
      return {
        registerTool: () => {},
        registerCommand: () => {},
        on: () => {},
      } as Parameters<PiPlugin>[0];
    }

    test("a warm-cache factory registers tools without executing the cached binary", async () => {
      writeBinaryIdentitySidecar(cachedAft, PLUGIN_VERSION, "0".repeat(64));
      const tools: string[] = [];
      const pi = makePi();
      (pi as { registerTool: (tool: { name: string }) => void }).registerTool = (tool) => {
        tools.push(tool.name);
      };

      await (await loadPlugin())(pi);

      // Tool registration must not require resolving or executing the binary.
      expect(tools.length).toBeGreaterThan(0);
      // Pi's eager warmup may legitimately spawn the bridge process (the
      // stub logs that as an exec with no arguments): whether it is skipped
      // depends on the host's home directory, which Bun resolves from the
      // real account on Linux regardless of this test's HOME. What must never
      // happen during init is a version probe of the binary.
      const execs = existsSync(execLog) ? readFileSync(execLog, "utf8") : "";
      expect(execs.split("\n").filter((line) => line.trim() !== "exec" && line !== "")).toEqual([]);
    });

    test("subc mode resolves no local binary at all", async () => {
      // The connection file must exist: a missing one is the config error
      // state, which never reaches the transport choice.
      writeFileSync(join(tempDir, "subc-connection.json"), "{}");
      writeUserConfig({
        lsp: { auto_install: false },
        indexes: { semantic: false },
        subc: { connection_file: join(tempDir, "subc-connection.json") },
      });
      const resolverCalls: string[] = [];
      spyOn(bridge, "findBinarySync").mockImplementation(() => {
        resolverCalls.push("findBinarySync");
        return null;
      });
      spyOn(bridge, "findBinary").mockImplementation(async () => {
        resolverCalls.push("findBinary");
        return cachedAft;
      });
      spyOn(bridge, "ensureBinary").mockImplementation(async () => {
        resolverCalls.push("ensureBinary");
        return cachedAft;
      });
      let poolBinaryPath: string | null | undefined;
      let poolSubcFile: string | undefined;
      spyOn(bridge, "createAftTransportPool").mockImplementation(async (options) => {
        poolBinaryPath = options.binaryPath;
        poolSubcFile = options.subcConnectionFile;
        throw new Error("stop after the transport choice");
      });

      const pi = makePi();
      let read: any;
      pi.registerTool = (tool) => {
        if (tool.name === "read") read = tool;
      };
      await (await loadPlugin())(pi);
      expect(poolBinaryPath).toBeUndefined();
      expect(read).toBeDefined();
      await expect(
        read.execute("call", { path: "file.txt" }, undefined, undefined, {
          cwd: process.cwd(),
          hasUI: false,
        }),
      ).rejects.toThrow("stop after the transport choice");

      expect(poolSubcFile).toBe(join(tempDir, "subc-connection.json"));
      expect(poolBinaryPath).toBeNull();
      expect(resolverCalls).toEqual([]);
      expect(existsSync(execLog)).toBe(false);
    });

    test("the Pi extension uses its binary and shows a notice when the service retires the bind", async () => {
      const connection = join(tempDir, "retired-service.json");
      writeFileSync(connection, "{}");
      writeUserConfig({
        lsp: { auto_install: false },
        indexes: { semantic: false },
        subc: { connection_file: connection },
      });
      const service = new RetirementStandIn();
      service.bindError = new SubcError("plugins have retired", "plugin_retired");
      spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
      const resolveBinary = spyOn(bridge, "findBinarySync").mockReturnValue(cachedAft);
      const standalone = spyOn(bridge.BinaryBridge.prototype, "toolCall").mockResolvedValue({
        success: true,
        text: "Pi's own program",
      });
      const notices: string[] = [];
      const pi = Object.assign(makePi(), {
        ui: { notify: (message: string) => notices.push(message) },
      });
      let read: Parameters<typeof pi.registerTool>[0] | undefined;
      pi.registerTool = (tool) => {
        if (tool.name === "read") read = tool;
      };
      let shutdown: (() => Promise<void>) | undefined;
      pi.on = ((event: string, handler: () => Promise<void>) => {
        if (event === "session_shutdown") shutdown = handler;
      }) as typeof pi.on;
      await (await loadPlugin())(pi);
      try {
        expect(resolveBinary).not.toHaveBeenCalled();
        if (!read) throw new Error("Pi did not register read");
        const reply = await read.execute("call", { path: "file.txt" }, undefined, undefined, {
          cwd: process.cwd(),
          hasUI: false,
        } as Parameters<typeof read.execute>[4]);
        expect(reply.content).toContainEqual({ type: "text", text: "Pi's own program" });
        expect(standalone).toHaveBeenCalledTimes(1);
        expect(service.requests).toEqual([]);
        expect(resolveBinary).toHaveBeenCalledTimes(1);
        expect(notices.filter((message) => message.includes("now runs AFT 1.0"))).toEqual([
          "The CortexKit service now runs AFT 1.0, which this plugin can't use. AFT goes on with its own program. To move to the new version, run `ck setup --with aft`.",
        ]);
      } finally {
        await shutdown?.();
      }
    });

    test("missing binary instructions tell Pi users to install aft-pi", async () => {
      rmSync(cachedAft, { force: true });
      spyOn(globalThis, "fetch").mockImplementation(async () => {
        return new Response(null, { status: 404 });
      });
      const pi = makePi();
      let read: Parameters<typeof pi.registerTool>[0] | undefined;
      pi.registerTool = (tool) => {
        if (tool.name === "read") read = tool;
      };
      await (await loadPlugin())(pi);
      if (!read) throw new Error("Pi did not register read");
      await expect(
        read.execute("call", { path: "file.txt" }, undefined, undefined, {
          cwd: process.cwd(),
          hasUI: false,
        } as Parameters<typeof read.execute>[4]),
      ).rejects.toThrow(
        "  npm install @cortexkit/aft-pi        # installs platform-specific binary via npm",
      );
    });

    test("a cold-cache factory registers tools without binary resolution, downloads or migration", async () => {
      rmSync(join(tempDir, "cache", "aft", "bin"), { recursive: true, force: true });
      const started: string[] = [];
      spyOn(bridge, "findBinarySync").mockImplementation(() => {
        started.push("findBinarySync");
        return null;
      });
      spyOn(bridge, "findBinary").mockImplementation(async () => {
        started.push("findBinary");
        throw new Error("network disabled");
      });
      spyOn(bridge, "ensureBinary").mockImplementation(async () => {
        started.push("ensureBinary");
        throw new Error("network disabled");
      });
      spyOn(bridge, "createAftTransportPool").mockImplementation(async () => {
        started.push("pool");
        throw new Error("transport must remain lazy");
      });
      const tools: string[] = [];
      const pi = makePi();
      pi.registerTool = (tool) => {
        tools.push(tool.name);
      };
      await (await loadPlugin())(pi);
      expect(tools).toContain("read");
      expect(tools).toContain("write");
      expect(started).toEqual([]);
    });

    test.each([
      "Pi takeover",
      "Pi without marker",
      "OMP with marker",
    ])("honors Setup only in Pi: %s", async (scenario: string) => {
      const settings = join(tempDir, "agent");
      const markerDir = join(tempDir, "data", "cortexkit", "setup", "own-apps");
      mkdirSync(settings);
      if (scenario !== "Pi without marker") {
        const sample = JSON.parse(
          readFileSync(
            new URL("../../../../test-vectors/own-app-v1/new-plugin.json", import.meta.url),
            "utf8",
          ),
        );
        mkdirSync(markerDir, { recursive: true });
        writeFileSync(
          join(markerDir, "pi.json"),
          JSON.stringify({ ...sample, app: "pi", config_dirs: [settings] }),
        );
      }

      const binary = spyOn(bridge, "findBinary").mockResolvedValue(null);
      const cached = spyOn(bridge, "findBinarySync").mockReturnValue(null);
      const download = spyOn(bridge, "ensureBinary").mockRejectedValue(
        new Error("No downloads in the fixture"),
      );
      const pool = spyOn(bridge, "createAftTransportPool").mockRejectedValue(
        new Error("No transport in the fixture"),
      );
      const ownership = spyOn(bridge, "readOwnApp");
      const migrate = spyOn(bridge, "migrateAftConfigFile");
      const notify = mock(() => {});
      const pi = Object.assign(makePi(), {
        registerTool: mock(() => {}),
        registerCommand: mock(() => {}),
        registerMessageRenderer: mock(() => {}),
        on: mock(() => {}),
        ui: { notify },
        ...(scenario === "OMP with marker" ? { registerFileWriteFallback: () => {} } : {}),
      });

      const shared = globalThis as Record<symbol, unknown>;
      const stepsAside = Symbol.for("cortexkit.steps-aside/v1");
      // An earlier start in this process stepped aside.
      shared[stepsAside] = new Set(["@cortexkit/aft-pi"]);
      await (await loadPlugin())(pi);
      const announced = shared[stepsAside];
      delete shared[stepsAside];
      if (scenario !== "OMP with marker") {
        expect(announced).toEqual(new Set(scenario === "Pi takeover" ? ["@cortexkit/aft-pi"] : []));
      }
      if (scenario === "Pi takeover") {
        expect(notify.mock.calls).toEqual([
          [
            "The new CortexKit plugin does this now. You can remove this one from your settings.",
            "warning",
          ],
        ]);
        expect(pi.registerTool).not.toHaveBeenCalled();
        expect(pi.registerCommand).not.toHaveBeenCalled();
        expect(pi.registerMessageRenderer).not.toHaveBeenCalled();
        expect(pi.on).not.toHaveBeenCalled();
        expect(migrate).not.toHaveBeenCalled();
        expect(existsSync(execLog)).toBe(false);
      } else {
        expect(pi.registerTool).toHaveBeenCalled();
        expect(pi.registerCommand).toHaveBeenCalled();
        expect(pi.on).toHaveBeenCalled();
        expect(notify).not.toHaveBeenCalled();
      }
      expect(ownership).toHaveBeenCalledTimes(scenario === "OMP with marker" ? 0 : 1);
      expect(binary).not.toHaveBeenCalled();
      expect(cached).not.toHaveBeenCalled();
      expect(download).not.toHaveBeenCalled();
      expect(pool).not.toHaveBeenCalled();
    });

    test("Pi fresh-session hooks signal only new and fork lifetimes", async () => {
      writeBinaryIdentitySidecar(cachedAft, PLUGIN_VERSION, "0".repeat(64));
      let channel = 0;
      const pool = new bridge.SubcTransportPool({
        connectionFile: "/fake",
        harness: "pi",
        connect: async () => ({
          routeOpen: async () => ({ channel: ++channel, epoch: channel }) as never,
          request: async () => ({ structuredContent: { success: true, text: "status" } }),
          subscribe: () => {
            throw new Error("no background callbacks in this fixture");
          },
          closeRouteChannel: async () => undefined,
          close: () => undefined,
        }),
      });
      spyOn(bridge, "createAftTransportPool").mockImplementation(async () => pool);
      // The plugin's pool is created lazily on first demand, so session_start
      // hints land on the revivable wrapper first; its own test covers the
      // replay into the pool it creates. Here: only new and fork are forwarded.
      const starts = spyOn(bridge.RevivableTransportPool.prototype, "observeSessionStart");
      const handlers = new Map<string, Array<(event: unknown, ctx: unknown) => unknown>>();
      const pi = makePi();
      (
        pi as unknown as {
          on: (name: string, handler: (event: unknown, ctx: unknown) => unknown) => void;
        }
      ).on = (name, handler) => {
        const group = handlers.get(name) ?? [];
        group.push(handler);
        handlers.set(name, group);
      };
      try {
        await (await loadPlugin())(pi);
        for (const reason of ["startup", "reload", "resume", "new", "fork"]) {
          for (const handler of handlers.get("session_start") ?? []) {
            await handler(
              { type: "session_start", reason },
              { cwd: home, sessionManager: { getSessionId: () => `session-${reason}` } },
            );
          }
        }
        expect(starts.mock.calls).toEqual([
          [home, "session-new"],
          [home, "session-fork"],
        ]);
      } finally {
        starts.mockRestore();
        await pool.shutdown();
      }
    });

    test("Pi warms the first session's canonical root rather than its launch directory", async () => {
      const launch = join(tempDir, "launch");
      const session = join(tempDir, "session");
      const alias = join(tempDir, "alias");
      mkdirSync(launch);
      mkdirSync(session);
      symlinkSync(session, alias, "dir");
      process.chdir(launch);
      const sent: string[] = [];
      const getBridge = spyOn(
        bridge.RevivableTransportPool.prototype,
        "getBridge",
      ).mockImplementation(
        (root) =>
          ({
            send: async () => {
              sent.push(root);
              return { success: true };
            },
            cacheStatusSnapshot() {},
          }) as ReturnType<bridge.RevivableTransportPool["getBridge"]>,
      );
      const pi = makePi();
      const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
      (
        pi as unknown as {
          on: (name: string, handler: (event: unknown, ctx: unknown) => unknown) => void;
        }
      ).on = (name, handler) => {
        if (["session_start", "session_shutdown"].includes(name)) handlers.set(name, handler);
      };
      const context = { cwd: alias, sessionManager: { getSessionId: () => "root-test" } };
      try {
        await (await loadPlugin())(pi);
        await handlers.get("session_start")?.(
          { type: "session_start", reason: "startup" },
          context,
        );
        expect(sent).toEqual([realpathSync(session)]);
      } finally {
        getBridge.mockRestore();
        await handlers.get("session_shutdown")?.({ type: "session_shutdown" }, context);
      }
    });
  },
);
