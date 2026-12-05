/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Record every publish the LSP cache layer attempts, and optionally simulate
// a crash between the temp-file write and the rename into place. The fake
// below performs a real temp-file write plus rename (via the real node:fs,
// which is not mocked here), so the success path still exercises the full
// publish mechanics end to end.
const atomicCalls: Array<{ targetPath: string; contents: string }> = [];
let crashBetweenTempWriteAndRename = false;

mock.module("../logger.js", () => ({
  log: () => {},
  debug: () => {},
  warn: () => {},
  error: () => {},
  sessionLog: () => {},
  sessionDebug: () => {},
  sessionWarn: () => {},
  sessionError: () => {},
  getLogFilePath: () => "",
  flushLog: async () => {},
  bridgeLogger: { log: () => {}, warn: () => {}, error: () => {}, getLogFilePath: () => "" },
}));

mock.module("../atomic-file.js", () => ({
  writeAtomicFile: (targetPath: string, contents: string) => {
    atomicCalls.push({ targetPath, contents });
    if (crashBetweenTempWriteAndRename) {
      // The temp file is fully written, but the process dies before the
      // rename publishes it: the final path must never see partial content.
      writeFileSync(`${targetPath}.tmp-simulated-crash`, contents);
      throw new Error("simulated crash between temp write and rename");
    }
    const temporary = `${targetPath}.tmp-test-delegate`;
    writeFileSync(temporary, contents, { flag: "wx" });
    try {
      renameSync(temporary, targetPath);
    } finally {
      rmSync(temporary, { force: true });
    }
  },
}));

import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import {
  lspPackageDir,
  readInstalledMetaIn,
  readVersionCheck,
  writeInstalledMetaIn,
  writeVersionCheck,
} from "../lsp-cache.js";

let tempCache: string;
let tempDirs: string[];
let releaseEnv: (() => void) | undefined;

beforeEach(async () => {
  tempDirs = [];
  tempCache = mkdtempSync(join(tmpdir(), "aft-opencode-lsp-atomic-test-"));
  releaseEnv = await acquireEnv({ AFT_CACHE_DIR: tempCache });
});

afterEach(() => {
  crashBetweenTempWriteAndRename = false;
  atomicCalls.length = 0;
  releaseEnv?.();
  releaseEnv = undefined;
  rmSync(tempCache, { recursive: true, force: true });
  for (const dir of tempDirs) rmSync(dir, { recursive: true, force: true });
});

function freshDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "aft-opencode-lsp-atomic-dir-"));
  tempDirs.push(dir);
  return dir;
}

function tempLeftovers(dir: string): string[] {
  return readdirSync(dir).filter((entry) => entry.includes(".tmp-"));
}

describe("lsp-cache atomic record writes", () => {
  test("writeInstalledMetaIn publishes through a temp file and rename", () => {
    const dir = freshDir();
    writeInstalledMetaIn(dir, "1.2.3", "deadbeef");

    // The record must go through the atomic helper, not a direct write.
    expect(atomicCalls).toHaveLength(1);
    expect(atomicCalls[0]?.targetPath).toBe(join(dir, ".aft-installed"));

    const stored = readInstalledMetaIn(dir);
    expect(stored?.version).toBe("1.2.3");
    expect(stored?.sha256).toBe("deadbeef");
    expect(tempLeftovers(dir)).toEqual([]);
  });

  test("writeVersionCheck publishes through a temp file and rename", () => {
    writeVersionCheck("pkg-atomic", "4.5.6");

    expect(atomicCalls).toHaveLength(1);
    expect(atomicCalls[0]?.targetPath).toBe(
      join(lspPackageDir("pkg-atomic"), ".aft-version-check"),
    );

    const record = readVersionCheck("pkg-atomic");
    expect(record?.latest_eligible).toBe("4.5.6");
    expect(tempLeftovers(lspPackageDir("pkg-atomic"))).toEqual([]);
  });

  test("a crash before rename leaves no partial version-check file", () => {
    crashBetweenTempWriteAndRename = true;
    const dir = lspPackageDir("pkg-crash");
    mkdirSync(dir, { recursive: true });

    expect(() => writeVersionCheck("pkg-crash", "9.9.9")).toThrow(/simulated crash/);
    expect(existsSync(join(dir, ".aft-version-check"))).toBe(false);
    expect(readVersionCheck("pkg-crash")).toBeNull();
  });

  test("a crash before rename leaves no partial installed-meta file", () => {
    crashBetweenTempWriteAndRename = true;
    const dir = freshDir();

    // Installed-meta writes are best-effort: the crash is swallowed, but no
    // partial record may appear at the final path.
    writeInstalledMetaIn(dir, "1.0.0");
    expect(existsSync(join(dir, ".aft-installed"))).toBe(false);
    expect(readInstalledMetaIn(dir)).toBeNull();

    // The simulated crash debris is the test's own artifact; the real helper
    // removes its temp file in a finally, so drop it here.
    rmSync(join(dir, ".aft-installed.tmp-simulated-crash"), { force: true });
    expect(tempLeftovers(dir)).toEqual([]);
  });
});
