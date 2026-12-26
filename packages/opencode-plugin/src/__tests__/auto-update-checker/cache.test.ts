import { afterEach, describe, expect, mock, spyOn, test } from "bun:test";
import * as childProcess from "node:child_process";
import { EventEmitter } from "node:events";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

mock.module("../../logger.js", () => ({
  log: mock(() => {}),
  debug: mock(() => {}),
  warn: mock(() => {}),
  error: mock(() => {}),
}));

const terminateNpmProcessTreeMock = mock((proc: childProcess.ChildProcess) => {
  proc.kill();
  return Promise.resolve();
});

// Make npm resolution deterministic so the test does not depend on the host
// environment having npm on PATH (the resolver now searches beyond PATH).
const realBridge = await import("@cortexkit/aft-bridge");
mock.module("@cortexkit/aft-bridge", () => ({
  ...realBridge,
  resolveNpm: () => ({ command: "/usr/bin/npm", binDir: "/usr/bin" }),
  npmInvocation: (_npm: unknown, args: readonly string[]) => ({
    command: "/usr/bin/npm",
    args: [...args],
  }),
  npmSpawnEnv: (_npm: unknown, base: NodeJS.ProcessEnv = process.env) => ({ ...base }),
  terminateNpmProcessTree: terminateNpmProcessTreeMock,
}));

/**
 * Lane G's auto-update-snapshot path (createAutoUpdateSnapshot in
 * cache.ts) calls `mkdtempSync` + `cpSync` to stage the installed
 * package directory before mutating it. Tests don't have a real
 * filesystem for those paths, so we stub both to no-op. Without these
 * stubs, `cpSync` throws ENOENT inside preparePackageUpdate's try
 * block and the function returns null (looking like a regression).
 */
function stubSnapshotFs() {
  const mkdtempSpy = spyOn(fs, "mkdtempSync").mockReturnValue("/tmp/aft-test-snapshot");
  const cpSpy = spyOn(fs, "cpSync").mockReturnValue(undefined);
  return () => {
    mkdtempSpy.mockRestore();
    cpSpy.mockRestore();
  };
}

let importCounter = 0;

function freshCacheImport() {
  return import(`../../hooks/auto-update-checker/cache.ts?test=${importCounter++}`);
}

afterEach(() => {
  mock.restore();
});

describe("auto-update-checker/cache", () => {
  describe("resolveInstallContext", () => {
    test("detects OpenCode packages install root from runtime package path", async () => {
      const existsSpy = spyOn(fs, "existsSync").mockImplementation(
        (p: fs.PathLike) =>
          String(p) ===
          "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest/package.json",
      );
      const { resolveInstallContext } = await freshCacheImport();

      expect(
        resolveInstallContext(
          "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest/node_modules/@cortexkit/aft-opencode/package.json",
        ),
      ).toEqual({
        installDir: "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest",
        packageJsonPath:
          "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest/package.json",
      });

      existsSpy.mockRestore();
    });

    test("does not fall back when runtime path exists but wrapper root is invalid", async () => {
      const existsSpy = spyOn(fs, "existsSync").mockReturnValue(false);
      const { resolveInstallContext } = await freshCacheImport();

      expect(
        resolveInstallContext(
          "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest/node_modules/@cortexkit/aft-opencode/package.json",
        ),
      ).toBeNull();

      existsSpy.mockRestore();
    });
  });

  describe("preparePackageUpdate", () => {
    test("returns null when no install context is available", async () => {
      const existsSpy = spyOn(fs, "existsSync").mockReturnValue(false);
      const { preparePackageUpdate } = await freshCacheImport();

      expect(preparePackageUpdate("0.17.2", "@cortexkit/aft-opencode", null)).toBeNull();

      existsSpy.mockRestore();
    });

    test("updates wrapper dependency and removes installed scoped package", async () => {
      const root = "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest";
      const existsSpy = spyOn(fs, "existsSync").mockImplementation((p: fs.PathLike) => {
        const value = String(p);
        return (
          value === `${root}/package.json` ||
          value === `${root}/node_modules/@cortexkit/aft-opencode`
        );
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((p: fs.PathOrFileDescriptor) => {
        if (String(p) === `${root}/package.json`) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        return "";
      });
      const writes: string[] = [];
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(
        (_path: fs.PathOrFileDescriptor, data: string | NodeJS.ArrayBufferView) => {
          writes.push(String(data));
        },
      );
      const renameSpy = spyOn(fs, "renameSync").mockImplementation(() => {});
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const restoreSnapshotFs = stubSnapshotFs();
      const { preparePackageUpdate } = await freshCacheImport();

      expect(
        preparePackageUpdate(
          "0.17.2",
          "@cortexkit/aft-opencode",
          `${root}/node_modules/@cortexkit/aft-opencode/package.json`,
        ),
      ).toBe(root);
      expect(JSON.parse(writes[0])).toEqual({
        dependencies: { "@cortexkit/aft-opencode": "0.17.2" },
      });
      expect(renameSpy).toHaveBeenCalledWith(expect.any(String), `${root}/package.json`);
      expect(rmSpy).toHaveBeenCalledWith(`${root}/node_modules/@cortexkit/aft-opencode`, {
        recursive: true,
        force: true,
      });

      existsSpy.mockRestore();
      readSpy.mockRestore();
      writeSpy.mockRestore();
      renameSpy.mockRestore();
      rmSpy.mockRestore();
      restoreSnapshotFs();
    });

    test("does not rewrite package.json when dependency is already target version", async () => {
      const root = "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest";
      const existsSpy = spyOn(fs, "existsSync").mockImplementation((p: fs.PathLike) => {
        const value = String(p);
        return (
          value === `${root}/package.json` ||
          value === `${root}/node_modules/@cortexkit/aft-opencode`
        );
      });
      const readSpy = spyOn(fs, "readFileSync").mockReturnValue(
        JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.2" } }),
      );
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(() => {});
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const restoreSnapshotFs = stubSnapshotFs();
      const { preparePackageUpdate } = await freshCacheImport();

      expect(
        preparePackageUpdate(
          "0.17.2",
          "@cortexkit/aft-opencode",
          `${root}/node_modules/@cortexkit/aft-opencode/package.json`,
        ),
      ).toBe(root);
      expect(writeSpy).not.toHaveBeenCalled();
      expect(rmSpy).toHaveBeenCalled();

      existsSpy.mockRestore();
      readSpy.mockRestore();
      writeSpy.mockRestore();
      rmSpy.mockRestore();
      restoreSnapshotFs();
    });
  });

  describe("runNpmInstallSafe", () => {
    test("returns true for successful npm install", async () => {
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      const spawnMock = spyOn(childProcess, "spawn").mockImplementation(() => {
        setTimeout(() => proc.emit("exit", 0), 0);
        return proc;
      });
      const { runNpmInstallSafe } = await freshCacheImport();

      expect(await runNpmInstallSafe("/tmp/opencode", { timeoutMs: 1000 })).toEqual({
        ok: true,
        stderrTail: undefined,
      });
      // Critical contract: we spawn `npm install` with the quiet flags so
      // background auto-updates don't dump audit/funding output into the
      // plugin log. Earlier versions called `bun install`, which generated
      // a parallel bun.lock that drifted from OpenCode's package-lock.json.
      // npm is now resolved beyond PATH (GUI-launch fix), so the command is the
      // resolved npm path (ending in npm / npm.cmd) and the spawn carries a
      // PATH-augmented env so npm's node sibling is reachable.
      expect(spawnMock).toHaveBeenCalledTimes(1);
      const [cmd, args, opts] = spawnMock.mock.calls[0] as [
        string,
        string[],
        { cwd: string; stdio: unknown; env?: NodeJS.ProcessEnv },
      ];
      expect(cmd).toMatch(process.platform === "win32" ? /npm\.cmd$|npm$/ : /\/npm$|^npm$/);
      expect(args).toEqual([
        "install",
        "--no-audit",
        "--no-fund",
        "--no-progress",
        "--ignore-scripts",
      ]);
      expect(opts.cwd).toBe("/tmp/opencode");
      expect(opts.stdio).toEqual(["ignore", "pipe", "pipe"]);
      expect(opts.env).toBeDefined();

      spawnMock.mockRestore();
    });

    test("kills install process and returns false on timeout", async () => {
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      const killMock = mock(() => true);
      proc.kill = killMock;
      const spawnMock = spyOn(childProcess, "spawn").mockReturnValue(proc);
      let releaseTermination: (() => void) | undefined;
      terminateNpmProcessTreeMock.mockImplementationOnce((child) => {
        child.kill();
        return new Promise<void>((resolve) => {
          releaseTermination = resolve;
        });
      });
      const { runNpmInstallSafe } = await freshCacheImport();

      let completed = false;
      const install = runNpmInstallSafe("/tmp/opencode", { timeoutMs: 1 }).then((result) => {
        completed = true;
        return result;
      });
      await new Promise((resolve) => setTimeout(resolve, 10));
      expect(completed).toBe(false);
      releaseTermination?.();
      expect(await install).toEqual({
        ok: false,
        reason: "timeout",
        stderrTail: undefined,
        timedOut: true,
      });
      expect(killMock).toHaveBeenCalled();
      expect(terminateNpmProcessTreeMock).toHaveBeenCalled();

      spawnMock.mockRestore();
    });

    test("a download that needs 90 seconds ends in an update", async () => {
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      proc.kill = mock(() => true);
      const spawnMock = spyOn(childProcess, "spawn").mockReturnValue(proc);
      const { runNpmInstallSafe } = await freshCacheImport();
      const timers: Array<{ run: () => void; ms: number }> = [];
      const timerSpy = spyOn(globalThis, "setTimeout").mockImplementation(((
        run: () => void,
        ms = 0,
      ) => {
        timers.push({ run, ms });
        return 0;
      }) as unknown as typeof setTimeout);
      try {
        const install = runNpmInstallSafe("/tmp/opencode");
        // 90 seconds pass: every shorter limit ends now, before npm does.
        for (const timer of timers) if (timer.ms <= 90_000) timer.run();
        proc.emit("exit", 0);

        expect(await install).toEqual({ ok: true, stderrTail: undefined });
        expect(timers.map((timer) => timer.ms)).toEqual([15 * 60 * 1000]);
      } finally {
        timerSpy.mockRestore();
        spawnMock.mockRestore();
      }
    });

    test("awaits termination immediately when an in-flight install is aborted", async () => {
      terminateNpmProcessTreeMock.mockClear();
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      proc.kill = mock(() => true);
      const spawnMock = spyOn(childProcess, "spawn").mockReturnValue(proc);
      terminateNpmProcessTreeMock.mockRejectedValueOnce(new Error("termination unknown"));
      const { runNpmInstallSafe } = await freshCacheImport();
      const controller = new AbortController();

      const install = runNpmInstallSafe("/tmp/opencode", {
        timeoutMs: 60_000,
        signal: controller.signal,
      });
      controller.abort();

      const result = await install;
      expect(result.ok).toBe(false);
      expect(result.reason).toContain("termination outcome unknown");
      expect(terminateNpmProcessTreeMock).toHaveBeenCalledTimes(1);
      spawnMock.mockRestore();
    });

    test("preserves a successful exit that wins a shutdown abort race", async () => {
      terminateNpmProcessTreeMock.mockClear();
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      proc.kill = mock(() => true);
      const spawnMock = spyOn(childProcess, "spawn").mockReturnValue(proc);
      const { runNpmInstallSafe } = await freshCacheImport();
      const controller = new AbortController();

      const install = runNpmInstallSafe("/tmp/opencode", { signal: controller.signal });
      proc.emit("exit", 0);
      controller.abort();

      expect(await install).toEqual({ ok: true, stderrTail: undefined });
      expect(terminateNpmProcessTreeMock).not.toHaveBeenCalled();
      spawnMock.mockRestore();
    });

    test("restores a staged snapshot when cancellation happens before spawn", async () => {
      const root = join(tmpdir(), "aft-auto-update-pre-spawn-abort");
      const packageJsonPath = join(root, "package.json");
      const packageDir = join(root, "node_modules", "@cortexkit", "aft-opencode");
      const runtimePath = join(packageDir, "package.json");
      const existsSpy = spyOn(fs, "existsSync").mockImplementation((path: fs.PathLike) => {
        const value = String(path);
        return value === packageJsonPath || value === packageDir;
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((path) => {
        if (String(path) === packageJsonPath) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        return "";
      });
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(() => {});
      const renameSpy = spyOn(fs, "renameSync").mockImplementation(() => {});
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const mkdtempSpy = spyOn(fs, "mkdtempSync").mockReturnValue(
        join(tmpdir(), "aft-test-pre-spawn-snapshot"),
      );
      const cpSpy = spyOn(fs, "cpSync").mockReturnValue(undefined);
      const { preparePackageUpdate, runNpmInstallSafe } = await freshCacheImport();
      const controller = new AbortController();
      controller.abort();

      expect(preparePackageUpdate("0.17.2", "@cortexkit/aft-opencode", runtimePath)).toBe(root);
      expect(await runNpmInstallSafe(root, { signal: controller.signal })).toEqual({
        ok: false,
        reason: "aborted",
      });
      expect(cpSpy).toHaveBeenCalledTimes(2);
      expect(preparePackageUpdate("0.17.3", "@cortexkit/aft-opencode", runtimePath)).toBe(root);
      expect(cpSpy).toHaveBeenCalledTimes(3);

      cpSpy.mockRestore();
      mkdtempSpy.mockRestore();
      rmSpy.mockRestore();
      renameSpy.mockRestore();
      writeSpy.mockRestore();
      readSpy.mockRestore();
      existsSpy.mockRestore();
    });

    test("quarantines the staged snapshot when process-tree termination is unconfirmed", async () => {
      const root = join(tmpdir(), "aft-auto-update-unknown");
      const packageJsonPath = join(root, "package.json");
      const packageDir = join(root, "node_modules", "@cortexkit", "aft-opencode");
      const runtimePath = join(packageDir, "package.json");
      const existsSpy = spyOn(fs, "existsSync").mockImplementation((path: fs.PathLike) => {
        const value = String(path);
        return value === packageJsonPath || value === packageDir;
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((path) => {
        if (String(path) === packageJsonPath) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        return "";
      });
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(() => {});
      const renameSpy = spyOn(fs, "renameSync").mockImplementation(() => {});
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const mkdtempSpy = spyOn(fs, "mkdtempSync").mockReturnValue(
        join(tmpdir(), "aft-test-snapshot"),
      );
      const cpSpy = spyOn(fs, "cpSync").mockReturnValue(undefined);
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      const spawnMock = spyOn(childProcess, "spawn").mockReturnValue(proc);
      terminateNpmProcessTreeMock.mockRejectedValueOnce(new Error("taskkill failed"));
      const { preparePackageUpdate, runNpmInstallSafe } = await freshCacheImport();

      expect(preparePackageUpdate("0.17.2", "@cortexkit/aft-opencode", runtimePath)).toBe(root);
      const writesAfterPrepare = writeSpy.mock.calls.length;
      const result = await runNpmInstallSafe(root, { timeoutMs: 1 });

      expect(result.ok).toBe(false);
      expect(result.timedOut).toBe(true);
      expect(result.reason).toBeDefined();
      const reason = String(result.reason);
      expect(reason).toContain("auto-update quarantined for this session");
      expect(reason).toContain("aft-test-snapshot");
      expect(terminateNpmProcessTreeMock).toHaveBeenCalled();
      expect(writeSpy).toHaveBeenCalledTimes(writesAfterPrepare);
      expect(cpSpy).toHaveBeenCalledTimes(1);
      expect(preparePackageUpdate("0.17.3", "@cortexkit/aft-opencode", runtimePath)).toBeNull();

      spawnMock.mockRestore();
      cpSpy.mockRestore();
      mkdtempSpy.mockRestore();
      rmSpy.mockRestore();
      renameSpy.mockRestore();
      writeSpy.mockRestore();
      readSpy.mockRestore();
      existsSpy.mockRestore();
    });

    test("captures stderr tail on npm install failure", async () => {
      const proc = new EventEmitter() as childProcess.ChildProcess;
      proc.stdout = new EventEmitter() as childProcess.ChildProcess["stdout"];
      proc.stderr = new EventEmitter() as childProcess.ChildProcess["stderr"];
      const spawnMock = spyOn(childProcess, "spawn").mockImplementation(() => {
        setTimeout(() => {
          proc.stderr?.emit("data", Buffer.from("MODULE_NOT_FOUND\n"));
          proc.emit("exit", 1);
        }, 0);
        return proc;
      });
      const { runNpmInstallSafe } = await freshCacheImport();

      expect(await runNpmInstallSafe("/tmp/opencode", { timeoutMs: 1000 })).toEqual({
        ok: false,
        reason: "npm install exited with code 1",
        stderrTail: "MODULE_NOT_FOUND\n",
      });

      spawnMock.mockRestore();
    });
  });

  describe("removeFromPackageLock (via preparePackageUpdate)", () => {
    /**
     * Regression test for the magic-context-style lockfile migration: the
     * auto-update flow used to clean entries from `bun.lock`, but OpenCode
     * generates `package-lock.json` (npm v7+) so cleaning the wrong
     * lockfile silently no-ops and `npm install` reuses the stale resolved
     * version. We must clean `package-lock.json` `packages` entries keyed
     * by `node_modules/<name>` (npm v7+ shape).
     */
    test("cleans package-lock.json packages entry (npm v7+ shape)", async () => {
      const root = "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest";
      const lockPath = `${root}/package-lock.json`;
      const lockContents = JSON.stringify({
        name: "@cortexkit/aft-opencode@latest",
        lockfileVersion: 3,
        packages: {
          "": { dependencies: { "@cortexkit/aft-opencode": "0.17.1" } },
          "node_modules/@cortexkit/aft-opencode": {
            version: "0.17.1",
            resolved: "https://registry.npmjs.org/...",
          },
          "node_modules/some-other-dep": { version: "1.0.0" },
        },
      });

      const existsSpy = spyOn(fs, "existsSync").mockImplementation((p: fs.PathLike) => {
        const value = String(p);
        return (
          value === `${root}/package.json` ||
          value === lockPath ||
          value === `${root}/node_modules/@cortexkit/aft-opencode`
        );
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((p: fs.PathOrFileDescriptor) => {
        const value = String(p);
        if (value === `${root}/package.json`) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        if (value === lockPath) return lockContents;
        return "";
      });
      const writes: { path: string; data: string }[] = [];
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(
        (path: fs.PathOrFileDescriptor, data: string | NodeJS.ArrayBufferView) => {
          writes.push({ path: String(path), data: String(data) });
        },
      );
      const renames: { from: string; to: string }[] = [];
      const renameSpy = spyOn(fs, "renameSync").mockImplementation((from, to) => {
        renames.push({ from: String(from), to: String(to) });
      });
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const restoreSnapshotFs = stubSnapshotFs();

      const { preparePackageUpdate } = await freshCacheImport();
      preparePackageUpdate(
        "0.17.2",
        "@cortexkit/aft-opencode",
        `${root}/node_modules/@cortexkit/aft-opencode/package.json`,
      );

      const lockRename = renames.find((r) => r.to === lockPath);
      expect(lockRename).toBeDefined();
      const lockWrite = writes.find((w) => w.path === lockRename?.from);
      expect(lockWrite).toBeDefined();
      const updatedLock = JSON.parse(lockWrite?.data ?? "{}");
      // Our package's `node_modules/...` entry should be gone — `npm install`
      // will recompute it against the new version we just wrote into
      // package.json.
      expect(updatedLock.packages["node_modules/@cortexkit/aft-opencode"]).toBeUndefined();
      // Sibling packages must NOT be touched. This guard catches the
      // accidental "delete everything" regression.
      expect(updatedLock.packages["node_modules/some-other-dep"]).toBeDefined();

      existsSpy.mockRestore();
      readSpy.mockRestore();
      writeSpy.mockRestore();
      renameSpy.mockRestore();
      rmSpy.mockRestore();
      restoreSnapshotFs();
    });

    test("cleans legacy npm v6 dependencies map alongside packages map", async () => {
      const root = "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest";
      const lockPath = `${root}/package-lock.json`;
      const lockContents = JSON.stringify({
        // npm v6 shape has `dependencies` only, no `packages`.
        dependencies: {
          "@cortexkit/aft-opencode": { version: "0.17.1", resolved: "..." },
          "some-other-dep": { version: "1.0.0" },
        },
      });

      const existsSpy = spyOn(fs, "existsSync").mockImplementation((p: fs.PathLike) => {
        const value = String(p);
        return (
          value === `${root}/package.json` ||
          value === lockPath ||
          value === `${root}/node_modules/@cortexkit/aft-opencode`
        );
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((p: fs.PathOrFileDescriptor) => {
        const value = String(p);
        if (value === `${root}/package.json`) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        if (value === lockPath) return lockContents;
        return "";
      });
      const writes: { path: string; data: string }[] = [];
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(
        (path: fs.PathOrFileDescriptor, data: string | NodeJS.ArrayBufferView) => {
          writes.push({ path: String(path), data: String(data) });
        },
      );
      const renames: { from: string; to: string }[] = [];
      const renameSpy = spyOn(fs, "renameSync").mockImplementation((from, to) => {
        renames.push({ from: String(from), to: String(to) });
      });
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const restoreSnapshotFs = stubSnapshotFs();

      const { preparePackageUpdate } = await freshCacheImport();
      preparePackageUpdate(
        "0.17.2",
        "@cortexkit/aft-opencode",
        `${root}/node_modules/@cortexkit/aft-opencode/package.json`,
      );

      const lockRename = renames.find((r) => r.to === lockPath);
      expect(lockRename).toBeDefined();
      const lockWrite = writes.find((w) => w.path === lockRename?.from);
      expect(lockWrite).toBeDefined();
      const updatedLock = JSON.parse(lockWrite?.data ?? "{}");
      expect(updatedLock.dependencies["@cortexkit/aft-opencode"]).toBeUndefined();
      expect(updatedLock.dependencies["some-other-dep"]).toBeDefined();

      existsSpy.mockRestore();
      readSpy.mockRestore();
      writeSpy.mockRestore();
      renameSpy.mockRestore();
      rmSpy.mockRestore();
      restoreSnapshotFs();
    });

    test("does not touch a stale bun.lock file (no longer the install target)", async () => {
      // We deliberately NO LONGER read or write bun.lock. If a user has one
      // lingering from an older AFT install, it must be left alone — npm
      // doesn't read it and writing JSON to it could corrupt a future
      // bun-based workflow.
      const root = "/home/user/.cache/opencode/packages/@cortexkit/aft-opencode@latest";
      const existsSpy = spyOn(fs, "existsSync").mockImplementation((p: fs.PathLike) => {
        const value = String(p);
        return (
          value === `${root}/package.json` ||
          value === `${root}/bun.lock` ||
          value === `${root}/node_modules/@cortexkit/aft-opencode`
        );
      });
      const readSpy = spyOn(fs, "readFileSync").mockImplementation((p: fs.PathOrFileDescriptor) => {
        if (String(p) === `${root}/package.json`) {
          return JSON.stringify({ dependencies: { "@cortexkit/aft-opencode": "0.17.1" } });
        }
        return "";
      });
      const writes: { path: string; data: string }[] = [];
      const writeSpy = spyOn(fs, "writeFileSync").mockImplementation(
        (path: fs.PathOrFileDescriptor, data: string | NodeJS.ArrayBufferView) => {
          writes.push({ path: String(path), data: String(data) });
        },
      );
      const rmSpy = spyOn(fs, "rmSync").mockReturnValue(undefined);
      const renameSpy = spyOn(fs, "renameSync").mockImplementation(() => {});

      const { preparePackageUpdate } = await freshCacheImport();
      preparePackageUpdate(
        "0.17.2",
        "@cortexkit/aft-opencode",
        `${root}/node_modules/@cortexkit/aft-opencode/package.json`,
      );

      // We touched package.json but NOT bun.lock.
      expect(writes.find((w) => w.path === `${root}/bun.lock`)).toBeUndefined();

      existsSpy.mockRestore();
      readSpy.mockRestore();
      writeSpy.mockRestore();
      rmSpy.mockRestore();
      renameSpy.mockRestore();
    });
  });
});

describe("auto-update-checker atomic manifest writes", () => {
  const pkgName = "@cortexkit/aft-opencode";

  function makeInstallRoot() {
    const root = fs.mkdtempSync(join(tmpdir(), "aft-atomic-manifest-"));
    const packageDir = join(root, "node_modules", "@cortexkit", "aft-opencode");
    fs.mkdirSync(packageDir, { recursive: true });
    const packageJsonPath = join(root, "package.json");
    const lockPath = join(root, "package-lock.json");
    const originalPackage = JSON.stringify({ dependencies: { [pkgName]: "0.17.1" } });
    const originalLock = JSON.stringify(
      {
        lockfileVersion: 3,
        packages: {
          "": { dependencies: { [pkgName]: "0.17.1" } },
          "node_modules/@cortexkit/aft-opencode": { version: "0.17.1" },
        },
        dependencies: { [pkgName]: { version: "0.17.1" } },
      },
      null,
      2,
    );
    fs.writeFileSync(packageJsonPath, originalPackage, "utf-8");
    fs.writeFileSync(lockPath, originalLock, "utf-8");
    fs.writeFileSync(
      join(packageDir, "package.json"),
      JSON.stringify({ name: pkgName, version: "0.17.1" }),
      "utf-8",
    );
    const runtimePath = join(packageDir, "package.json");
    return {
      root,
      packageDir,
      packageJsonPath,
      lockPath,
      originalPackage,
      originalLock,
      runtimePath,
    };
  }

  test("package.json and package-lock.json are replaced by rename, not overwritten in place", async () => {
    const f = makeInstallRoot();
    try {
      const pkgLink = join(f.root, "pkg-hardlink");
      const lockLink = join(f.root, "lock-hardlink");
      fs.linkSync(f.packageJsonPath, pkgLink);
      fs.linkSync(f.lockPath, lockLink);
      const originalPkgIno = fs.statSync(f.packageJsonPath).ino;

      const { preparePackageUpdate } = await freshCacheImport();
      expect(preparePackageUpdate("0.17.2", pkgName, f.runtimePath)).toBe(f.root);

      // A rename installs a fresh inode while the hard link still names the
      // old, untouched file. An in-place write would share both inode and bytes.
      expect(fs.statSync(f.packageJsonPath).ino).not.toBe(fs.statSync(pkgLink).ino);
      expect(fs.statSync(f.packageJsonPath).ino).not.toBe(originalPkgIno);
      expect(fs.readFileSync(pkgLink, "utf-8")).toBe(f.originalPackage);
      expect(JSON.parse(fs.readFileSync(f.packageJsonPath, "utf-8")).dependencies[pkgName]).toBe(
        "0.17.2",
      );

      expect(fs.statSync(f.lockPath).ino).not.toBe(fs.statSync(lockLink).ino);
      expect(fs.readFileSync(lockLink, "utf-8")).toBe(f.originalLock);
      const nextLock = JSON.parse(fs.readFileSync(f.lockPath, "utf-8"));
      expect(nextLock.packages["node_modules/@cortexkit/aft-opencode"]).toBeUndefined();

      expect(fs.readdirSync(f.root).filter((name) => name.endsWith(".tmp"))).toEqual([]);
    } finally {
      fs.rmSync(f.root, { recursive: true, force: true });
    }
  });

  test.skipIf(process.platform === "win32")("a linked package.json stays a link", async () => {
    const f = makeInstallRoot();
    try {
      const { preparePackageUpdate } = await freshCacheImport();
      const kept = join(f.root, "dotfiles-package.json");
      fs.renameSync(f.packageJsonPath, kept);
      fs.symlinkSync(kept, f.packageJsonPath);
      expect(preparePackageUpdate("0.17.2", pkgName, f.runtimePath)).toBe(f.root);
      expect(fs.lstatSync(f.packageJsonPath).isSymbolicLink()).toBe(true);
      expect(JSON.parse(fs.readFileSync(kept, "utf-8")).dependencies[pkgName]).toBe("0.17.2");
    } finally {
      fs.rmSync(f.root, { recursive: true, force: true });
    }
  });

  test("restoring a snapshot also replaces both files by rename", async () => {
    const f = makeInstallRoot();
    try {
      const { preparePackageUpdate, runNpmInstallSafe } = await freshCacheImport();
      expect(preparePackageUpdate("0.17.2", pkgName, f.runtimePath)).toBe(f.root);
      const pkgLink = join(f.root, "pkg-link-before-restore");
      const lockLink = join(f.root, "lock-link-before-restore");
      fs.linkSync(f.packageJsonPath, pkgLink);
      fs.linkSync(f.lockPath, lockLink);
      const beforeRestorePkg = fs.readFileSync(pkgLink, "utf-8");
      const beforeRestoreLock = fs.readFileSync(lockLink, "utf-8");
      expect(beforeRestorePkg).not.toBe(f.originalPackage);

      const controller = new AbortController();
      controller.abort();
      const result = await runNpmInstallSafe(f.root, { signal: controller.signal });
      expect(result).toEqual({ ok: false, reason: "aborted" });

      expect(fs.readFileSync(f.packageJsonPath, "utf-8")).toBe(f.originalPackage);
      expect(fs.readFileSync(f.lockPath, "utf-8")).toBe(f.originalLock);
      // Hard links to the pre-restore inodes kept the pre-restore bytes.
      expect(fs.readFileSync(pkgLink, "utf-8")).toBe(beforeRestorePkg);
      expect(fs.readFileSync(lockLink, "utf-8")).toBe(beforeRestoreLock);
      expect(fs.readdirSync(f.root).filter((name) => name.endsWith(".tmp"))).toEqual([]);
    } finally {
      fs.rmSync(f.root, { recursive: true, force: true });
    }
  });
});
