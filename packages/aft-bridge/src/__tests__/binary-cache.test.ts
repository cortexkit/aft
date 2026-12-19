/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  promises as fs,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { getActiveLogger } from "../active-logger.js";
import { identitySidecarPath, writeBinaryIdentitySidecar } from "../binary-identity.js";
import { DOWNLOAD_LOCK_NAME, tryAcquireDownloadLock } from "../download-lock.js";
import { getBinaryName } from "../downloader.js";
import { MXC_LAUNCHER_NAME, PLATFORM_ARCH_MAP } from "../platform.js";
import { BridgePool } from "../pool.js";
import {
  __setEnsureBinaryForTests,
  __setNpmPlatformPackageForTests,
  findBinary,
} from "../resolver.js";
import { cachedExecutable } from "./test-utils/cached-executable.js";
import { acquireEnv } from "./test-utils/env-guard.js";

const OLD = new Date(Date.now() - 31 * 24 * 60 * 60 * 1000);

describe("binary cache pruning", () => {
  let root: string;
  let cacheDir: string;
  let releaseEnv: () => void;

  beforeEach(async () => {
    root = mkdtempSync(join(tmpdir(), "aft-cache-prune-"));
    cacheDir = join(root, "bin");
    releaseEnv = await acquireEnv({ AFT_CACHE_DIR: root, AFT_BINARY_PATH: undefined });
  });

  afterEach(() => {
    __setEnsureBinaryForTests(null);
    __setNpmPlatformPackageForTests(null);
    releaseEnv();
    rmSync(root, { recursive: true, force: true });
  });

  function cacheBinary(tag: string, legacyFlat = false): string {
    const arch =
      process.platform === "win32" && !legacyFlat
        ? PLATFORM_ARCH_MAP.win32?.[process.arch]
        : undefined;
    const dir = join(cacheDir, tag, arch ?? "");
    mkdirSync(dir, { recursive: true });
    const path = join(dir, getBinaryName());
    writeFileSync(path, tag);
    utimesSync(path, OLD, OLD);
    const hash = createHash("sha256").update(tag).digest("hex");
    writeBinaryIdentitySidecar(path, tag, hash);
    if (arch) {
      const launcher = join(dir, MXC_LAUNCHER_NAME);
      writeFileSync(launcher, tag);
      writeBinaryIdentitySidecar(launcher, tag, hash);
    }
    return path;
  }

  test("keeps the newest three by SemVer plus the resolved downgrade", async () => {
    for (const tag of ["v2.9.9", "v2.10.0-rc.10", "v2.10.1", "v2.10.0-rc.2", "v2.10.0"]) {
      cacheBinary(tag);
    }
    const pinned = cacheBinary("v2.0.0");
    mkdirSync(join(cacheDir, "vnotes"));
    writeFileSync(join(cacheDir, "v3.0.0"), "not a directory");
    for (const name of ["git-hooks", "lsp-binaries", "lsp-packages"]) {
      mkdirSync(join(root, name, "v1.0.0"), { recursive: true });
      writeFileSync(join(root, name, "v1.0.0", "keep"), name);
    }
    symlinkSync(join(root, "lsp-binaries"), join(cacheDir, "v4.0.0"), "junction");

    await expect(findBinary("v2.0.0")).resolves.toBe(pinned);
    expect(readdirSync(cacheDir).sort()).toEqual([
      "v2.0.0",
      "v2.10.0",
      "v2.10.0-rc.10",
      "v2.10.1",
      "v3.0.0",
      "v4.0.0",
      "vnotes",
    ]);
    expect(readFileSync(pinned, "utf8")).toBe("v2.0.0");
    for (const name of ["git-hooks", "lsp-binaries", "lsp-packages"]) {
      expect(readFileSync(join(root, name, "v1.0.0", "keep"), "utf8")).toBe(name);
    }
  });

  test("retries a failed retirement even when only three version directories remain", async () => {
    cacheBinary("v1.0.0");
    cacheBinary("v2.0.0");
    cacheBinary("v3.0.0");
    const selected = cacheBinary("v4.0.0");
    const rm = fs.rm;
    const logger = getActiveLogger();
    const warning = logger ? spyOn(logger, "warn") : spyOn(console, "error");
    const remove = spyOn(fs, "rm").mockImplementation(async (path, options) => {
      if (typeof path === "string" && path.startsWith(join(cacheDir, ".prune-"))) {
        throw Object.assign(new Error("injected cache removal failure"), { code: "EPERM" });
      }
      return rm(path, options);
    });
    try {
      await expect(findBinary("4.0.0")).resolves.toBe(selected);
      expect(
        warning.mock.calls.some(([message]) =>
          String(message).includes("injected cache removal failure"),
        ),
      ).toBe(true);
    } finally {
      remove.mockRestore();
      warning.mockRestore();
    }

    const [retired, ...versions] = readdirSync(cacheDir).sort();
    expect(retired).toMatch(/^\.prune-/);
    expect(versions).toEqual(["v2.0.0", "v3.0.0", "v4.0.0"]);
    await expect(findBinary("4.0.0")).resolves.toBe(selected);
    expect(readdirSync(cacheDir).sort()).toEqual(["v2.0.0", "v3.0.0", "v4.0.0"]);
  });

  test("synchronous cache hits prune in the background without counting the resolved version twice", () => {
    for (const tag of ["v2.0.0", "v1.0.0", "v3.0.0"]) cacheBinary(tag);
    const selected = cacheBinary("v4.0.0");

    const result = spawnSync(
      process.execPath,
      [
        "-e",
        'import { findBinarySync } from "./src/resolver.ts"; console.log(findBinarySync("4.0.0"));',
      ],
      { cwd: join(import.meta.dir, "../.."), encoding: "utf8" },
    );

    expect(result.error).toBeUndefined();
    expect(result.status).toBe(0);
    expect(result.stdout.trim()).toBe(selected);
    expect(statSync(join(cacheDir, "v4.0.0", ".last-used")).mtimeMs).toBeGreaterThan(OLD.getTime());
    expect(readdirSync(cacheDir).sort()).toEqual(["v2.0.0", "v3.0.0", "v4.0.0"]);
  });

  test("a recent resolve keeps an older version available to another host", async () => {
    const held = cacheBinary("v1.0.0");
    const stamp = join(cacheDir, "v1.0.0", ".last-used");
    writeFileSync(stamp, "");
    utimesSync(stamp, OLD, OLD);
    await expect(findBinary("1.0.0")).resolves.toBe(held);
    const stale = cacheBinary("v1.1.0");
    const now = new Date();
    utimesSync(stale, now, now);
    const staleStamp = join(cacheDir, "v1.1.0", ".last-used");
    writeFileSync(staleStamp, "");
    utimesSync(staleStamp, OLD, OLD);
    for (const tag of ["v2.0.0", "v3.0.0", "v4.0.0"]) cacheBinary(tag);

    await findBinary("4.0.0");
    expect(readdirSync(cacheDir).sort()).toEqual(["v1.0.0", "v2.0.0", "v3.0.0", "v4.0.0"]);
    expect(readFileSync(held, "utf8")).toBe("v1.0.0");
    expect(statSync(held).mtimeMs).toBeLessThan(Date.now() - 30 * 24 * 60 * 60 * 1000);
  });

  test("pruning skips an npm writer and reclaims a stale download lock", async () => {
    const beingReplaced = cacheBinary("v1.0.0");
    rmSync(identitySidecarPath(beingReplaced));
    cacheBinary("v1.1.0");
    const staleDir = join(cacheDir, "v1.1.0");
    const abandonedLock = join(staleDir, DOWNLOAD_LOCK_NAME);
    writeFileSync(abandonedLock, "abandoned owner");
    utimesSync(abandonedLock, OLD, OLD);
    for (const tag of ["v2.0.0", "v3.0.0", "v4.0.0"]) cacheBinary(tag);

    const source = join(root, "npm-aft");
    writeFileSync(source, "replacement");
    if (process.platform === "win32") writeFileSync(join(root, MXC_LAUNCHER_NAME), "launcher");
    __setNpmPlatformPackageForTests(() => ({ binaryPath: source, version: "1.0.0" }));
    const copying = Promise.withResolvers<void>();
    const resume = Promise.withResolvers<void>();
    const copyFile = fs.copyFile;
    const copy = spyOn(fs, "copyFile").mockImplementation(async (src, dest, mode) => {
      copying.resolve();
      await resume.promise;
      return copyFile(src, dest, mode);
    });
    let pruneHeldLock = false;
    const renameDirectory = fs.rename;
    const rename = spyOn(fs, "rename").mockImplementation(async (from, to) => {
      if (from === staleDir) {
        const competing = tryAcquireDownloadLock(abandonedLock);
        pruneHeldLock = competing === null;
        competing?.();
      }
      return renameDirectory(from, to);
    });
    const writing = findBinary("1.0.0");
    try {
      await Promise.race([
        copying.promise,
        writing.then(() => {
          throw new Error("npm resolution finished without copying the binary");
        }),
      ]);
      const competing = tryAcquireDownloadLock(join(cacheDir, "v1.0.0", DOWNLOAD_LOCK_NAME));
      competing?.();
      expect(competing).toBeNull();

      await findBinary("4.0.0");
      expect(pruneHeldLock).toBe(true);
      expect(readFileSync(beingReplaced, "utf8")).toBe("v1.0.0");
      expect(readdirSync(cacheDir).sort()).toEqual(["v1.0.0", "v2.0.0", "v3.0.0", "v4.0.0"]);
    } finally {
      resume.resolve();
      copy.mockRestore();
      rename.mockRestore();
      await writing;
    }
    expect(readFileSync(beingReplaced, "utf8")).toBe("replacement");
  });

  test.skipIf(process.platform === "win32")(
    "a pool re-resolves its pruned binary before spawning",
    async () => {
      const old = cacheBinary("v1.2.3");
      const saved = await findBinary("1.2.3");
      const pool = new BridgePool(saved, { idleTimeoutMs: Infinity, maxRestarts: 0 });
      try {
        rmSync(dirname(old), { recursive: true });
        const replacement = cachedExecutable(`#!/usr/bin/env node
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id } = JSON.parse(line);
  process.stdout.write(JSON.stringify({ id, success: true, version: "1.2.3" }) + "\\n");
});
`);
        __setNpmPlatformPackageForTests(() => ({ binaryPath: replacement, version: "1.2.3" }));
        __setEnsureBinaryForTests(async (version) => {
          throw new Error(`unexpected download for ${version}`);
        });
        const bridge = pool.getBridge(root);
        const response = await bridge.send("version");
        expect(response.version).toBe("1.2.3");
        expect(readFileSync(old, "utf8")).toBe(readFileSync(replacement, "utf8"));
      } finally {
        await pool.shutdown();
      }
    },
  );

  test("a Windows sharing violation leaves the busy entry intact and does not fail resolution", async () => {
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
    Object.defineProperty(process, "platform", { ...platform, value: "win32" });
    const unlink = fs.unlink;
    const remove = spyOn(fs, "unlink");
    const logger = getActiveLogger();
    const warning = logger ? spyOn(logger, "warn") : spyOn(console, "error");
    try {
      const selected = cacheBinary("v6.0.0");
      for (const tag of ["v5.0.0", "v4.0.0", "v3.0.0", "v1.0.0"]) cacheBinary(tag);
      const lock = join(cacheDir, "v3.0.0", ".download.lock");
      writeFileSync(lock, "active download");
      const busy = cacheBinary("v2.0.0", true);
      remove.mockImplementation(async (path) => {
        if (path === busy) throw Object.assign(new Error("sharing violation"), { code: "EPERM" });
        return unlink(path);
      });

      await expect(findBinary("6.0.0")).resolves.toBe(selected);
      expect(readFileSync(busy, "utf8")).toBe("v2.0.0");
      expect(readFileSync(identitySidecarPath(busy), "utf8")).toContain("2.0.0");
      expect(readFileSync(lock, "utf8")).toBe("active download");
      expect(readdirSync(cacheDir).sort()).toEqual([
        "v2.0.0",
        "v3.0.0",
        "v4.0.0",
        "v5.0.0",
        "v6.0.0",
      ]);
      expect(
        warning.mock.calls.some(([message]) => String(message).includes("sharing violation")),
      ).toBe(true);
    } finally {
      remove.mockRestore();
      warning.mockRestore();
      Object.defineProperty(process, "platform", platform);
    }
  });
});
