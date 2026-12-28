/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { hostname, tmpdir } from "node:os";
import { join } from "node:path";
import { gzipSync } from "node:zlib";

import { getActiveLogger } from "../active-logger.js";
import {
  __waitForIdentityWritesForTests,
  isTrustedCachedBinary,
  readBinaryIdentity,
  writeBinaryIdentitySidecar,
} from "../binary-identity.js";
import { MAX_BINARY_BYTES, MAX_DOWNLOAD_BYTES } from "../download-asset.js";
import { formatFetchError } from "../fetch-error.js";
import { MXC_LAUNCHER_NAME, PLATFORM_ARCH_MAP, PLATFORM_ASSET_MAP } from "../platform.js";
import { __setOffThreadVersionProbeForTests } from "../version-probe.js";
import { linkCachedExecutable } from "./test-utils/cached-executable.js";
import { acquireEnv } from "./test-utils/env-guard.js";

const shellFixtureSkipReason =
  process.platform === "win32" ? "POSIX shell fixture is unavailable on Windows" : "";

function shellFixtureAvailable(): boolean {
  if (!shellFixtureSkipReason) return true;
  if (process.env.CI === "true") throw new Error(shellFixtureSkipReason);
  return false;
}

async function captureBridgeErrors(run: () => Promise<unknown>): Promise<string[]> {
  const lines: string[] = [];
  const active = getActiveLogger();
  if (active) {
    const original = active.error;
    active.error = (message) => {
      lines.push(message);
    };
    try {
      await run();
      return lines;
    } finally {
      active.error = original;
    }
  }
  const original = console.error;
  console.error = (...args: unknown[]) => {
    lines.push(args.map((value) => String(value)).join(" "));
  };
  try {
    await run();
    return lines;
  } finally {
    console.error = original;
  }
}

describe("downloadBinary hardened transport", () => {
  let tmpDir: string;
  let releaseEnv: (() => void) | undefined;
  let originalFetch: typeof fetch;

  beforeEach(async () => {
    tmpDir = mkdtempSync(join(tmpdir(), "aft-download-test-"));
    // The shared cache resolver reads AFT_CACHE_DIR first, then the
    // platform-specific cache environment variables.
    const cacheEnv =
      process.platform === "win32" ? { LOCALAPPDATA: tmpDir } : { XDG_CACHE_HOME: tmpDir };
    // AFT_CACHE_DIR outranks the platform vars in the resolver, and CI exports
    // one ambiently; clear it so the tmpDir sandbox wins.
    releaseEnv = await acquireEnv({ AFT_CACHE_DIR: undefined, LOCALAPPDATA: tmpDir, ...cacheEnv });
    originalFetch = globalThis.fetch;
  });

  afterEach(() => {
    releaseEnv?.();
    releaseEnv = undefined;
    globalThis.fetch = originalFetch;
    rmSync(tmpDir, { recursive: true, force: true });
  });

  function currentAssetName(): string {
    const platformKey = PLATFORM_ARCH_MAP[process.platform]?.[process.arch];
    const assetName = platformKey ? PLATFORM_ASSET_MAP[platformKey] : undefined;
    if (!assetName)
      throw new Error(`unsupported test platform ${process.platform}-${process.arch}`);
    return assetName;
  }

  function cacheArch(): string {
    return process.platform === "win32" ? (PLATFORM_ARCH_MAP.win32?.[process.arch] ?? "") : "";
  }

  const hashOf = (bytes: string | Buffer) => createHash("sha256").update(bytes).digest("hex");

  function checksumsForCurrentTarget(hash: string, gzipHash?: string): string {
    const names = [currentAssetName()];
    if (cacheArch()) names.push(`aft-mxc-launch-${cacheArch()}.exe`);
    return names
      .map((name) => `${hash}  ${name}\n${gzipHash ? `${gzipHash}  ${name}.gz\n` : ""}`)
      .join("");
  }

  test("download interruption does not re-signal a host with its own SIGINT policy", async () => {
    const { downloadBinary } = await import(`../downloader.js?signal-policy-${Date.now()}`);
    let entered!: () => void;
    const fetched = new Promise<void>((resolve) => {
      entered = resolve;
    });
    globalThis.fetch = ((_url: unknown, options: RequestInit) =>
      new Promise((_resolve, reject) => {
        options.signal?.addEventListener("abort", () => reject(new Error("interrupted")), {
          once: true,
        });
        entered();
      })) as typeof fetch;
    const originalKill = process.kill;
    let reSignals = 0;
    const hostHandler = () => {};
    process.on("SIGINT", hostHandler);
    process.kill = (() => {
      reSignals++;
      return true;
    }) as typeof process.kill;
    const download = downloadBinary("1.2.3");
    try {
      await fetched;
      process.emit("SIGINT");
      await download;
      expect(reSignals).toBe(0);
    } finally {
      process.kill = originalKill;
      process.off("SIGINT", hostHandler);
    }
  });

  test("dedupes concurrent same-version downloads and writes one final binary", async () => {
    if (!shellFixtureAvailable()) return;
    const { downloadBinary, getBinaryName } = await import(
      `../downloader.js?transport-dedupe-${Date.now()}`
    );
    const payload = Buffer.from("#!/bin/sh\necho aft 1.2.3\n");
    const gzip = gzipSync(payload);
    const sha256 = hashOf(payload);
    let binaryFetches = 0;
    const cacheDir = join(tmpDir, "aft", "bin");
    for (const tag of ["v1.4.0", "v1.10.0", "v2.0.0", "v1.1.0"]) {
      mkdirSync(join(cacheDir, tag), { recursive: true });
    }
    const obsolete = join(cacheDir, "v1.1.0", getBinaryName());
    writeFileSync(obsolete, "old binary");
    const old = new Date(Date.now() - 31 * 24 * 60 * 60 * 1000);
    utimesSync(obsolete, old, old);

    globalThis.fetch = (async (url: string | URL | Request) => {
      const rawUrl = String(url);
      if (rawUrl.endsWith("checksums.sha256")) {
        return new Response(checksumsForCurrentTarget(sha256, hashOf(gzip)), { status: 200 });
      }
      expect(rawUrl).toEndWith(`/${currentAssetName()}.gz`);
      binaryFetches += 1;
      return new Response(gzip, {
        status: 200,
        headers: { "content-length": String(gzip.byteLength) },
      });
    }) as typeof fetch;

    const [first, second] = await Promise.all([downloadBinary("v1.2.3"), downloadBinary("1.2.3")]);

    const expectedPath = join(tmpDir, "aft", "bin", "v1.2.3", getBinaryName());
    expect(first).toBe(expectedPath);
    expect(second).toBe(expectedPath);
    expect(binaryFetches).toBe(1);
    expect(existsSync(expectedPath)).toBe(true);
    expect(readFileSync(expectedPath)).toEqual(payload);
    expect(statSync(expectedPath).mode & 0o777).toBe(0o755);
    expect(existsSync(join(cacheDir, "v1.2.3", ".last-used"))).toBe(true);
    expect(readdirSync(cacheDir).sort()).toEqual(["v1.10.0", "v1.2.3", "v1.4.0", "v2.0.0"]);
    expect(
      readdirSync(join(tmpDir, "aft", "bin", "v1.2.3")).filter((name) => name.includes(".tmp")),
    ).toEqual([]);
    // The checksum-verified download records its identity once in place, so
    // later lookups trust it with a stat instead of running it.
    expect(isTrustedCachedBinary(expectedPath, "1.2.3")).toBe(true);
    expect(readBinaryIdentity(expectedPath)?.sha256).toBe(sha256);
  });

  test("a cached download with a matching sidecar is reused without probing its version", async () => {
    const { ensureBinary, getBinaryName } = await import(
      `../downloader.js?sidecar-reuse-${Date.now()}`
    );
    const payload = Buffer.from("release bytes 1.2.6");
    const gzip = gzipSync(payload);
    let binaryFetches = 0;
    globalThis.fetch = (async (url: string | URL | Request) => {
      if (String(url).endsWith("checksums.sha256")) {
        return new Response(checksumsForCurrentTarget(hashOf(payload), hashOf(gzip)), {
          status: 200,
        });
      }
      binaryFetches += 1;
      return new Response(gzip, { status: 200 });
    }) as typeof fetch;
    const probes: string[] = [];
    __setOffThreadVersionProbeForTests(async (path) => {
      probes.push(path);
      return null;
    });
    try {
      const expectedPath = join(tmpDir, "aft", "bin", "v1.2.6", cacheArch(), getBinaryName());
      await expect(ensureBinary("v1.2.6")).resolves.toBe(expectedPath);
      await expect(ensureBinary("1.2.6")).resolves.toBe(expectedPath);
      expect(binaryFetches).toBe(cacheArch() ? 2 : 1);
      expect(probes).toEqual([]);
    } finally {
      __setOffThreadVersionProbeForTests(null);
    }
  });

  test("downloader rejects a cache file replaced during its version probe", async () => {
    const { downloadBinary, getBinaryName } = await import("../downloader.js");
    const dir = join(tmpDir, "aft", "bin", "v1.2.7");
    const cached = join(dir, getBinaryName());
    mkdirSync(dir, { recursive: true });
    writeFileSync(cached, "first binary");
    let probes = 0;
    __setOffThreadVersionProbeForTests(async (path) => {
      expect(path).toBe(cached);
      if (++probes !== 1) return "0.1.0";
      writeFileSync(path, "replacement binary");
      return "1.2.7";
    });
    globalThis.fetch = (async () => new Response(null, { status: 404 })) as typeof fetch;
    try {
      const resolved = await downloadBinary("1.2.7");
      await __waitForIdentityWritesForTests();
      expect({ resolved, trusted: isTrustedCachedBinary(cached, "1.2.7") }).toEqual({
        resolved: null,
        trusted: false,
      });
    } finally {
      __setOffThreadVersionProbeForTests(null);
    }
  });

  for (const refuse of [true, false]) {
    test(`Windows cache download ${refuse ? "keeps the original when replace is refused" : "only publishes verified bytes by rename"}`, async () => {
      const descriptor = Object.getOwnPropertyDescriptor(process, "platform")!;
      Object.defineProperty(process, "platform", { ...descriptor, value: "win32" });
      const archDir = join(tmpDir, "aft", "bin", "v1.2.9", cacheArch());
      const cached = join(archDir, "aft.exe");
      const original = "old binary";
      const payload = "verified replacement binary";
      const gzip = gzipSync(payload);
      mkdirSync(archDir, { recursive: true });
      writeFileSync(cached, original);
      writeBinaryIdentitySidecar(
        cached,
        "0.1.0",
        createHash("sha256").update(original).digest("hex"),
      );
      globalThis.fetch = (async (url: string | URL | Request) =>
        new Response(
          String(url).endsWith("checksums.sha256")
            ? checksumsForCurrentTarget(hashOf(payload), hashOf(gzip))
            : gzip,
        )) as typeof fetch;
      const rename = fs.renameSync;
      const atPublish: string[][] = [];
      const replacement = spyOn(fs, "renameSync").mockImplementation((from, to) => {
        if (to !== archDir || String(from).endsWith(".old")) return rename(from, to);
        expect(existsSync(archDir)).toBe(false);
        atPublish.push([
          readFileSync(join(String(from), "aft.exe"), "utf8"),
          readFileSync(join(String(from), MXC_LAUNCHER_NAME), "utf8"),
        ]);
        if (refuse) throw new Error("EPERM: sharing violation");
        rename(from, to);
      });
      try {
        const { downloadBinary } = await import("../downloader.js");
        let result: string | null = null;
        const errors = await captureBridgeErrors(async () => {
          result = await downloadBinary("1.2.9");
        });
        expect(atPublish).toEqual([[payload, payload]]);
        expect(result).toBe(refuse ? null : cached);
        expect(readFileSync(cached, "utf8")).toBe(refuse ? original : payload);
        expect(isTrustedCachedBinary(cached, refuse ? "0.1.0" : "1.2.9")).toBe(true);
        expect(existsSync(join(archDir, MXC_LAUNCHER_NAME))).toBe(!refuse);
        if (refuse) expect(errors.join("\n")).toContain("sharing violation");
      } finally {
        replacement.mockRestore();
        Object.defineProperty(process, "platform", descriptor);
      }
    });
  }

  for (const header of ["oversized", "omitted", "underreported"] as const) {
    test(`checksum manifest is bounded when Content-Length is ${header}`, async () => {
      const { downloadBinary } = await import("../downloader.js");
      const body = "verified fixture binary";
      const sha256 = createHash("sha256").update(body).digest("hex");
      const chunks = [
        new Uint8Array(64 * 1024).fill(10),
        new TextEncoder().encode(`${sha256}  ${currentAssetName()}\n`),
      ];
      let reads = 0;
      let cancelled = false;
      const manifest = new Response(
        new ReadableStream<Uint8Array>(
          {
            pull(controller) {
              const chunk = chunks[reads++];
              if (chunk) controller.enqueue(chunk);
              else controller.close();
            },
            cancel() {
              cancelled = true;
            },
          },
          { highWaterMark: 0 },
        ),
        {
          headers:
            header === "omitted"
              ? {}
              : { "content-length": header === "oversized" ? "65537" : "42" },
        },
      );
      globalThis.fetch = (async (url: string | URL | Request) =>
        String(url).endsWith("checksums.sha256") ? manifest : new Response(body)) as typeof fetch;
      await expect(downloadBinary("1.3.0")).resolves.toBeNull();
      expect(reads).toBe(header === "oversized" ? 0 : 2);
      expect(cancelled).toBe(true);
    });
  }

  test("sweeps stale partial download artifacts after acquiring the lock", async () => {
    const { downloadBinary, getBinaryName } = await import(
      `../downloader.js?stale-temp-sweep-${Date.now()}`
    );
    const payload = Buffer.from("partial artifact sweep");
    const gzip = gzipSync(payload);
    const versionedDir = join(tmpDir, "aft", "bin", "v1.2.4");
    const staleTemp = join(versionedDir, `${getBinaryName()}.interrupted.tmp`);
    const freshTemp = join(versionedDir, `${getBinaryName()}.active.tmp`);
    mkdirSync(versionedDir, { recursive: true });
    writeFileSync(staleTemp, "interrupted");
    writeFileSync(freshTemp, "active");
    const staleTime = new Date(Date.now() - 11 * 60_000);
    utimesSync(staleTemp, staleTime, staleTime);

    globalThis.fetch = (async (url: string | URL | Request) => {
      if (String(url).endsWith("checksums.sha256")) {
        return new Response(checksumsForCurrentTarget(hashOf(payload), hashOf(gzip)), {
          status: 200,
        });
      }
      return new Response(gzip, { status: 200 });
    }) as typeof fetch;

    await expect(downloadBinary("v1.2.4")).resolves.toBe(
      join(versionedDir, cacheArch(), getBinaryName()),
    );
    expect(existsSync(staleTemp)).toBe(false);
    expect(existsSync(freshTemp)).toBe(true);
  });

  test("rejects a checksum-mismatched partial download before promotion", async () => {
    const { downloadBinary, getBinaryName } = await import(
      `../downloader.js?checksum-promotion-${Date.now()}`
    );
    const payload = Buffer.from("untrusted partial artifact");
    const gzip = gzipSync(payload);
    const mismatchedHash = hashOf("different bytes");
    const versionedDir = join(tmpDir, "aft", "bin", "v1.2.5");

    globalThis.fetch = (async (url: string | URL | Request) => {
      if (String(url).endsWith("checksums.sha256")) {
        return new Response(checksumsForCurrentTarget(mismatchedHash, hashOf(gzip)), {
          status: 200,
        });
      }
      return new Response(gzip, { status: 200 });
    }) as typeof fetch;

    await expect(downloadBinary("v1.2.5")).resolves.toBeNull();
    expect(existsSync(join(versionedDir, cacheArch(), getBinaryName()))).toBe(false);
    expect(readdirSync(versionedDir)).toEqual([]);
  });

  test("ensureBinary redownloads mismatched versioned cache entries", async () => {
    if (!shellFixtureAvailable()) return;

    const { ensureBinary, getBinaryName, readBinaryVersion } = await import(
      `../downloader.js?ensure-cache-validate-${Date.now()}`
    );
    const payload = Buffer.from("#!/bin/sh\necho aft 1.2.3\n");
    const gzip = gzipSync(payload);
    const versionedDir = join(tmpDir, "aft", "bin", "v1.2.3");
    const cachedPath = join(versionedDir, getBinaryName());
    let binaryFetches = 0;

    mkdirSync(versionedDir, { recursive: true });
    linkCachedExecutable(cachedPath, '#!/bin/sh\necho "aft 9.9.9"\n');
    expect(readBinaryVersion(cachedPath)).toBe("9.9.9");

    globalThis.fetch = (async (url: string | URL | Request) => {
      const rawUrl = String(url);
      if (rawUrl.endsWith("checksums.sha256")) {
        return new Response(checksumsForCurrentTarget(hashOf(payload), hashOf(gzip)), {
          status: 200,
        });
      }
      binaryFetches += 1;
      return new Response(gzip, {
        status: 200,
        headers: { "content-length": String(gzip.byteLength) },
      });
    }) as typeof fetch;

    await expect(ensureBinary("v1.2.3")).resolves.toBe(cachedPath);
    expect(binaryFetches).toBe(1);
    expect(readFileSync(cachedPath, "utf8")).toContain("1.2.3");
  });

  test("download lock release preserves a reclaimed lock owned by another process", async () => {
    const { __test__ } = await import(`../downloader.js?download-lock-${Date.now()}`);
    const lockDir = join(tmpDir, "lock-owner");
    const lockPath = join(lockDir, ".download.lock");
    mkdirSync(lockDir, { recursive: true });

    const release = await __test__.acquireDownloadLock(lockPath);
    writeFileSync(lockPath, "other-owner");
    release();

    expect(readFileSync(lockPath, "utf8")).toBe("other-owner");
  });

  test("reclaims a lock owned by a dead local PID immediately", async () => {
    const { __test__ } = await import(`../downloader.js?download-lock-dead-pid-${Date.now()}`);
    const lockDir = join(tmpDir, "dead-owner");
    const lockPath = join(lockDir, ".download.lock");
    const deadPid = 999_999_999;
    expect(() => process.kill(deadPid, 0)).toThrow();
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(lockPath, `${deadPid}:${Date.now()}:interrupted`);

    const release = await __test__.acquireDownloadLock(lockPath, {
      timeoutMs: 50,
      staleMs: 1_000,
      pollIntervalMs: 5,
    });

    expect(JSON.parse(readFileSync(lockPath, "utf8"))).toMatchObject({
      pid: process.pid,
      hostname: hostname(),
    });
    release();
    expect(existsSync(lockPath)).toBe(false);
  });

  test("respects a fresh lock held by a live local writer", async () => {
    const { __test__ } = await import(`../downloader.js?download-lock-live-pid-${Date.now()}`);
    const lockDir = join(tmpDir, "live-owner");
    const lockPath = join(lockDir, ".download.lock");
    mkdirSync(lockDir, { recursive: true });

    const release = await __test__.acquireDownloadLock(lockPath);
    await expect(
      __test__.acquireDownloadLock(lockPath, {
        timeoutMs: 30,
        staleMs: 1_000,
        pollIntervalMs: 5,
      }),
    ).rejects.toThrow("Timed out waiting for download lock");
    expect(existsSync(lockPath)).toBe(true);
    release();
  });

  test("reclaims an old lock whose live-looking PID belongs to another host", async () => {
    const { __test__ } = await import(`../downloader.js?download-lock-foreign-${Date.now()}`);
    const lockDir = join(tmpDir, "foreign-owner");
    const lockPath = join(lockDir, ".download.lock");
    mkdirSync(lockDir, { recursive: true });
    const foreignHostname = hostname() === "other-host" ? "other-host-2" : "other-host";
    writeFileSync(
      lockPath,
      JSON.stringify({ pid: process.pid, hostname: foreignHostname, createdAt: Date.now() }),
    );
    const staleTime = new Date(Date.now() - 1_000);
    utimesSync(lockPath, staleTime, staleTime);

    const release = await __test__.acquireDownloadLock(lockPath, {
      timeoutMs: 50,
      staleMs: 20,
      pollIntervalMs: 5,
    });

    expect(JSON.parse(readFileSync(lockPath, "utf8"))).toMatchObject({
      pid: process.pid,
      hostname: hostname(),
    });
    release();
    expect(existsSync(lockPath)).toBe(false);
  });

  for (const [tag, gzip, cap] of [
    ["v1.2.4", true, MAX_DOWNLOAD_BYTES],
    ["v0.77.2", false, MAX_BINARY_BYTES],
  ] as const) {
    test(`rejects oversized advertised ${gzip ? "gzip" : "raw"} downloads before reading`, async () => {
      const { downloadBinary } = await import("../downloader.js");
      const path = join(tmpDir, "aft", "bin", tag);
      const bytes = Buffer.from("small");
      let pulls = 0;
      let cancelled = false;
      const body = new ReadableStream<Uint8Array>(
        {
          pull(controller) {
            pulls++;
            controller.close();
          },
          cancel() {
            cancelled = true;
          },
        },
        { highWaterMark: 0 },
      );
      globalThis.fetch = (async (url) => {
        if (String(url).endsWith("checksums.sha256")) {
          return new Response(
            checksumsForCurrentTarget(hashOf(bytes), gzip ? hashOf(gzipSync(bytes)) : undefined),
          );
        }
        expect(String(url)).toEndWith(`/${currentAssetName()}${gzip ? ".gz" : ""}`);
        return new Response(body, { headers: { "content-length": String(cap + 1) } });
      }) as typeof fetch;
      const lines = await captureBridgeErrors(() =>
        expect(downloadBinary(tag)).resolves.toBeNull(),
      );
      expect(lines.join("\n")).toContain(`Content-Length ${cap + 1} exceeds max ${cap}`);
      expect(pulls).toBe(0);
      expect(cancelled).toBe(true);
      expect(readdirSync(path)).toEqual([]);
    });
  }

  for (const [version, rawAllowed] of [
    ["0.9.9", true],
    ["0.77.2", true],
    ["0.77.3", false],
    ["0.77.2-rc.1", false],
    ["0.77.10", false],
    ["rolling", false],
  ] as const) {
    test(`${version} ${rawAllowed ? "can use" : "cannot use"} a raw-only manifest`, async () => {
      const { downloadBinary, getBinaryName } = await import("../downloader.js");
      const payload = "raw release bytes";
      const fetched: string[] = [];
      globalThis.fetch = (async (url) => {
        const name = new URL(String(url)).pathname.split("/").at(-1)!;
        fetched.push(name);
        return name === "checksums.sha256"
          ? new Response(checksumsForCurrentTarget(hashOf(payload)))
          : new Response(payload);
      }) as typeof fetch;
      const dir = join(tmpDir, "aft", "bin", `v${version}`);
      if (rawAllowed) {
        const expected = join(dir, cacheArch(), getBinaryName());
        await expect(downloadBinary(version)).resolves.toBe(expected);
        expect(readFileSync(expected, "utf8")).toBe(payload);
        const launchers = cacheArch() ? [`aft-mxc-launch-${cacheArch()}.exe`] : [];
        expect(fetched).toEqual(["checksums.sha256", currentAssetName(), ...launchers]);
      } else {
        const lines = await captureBridgeErrors(() =>
          expect(downloadBinary(version)).resolves.toBeNull(),
        );
        expect(lines.join("\n")).toContain(`no entry for ${currentAssetName()}.gz in v${version}`);
        expect(fetched.sort()).toEqual([`${currentAssetName()}.gz`, "checksums.sha256"].sort());
        expect(readdirSync(dir)).toEqual([]);
      }
    });
  }

  test("an old release cannot use raw when another compressed asset is listed", async () => {
    const { downloadBinary } = await import("../downloader.js");
    const hash = hashOf("raw release bytes");
    const fetched: string[] = [];
    globalThis.fetch = (async (url) => {
      const name = new URL(String(url)).pathname.split("/").at(-1)!;
      fetched.push(name);
      return new Response(`${checksumsForCurrentTarget(hash)}${hash}  different-target.gz\n`);
    }) as typeof fetch;
    const lines = await captureBridgeErrors(() =>
      expect(downloadBinary("v0.77.2")).resolves.toBeNull(),
    );
    expect(lines.join("\n")).toContain(`no entry for ${currentAssetName()}.gz in v0.77.2`);
    expect(fetched).toEqual(["checksums.sha256"]);
  });

  for (const [failure, detail] of [
    ["unavailable", "HTTP 404"],
    ["corrupt", "Checksum mismatch"],
    ["HTTP content-encoded", "Unexpected Content-Encoding gzip"],
  ] as const) {
    test(`does not retry a ${failure} gzip asset as raw on an old tag`, async () => {
      const { downloadBinary } = await import("../downloader.js");
      const payload = "raw release bytes";
      const gzip = gzipSync(payload);
      const fetched: string[] = [];
      globalThis.fetch = (async (url, options) => {
        const name = new URL(String(url)).pathname.split("/").at(-1)!;
        fetched.push(name);
        if (name === "checksums.sha256") {
          return new Response(checksumsForCurrentTarget(hashOf(payload), hashOf(gzip)));
        }
        expect(new Headers(options?.headers).get("accept-encoding")).toBe("identity");
        if (failure === "unavailable") return new Response(null, { status: 404 });
        if (failure === "HTTP content-encoded") {
          return new Response(payload, { headers: { "content-encoding": "gzip" } });
        }
        return new Response(gzipSync("wrong binary"));
      }) as typeof fetch;
      const lines = await captureBridgeErrors(() =>
        expect(downloadBinary("v0.77.2")).resolves.toBeNull(),
      );
      expect(lines.join("\n")).toContain(detail);
      expect(fetched).toEqual(["checksums.sha256", `${currentAssetName()}.gz`]);
      expect(readdirSync(join(tmpDir, "aft", "bin", "v0.77.2"))).toEqual([]);
    });
  }

  test("interrupting the gzip stream clears its staging path and download lock", async () => {
    const { downloadBinary } = await import("../downloader.js");
    const gzip = gzipSync("release bytes");
    let active!: () => void;
    const started = new Promise<void>((resolve) => {
      active = resolve;
    });
    let cancelled = false;
    const body = new ReadableStream<Uint8Array>(
      {
        pull(controller) {
          controller.enqueue(gzip.subarray(0, 3));
          active();
          return new Promise<void>(() => {});
        },
        cancel() {
          cancelled = true;
        },
      },
      { highWaterMark: 0 },
    );
    globalThis.fetch = (async (url) =>
      String(url).endsWith("checksums.sha256")
        ? new Response(checksumsForCurrentTarget(hashOf("release bytes"), hashOf(gzip)))
        : new Response(body)) as typeof fetch;
    const hostHandler = () => {};
    process.on("SIGINT", hostHandler);
    const pending = downloadBinary("v1.2.4");
    try {
      await started;
      process.emit("SIGINT");
      await expect(pending).resolves.toBeNull();
      expect(cancelled).toBe(true);
      expect(readdirSync(join(tmpDir, "aft", "bin", "v1.2.4"))).toEqual([]);
    } finally {
      process.off("SIGINT", hostHandler);
    }
  });

  test("logs the inner cause of a fetch failure", async () => {
    const { downloadBinary } = await import(`../downloader.js?cause-${Date.now()}`);
    globalThis.fetch = (async () => {
      throw new TypeError("fetch failed", {
        cause: Object.assign(new Error("Connect Timeout Error"), {
          code: "UND_ERR_CONNECT_TIMEOUT",
        }),
      });
    }) as typeof fetch;

    const lines = await captureBridgeErrors(() => downloadBinary("v1.2.3"));
    expect(lines.join("\n")).toContain(
      "Failed to download AFT binary: fetch failed (UND_ERR_CONNECT_TIMEOUT: Connect Timeout Error)",
    );
  });

  test("keeps the HTTP status log line unchanged", async () => {
    const { downloadBinary } = await import(`../downloader.js?http-${Date.now()}`);
    const assetName = currentAssetName();
    globalThis.fetch = (async () =>
      new Response("bad", { status: 502, statusText: "Bad Gateway" })) as typeof fetch;

    const lines = await captureBridgeErrors(() => downloadBinary("v9.9.9"));
    expect(lines.join("\n")).toContain(
      `Failed to download AFT binary: HTTP 502: Bad Gateway (https://github.com/cortexkit/aft/releases/download/v9.9.9/${assetName}.gz)`,
    );
  });
});

describe("formatFetchError", () => {
  test("appends an inner cause code and message", () => {
    const error = new TypeError("fetch failed", {
      cause: Object.assign(new Error("Connect Timeout Error"), {
        code: "UND_ERR_CONNECT_TIMEOUT",
      }),
    });
    expect(formatFetchError(error)).toBe(
      "fetch failed (UND_ERR_CONNECT_TIMEOUT: Connect Timeout Error)",
    );
  });

  test("collects AggregateError causes", () => {
    const error = new AggregateError(
      [
        Object.assign(new Error("getaddrinfo ENOTFOUND github.com"), { code: "ENOTFOUND" }),
        Object.assign(new Error("Connect Timeout Error"), { code: "UND_ERR_CONNECT_TIMEOUT" }),
      ],
      "fetch failed",
    );
    const message = formatFetchError(error);
    expect(message).toContain("getaddrinfo ENOTFOUND github.com");
    expect(message).toContain("UND_ERR_CONNECT_TIMEOUT: Connect Timeout Error");
  });

  test("names a download timeout", () => {
    const error = new TypeError("fetch failed", {
      cause: Object.assign(new Error("Connect Timeout Error"), {
        code: "UND_ERR_CONNECT_TIMEOUT",
      }),
    });
    expect(formatFetchError(error, { timedOut: true, timeoutMs: 300_000 })).toBe(
      "timed out after 300s (UND_ERR_CONNECT_TIMEOUT: Connect Timeout Error)",
    );
  });
});
