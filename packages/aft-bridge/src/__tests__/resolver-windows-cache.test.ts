/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import {
  existsSync,
  promises as fsPromises,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { gzipSync } from "node:zlib";
import { readBinaryIdentity, writeBinaryIdentitySidecar } from "../binary-identity.js";
import {
  __setNpmPlatformPackageForTests,
  __waitForCacheCopiesForTests,
  findBinary,
  findBinarySync,
} from "../resolver.js";
import { acquireEnv } from "./test-utils/env-guard.js";

const version = "1.2.3";
const launcherName = "aft-mxc-launch.exe";
const sha256 = (bytes: string | Buffer) => createHash("sha256").update(bytes).digest("hex");
const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
const arch = Object.getOwnPropertyDescriptor(process, "arch")!;

let root: string;
let releaseEnv: () => void;
let npmBinary: string;
let npmLauncher: string;
let cachedBinary: string;
let cachedLauncher: string;
let flatBinary: string;

function writeTrustedFixture(path: string, bytes: string, fixtureVersion = version): void {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, bytes);
  writeBinaryIdentitySidecar(path, fixtureVersion, sha256(bytes));
}

beforeEach(async () => {
  root = mkdtempSync(join(tmpdir(), "aft-windows-cache-test-"));
  releaseEnv = await acquireEnv({
    AFT_BINARY_PATH: undefined,
    AFT_CACHE_DIR: join(root, "cache"),
    PATH: "",
    USERPROFILE: root,
  });
  Object.defineProperty(process, "platform", { ...platform, value: "win32" });
  Object.defineProperty(process, "arch", { ...arch, value: "arm64" });
  const npmDir = join(root, "npm", "bin");
  mkdirSync(npmDir, { recursive: true });
  npmBinary = join(npmDir, "aft.exe");
  npmLauncher = join(npmDir, launcherName);
  writeFileSync(npmBinary, "npm binary bytes");

  const versionDir = join(root, "cache", "bin", `v${version}`);
  const archDir = join(versionDir, "win32-arm64");
  cachedBinary = join(archDir, "aft.exe");
  cachedLauncher = join(archDir, launcherName);
  flatBinary = join(versionDir, "aft.exe");
  __setNpmPlatformPackageForTests(() => ({ binaryPath: npmBinary, version }));
});

afterEach(async () => {
  try {
    await __waitForCacheCopiesForTests();
  } finally {
    __setNpmPlatformPackageForTests(null);
    Object.defineProperty(process, "platform", platform);
    Object.defineProperty(process, "arch", arch);
    releaseEnv();
    rmSync(root, { recursive: true, force: true });
  }
});

test("Windows npm cache copies both executables before selecting its architecture-specific path", async () => {
  writeFileSync(npmLauncher, "npm launcher bytes");
  writeTrustedFixture(flatBinary, "legacy flat binary");
  expect(findBinarySync(version)).toBe(npmBinary);
  expect(existsSync(cachedBinary)).toBe(false);
  await expect(findBinary(version)).resolves.toBe(cachedBinary);

  for (const [source, cached] of [
    [npmBinary, cachedBinary],
    [npmLauncher, cachedLauncher],
  ] as const) {
    const bytes = readFileSync(source);
    expect(readFileSync(cached)).toEqual(bytes);
    expect(readBinaryIdentity(cached)).toMatchObject({
      version,
      sha256: createHash("sha256").update(bytes).digest("hex"),
    });
  }
  expect(findBinarySync(version)).toBe(cachedBinary);
  expect(readFileSync(flatBinary, "utf8")).toBe("legacy flat binary");
});

test("Windows npm cache repairs a missing or wrong-version cached launcher before reuse", async () => {
  writeFileSync(npmLauncher, "npm launcher bytes");
  writeTrustedFixture(cachedBinary, "old cached binary");

  expect(findBinarySync(version)).toBe(npmBinary);
  await expect(findBinary(version)).resolves.toBe(cachedBinary);

  writeTrustedFixture(cachedLauncher, "wrong launcher", "9.9.9");
  expect(findBinarySync(version)).toBe(npmBinary);
  await expect(findBinary(version)).resolves.toBe(cachedBinary);
  expect(readFileSync(cachedLauncher, "utf8")).toBe("npm launcher bytes");
  expect(readBinaryIdentity(cachedLauncher)?.version).toBe(version);
});

test("Windows npm package with no launcher resolves as-is instead of using an incomplete cache", async () => {
  writeTrustedFixture(cachedBinary, "incomplete cache binary");
  writeTrustedFixture(flatBinary, "legacy flat binary");

  expect(findBinarySync(version)).toBe(npmBinary);
  await expect(findBinary(version)).resolves.toBe(npmBinary);
  await __waitForCacheCopiesForTests();
  expect(readFileSync(cachedBinary, "utf8")).toBe("incomplete cache binary");
  expect(existsSync(cachedLauncher)).toBe(false);
});

test("Windows GitHub fallback verifies and caches the ARM64 binary and launcher together", async () => {
  __setNpmPlatformPackageForTests(() => null);
  writeTrustedFixture(flatBinary, "legacy flat binary");
  expect(findBinarySync(version)).toBeNull();
  const assets = new Map([
    ["aft-win32-arm64.exe", "GitHub ARM binary"],
    ["aft-mxc-launch-win32-arm64.exe", "GitHub ARM launcher"],
  ]);
  const compressed = new Map([...assets].map(([name, bytes]) => [`${name}.gz`, gzipSync(bytes)]));
  const checksums = [...assets]
    .map(
      ([name, bytes]) =>
        `${sha256(bytes)}  ${name}\n${sha256(compressed.get(`${name}.gz`)!)}  ${name}.gz\n`,
    )
    .join("");
  const fetched: string[] = [];
  const fetchMock = spyOn(globalThis, "fetch").mockImplementation(async (url) => {
    const name = String(url).split(`/releases/download/v${version}/`)[1];
    if (!name) return new Response(null, { status: 404 });
    fetched.push(name);
    const bytes = name === "checksums.sha256" ? checksums : compressed.get(name);
    return bytes ? new Response(bytes) : new Response(null, { status: 404 });
  });
  try {
    await expect(findBinary(version)).resolves.toBe(cachedBinary);
    expect(fetched.sort()).toEqual([...compressed.keys(), "checksums.sha256"].sort());
    expect(readFileSync(cachedBinary, "utf8")).toBe("GitHub ARM binary");
    expect(readFileSync(cachedLauncher, "utf8")).toBe("GitHub ARM launcher");
    for (const path of [cachedBinary, cachedLauncher]) {
      expect(readBinaryIdentity(path)).toMatchObject({
        version,
        sha256: createHash("sha256").update(readFileSync(path)).digest("hex"),
      });
    }
    expect(findBinarySync(version)).toBe(cachedBinary);
  } finally {
    fetchMock.mockRestore();
  }
});

for (const failure of [
  "absent asset",
  "missing checksum",
  "missing gzip checksum",
  "wrong checksum",
]) {
  test(`Windows GitHub fallback does not publish an executable pair with a ${failure}`, async () => {
    __setNpmPlatformPackageForTests(() => null);
    const binary = "release ARM binary";
    const binaryGzip = gzipSync(binary);
    const launcherGzip = gzipSync("wrong launcher");
    const checksums =
      `${sha256(binary)}  aft-win32-arm64.exe\n` +
      `${sha256(binaryGzip)}  aft-win32-arm64.exe.gz\n` +
      (failure === "missing checksum"
        ? ""
        : `${sha256("expected launcher")}  aft-mxc-launch-win32-arm64.exe\n`) +
      (failure === "missing gzip checksum"
        ? ""
        : `${sha256(launcherGzip)}  aft-mxc-launch-win32-arm64.exe.gz\n`);
    const fetchMock = spyOn(globalThis, "fetch").mockImplementation(async (url) => {
      if (String(url).endsWith("/checksums.sha256")) return new Response(checksums);
      if (String(url).endsWith("/aft-win32-arm64.exe.gz")) return new Response(binaryGzip);
      if (
        String(url).endsWith("/aft-mxc-launch-win32-arm64.exe.gz") &&
        failure !== "absent asset"
      ) {
        return new Response(launcherGzip);
      }
      return new Response(null, { status: 404 });
    });
    try {
      await expect(findBinary(version)).rejects.toThrow("Could not find the `aft` binary");
      expect(findBinarySync(version)).toBeNull();
      expect(readdirSync(dirname(flatBinary))).toEqual([]);
    } finally {
      fetchMock.mockRestore();
    }
  });
}

test("Windows cache pruning retains a recently used MXC pair but removes an unused older pair", async () => {
  const cacheDir = join(root, "cache", "bin");
  const old = new Date(Date.now() - 31 * 24 * 60 * 60 * 1000);
  writeTrustedFixture(cachedBinary, "old ARM binary");
  writeTrustedFixture(cachedLauncher, "old ARM launcher");
  const stamp = join(dirname(flatBinary), ".last-used");
  writeFileSync(stamp, "");
  utimesSync(stamp, old, old);
  await expect(findBinary(version)).resolves.toBe(cachedBinary);

  const unusedVersion = join(cacheDir, "v1.0.0");
  const unusedBinary = join(unusedVersion, "win32-x64", "aft.exe");
  writeTrustedFixture(unusedBinary, "unused x64 binary", "1.0.0");
  writeTrustedFixture(join(dirname(unusedBinary), launcherName), "unused x64 launcher", "1.0.0");
  utimesSync(unusedBinary, old, old);
  for (const newer of ["2.0.0", "3.0.0", "4.0.0"]) {
    const archDir = join(cacheDir, `v${newer}`, "win32-arm64");
    writeTrustedFixture(join(archDir, "aft.exe"), `binary ${newer}`, newer);
    writeTrustedFixture(join(archDir, launcherName), `launcher ${newer}`, newer);
  }

  await findBinary("4.0.0");
  expect(readFileSync(cachedBinary, "utf8")).toBe("old ARM binary");
  expect(readFileSync(cachedLauncher, "utf8")).toBe("old ARM launcher");
  expect(existsSync(unusedVersion)).toBe(false);
});

test("Windows npm cache copy never unlinks the public executable before rename", async () => {
  writeFileSync(npmLauncher, "npm launcher bytes");
  mkdirSync(dirname(cachedBinary), { recursive: true });
  writeFileSync(cachedBinary, "previous bytes");
  const originalRename = fsPromises.rename;
  const rename = spyOn(fsPromises, "rename").mockImplementation(async (from, to) => {
    if (to === cachedBinary) throw new Error("EPERM: sharing violation");
    await originalRename(from, to);
  });
  try {
    await expect(findBinary(version)).resolves.toBe(npmBinary);
    expect(rename).toHaveBeenCalledTimes(2);
    expect(readFileSync(cachedBinary, "utf8")).toBe("previous bytes");
    expect(readBinaryIdentity(cachedLauncher)).toBeNull();
  } finally {
    rename.mockRestore();
  }
});
