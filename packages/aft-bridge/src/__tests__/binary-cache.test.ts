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
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getActiveLogger } from "../active-logger.js";
import { identitySidecarPath, writeBinaryIdentitySidecar } from "../binary-identity.js";
import { getBinaryName } from "../downloader.js";
import { findBinary } from "../resolver.js";
import { acquireEnv } from "./test-utils/env-guard.js";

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
    releaseEnv();
    rmSync(root, { recursive: true, force: true });
  });

  function cacheBinary(tag: string): string {
    const dir = join(cacheDir, tag);
    mkdirSync(dir, { recursive: true });
    const path = join(dir, getBinaryName());
    writeFileSync(path, tag);
    writeBinaryIdentitySidecar(path, tag, createHash("sha256").update(tag).digest("hex"));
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
    expect(readdirSync(cacheDir).sort()).toEqual(["v2.0.0", "v3.0.0", "v4.0.0"]);
  });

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
      const busy = cacheBinary("v2.0.0");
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
