/**
 * Auto-download the AFT binary from GitHub releases.
 *
 * Resolution order (in resolver.ts):
 *   1. Cached binary in ~/.cache/aft/bin/
 *   2. npm platform package (@cortexkit/aft-darwin-arm64, etc.)
 *   3. PATH lookup (which aft)
 *   4. ~/.cargo/bin/aft
 *   5. Auto-download from GitHub releases (this module)
 *
 * Cache dir respects XDG_CACHE_HOME on Linux/macOS and LOCALAPPDATA on Windows.
 */

import {
  chmodSync,
  existsSync,
  mkdtempSync,
  readdirSync,
  renameSync,
  rmSync,
  statSync,
  unlinkSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { error, log, warn } from "./active-logger.js";
import { maintainBinaryCache, touchBinaryCacheEntry } from "./binary-cache.js";
import {
  binaryStampKey,
  isTrustedCachedBinary,
  recordBinaryIdentity,
  writeBinaryIdentitySidecar,
} from "./binary-identity.js";
import { getAftBinaryCacheDir } from "./cache-paths.js";
import { spawnSync } from "./child-process.js";
import { MAX_BINARY_BYTES, MAX_DOWNLOAD_BYTES, writeVerifiedAsset } from "./download-asset.js";
import {
  acquireDownloadLock,
  DOWNLOAD_LOCK_NAME,
  DOWNLOAD_LOCK_STALE_MS,
} from "./download-lock.js";
import { formatFetchError } from "./fetch-error.js";
import { outboundFetch } from "./outbound-fetch.js";
import { MXC_LAUNCHER_NAME, PLATFORM_ARCH_MAP, PLATFORM_ASSET_MAP } from "./platform.js";
import { compareSemver, parseSemver } from "./semver.js";
import { parseAftVersionOutput, probeBinaryVersionWithStamp } from "./version-probe.js";

const REPO = "cortexkit/aft";
const DOWNLOAD_TIMEOUT_MS = 300_000;
const LATEST_TAG_TIMEOUT_MS = 30_000;
const MAX_CHECKSUM_BYTES = 64 * 1024;
const LAST_RAW_RELEASE = "0.77.2";

/**
 * Read the version string from an `aft` binary by invoking it with
 * `--version`. Returns the bare version (e.g. `"0.22.1"`) without the
 * leading `v` or the `aft` prefix, or `null` if the invocation fails.
 *
 * BLOCKING: the calling thread waits in `posix_spawn` until the child is
 * loaded, which for a cold binary under memory pressure has taken close to a
 * minute. Only command-line tools may call this. Plugin hosts must use the
 * identity sidecar (`isTrustedCachedBinary`) or `readBinaryVersionOffThread`.
 */
export function readBinaryVersion(binaryPath: string): string | null {
  try {
    const result = spawnSync(binaryPath, ["--version"], {
      encoding: "utf-8",
      stdio: ["pipe", "pipe", "pipe"],
      // macOS assesses an executable once per inode, and a just-downloaded
      // binary is always a new one. That first exec has been measured at
      // seconds — far worse under memory pressure — so a five-second cap
      // would report a perfectly good binary as unreadable and trigger a
      // needless re-download.
      timeout: 60_000,
    });
    return parseAftVersionOutput(result.stdout ?? "", result.stderr ?? "");
  } catch {
    return null;
  }
}

function expectedVersionFromTag(tag: string): string {
  return tag.startsWith("v") ? tag.slice(1) : tag;
}

/**
 * Decide whether the cached binary at `binaryPath` is the release `tag`
 * without executing it on the calling thread. A matching identity sidecar is
 * enough. An entry without one (written before sidecars existed) or whose
 * sidecar no longer matches the file is asked for its version on a worker
 * thread; when that confirms the version, a fresh sidecar is recorded in the
 * background so later lookups are stat-only.
 */
async function isExpectedCachedBinary(binaryPath: string, tag: string): Promise<boolean> {
  const expected = expectedVersionFromTag(tag);
  if (process.platform === "win32") {
    return (
      isTrustedCachedBinary(binaryPath, expected) &&
      isTrustedCachedBinary(join(dirname(binaryPath), MXC_LAUNCHER_NAME), expected)
    );
  }
  if (isTrustedCachedBinary(binaryPath, expected)) return true;
  const probe = await probeBinaryVersionWithStamp(binaryPath);
  if (probe?.version === expected && binaryStampKey(binaryPath) === probe.stampKey) {
    void recordBinaryIdentity(binaryPath, expected, probe.stampKey);
    return true;
  }
  warn(
    `Cached binary at ${binaryPath} reports ${probe?.version ?? "no version"}, expected ${expected}; refreshing cache entry`,
  );
  return false;
}

/** Keep getCacheDir as an alias for getAftBinaryCacheDir so existing callers using the older name continue to work. */
export { getAftBinaryCacheDir as getCacheDir } from "./cache-paths.js";

// getBinaryName and getCachedBinaryPath are adapted from oh-my-opencode's ast-grep
// downloader (MIT, THIRD-PARTY-NOTICES.txt).
/** Binary name for the current platform. */
export function getBinaryName(): string {
  return process.platform === "win32" ? "aft.exe" : "aft";
}

/** Return the cached binary path if it exists, otherwise null.
 *  Checks the version-specific cache directory only.
 *  The legacy flat cache (~/.cache/aft/bin/aft) is intentionally NOT checked
 *  because it can be overwritten by other instances, corrupting running processes. */
export function getCachedBinaryPath(version?: string): string | null {
  if (!version) return null;
  const arch = process.platform === "win32" ? PLATFORM_ARCH_MAP.win32?.[process.arch] : "";
  if (arch === undefined) return null;
  const binaryPath = join(getAftBinaryCacheDir(), version, arch, getBinaryName());
  return existsSync(binaryPath) ? binaryPath : null;
}

/**
 * Download the AFT binary for the current platform from GitHub releases.
 *
 * @param version - Git tag to download from. Accepts either `"v0.1.0"` or
 *   `"0.1.0"`; the `v` prefix is normalized internally. If omitted, fetches
 *   the latest release tag via the GitHub API.
 * @returns Absolute path to the downloaded binary, or null on failure.
 */
export async function downloadBinary(version?: string): Promise<string | null> {
  const cacheDir = getAftBinaryCacheDir();
  const binaryPath = await downloadBinaryIntoCache(cacheDir, version);
  if (binaryPath) await maintainBinaryCache(cacheDir, binaryPath);
  return binaryPath;
}

async function downloadBinaryIntoCache(cacheDir: string, version?: string): Promise<string | null> {
  const archMap = PLATFORM_ARCH_MAP[process.platform] ?? {};
  const platformKey = archMap[process.arch];
  const assetName = platformKey ? PLATFORM_ASSET_MAP[platformKey] : undefined;

  if (!platformKey || !assetName) {
    error(`Unsupported platform: ${process.platform}-${process.arch}`);
    return null;
  }

  // Resolve version if not provided
  const rawTag = version ?? (await fetchLatestTag());
  if (!rawTag) {
    error("Could not determine latest release version.");
    return null;
  }
  // Normalize tag to always have the `v` prefix. GitHub release URLs and the
  // versioned cache directory both expect `v`-prefixed tags. Without this,
  // callers passing the bare version (e.g. `"0.25.1"`) construct broken
  // URLs (404) and split the cache layout.
  const tag = rawTag.startsWith("v") ? rawTag : `v${rawTag}`;

  // Windows uses the same architecture-scoped directory as the npm resolver.
  const launcherAsset = process.platform === "win32" ? `aft-mxc-launch-${platformKey}.exe` : null;
  const versionedCacheDir = join(cacheDir, tag);
  const binaryDir = launcherAsset ? join(versionedCacheDir, platformKey) : versionedCacheDir;
  const binaryName = getBinaryName();
  const binaryPath = join(binaryDir, binaryName);

  // Already cached for this version. Probe the binary itself before trusting
  // the cache directory name; stale hot-swap entries can otherwise shadow a
  // freshly requested compatible version forever.
  if (existsSync(binaryPath) && (await isExpectedCachedBinary(binaryPath, tag))) {
    return binaryPath;
  }

  const releaseUrl = `https://github.com/${REPO}/releases/download/${tag}`;
  const checksumUrl = `${releaseUrl}/checksums.sha256`;
  const rawAllowed = isHistoricalStableRelease(tag);

  log(`Downloading AFT binary (${tag}) for ${platformKey}...`);

  const lockPath = join(versionedCacheDir, DOWNLOAD_LOCK_NAME);
  let releaseLock: (() => void) | null = null;
  let binaryController: AbortController | null = null;
  let checksumController: AbortController | null = null;
  let binaryTimeout: ReturnType<typeof setTimeout> | null = null;
  let checksumTimeout: ReturnType<typeof setTimeout> | null = null;
  let timedOut = false;
  let stagingDir: string | null = null;
  let tmpPath = `${binaryPath}.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2)}.tmp`;
  const cleanUpPartialDownload = () => {
    try {
      if (stagingDir) rmSync(stagingDir, { recursive: true, force: true });
      else if (existsSync(tmpPath)) unlinkSync(tmpPath);
    } catch {
      // Signal and exit handlers cannot wait for an in-flight stream to close.
      // A later lock holder sweeps any temp file this synchronous cleanup misses.
    }
  };
  let interrupted = false;
  const cleanUpInterruptedDownload = () => {
    if (interrupted) return;
    interrupted = true;
    binaryController?.abort();
    checksumController?.abort();
    cleanUpPartialDownload();
    releaseLock?.();
    releaseLock = null;
  };
  const handleSigint = () => {
    cleanUpInterruptedDownload();
    process.off("SIGINT", handleSigint);
    // The host's remaining listeners already received this signal. Only
    // restore the default exit policy when no host listener owns SIGINT.
    if (process.listenerCount("SIGINT") === 0) process.kill(process.pid, "SIGINT");
  };
  const handleExit = () => cleanUpInterruptedDownload();

  // SIGINT bypasses async catch/finally cleanup. Keep these handlers scoped to
  // the active download so an interrupted first launch releases its lock.
  process.once("SIGINT", handleSigint);
  process.once("exit", handleExit);

  try {
    releaseLock = await acquireDownloadLock(lockPath, { createDirectory: true });
    if (interrupted) return null;
    sweepStaleDownloadTemps(versionedCacheDir, binaryName, launcherAsset ? platformKey : null);

    // Another process may have completed the same version while we waited.
    // Re-probe here too because a stale owner might have left a mismatched
    // binary in the versioned directory before this process acquired the lock.
    if (existsSync(binaryPath) && (await isExpectedCachedBinary(binaryPath, tag))) {
      await touchBinaryCacheEntry(versionedCacheDir);
      return binaryPath;
    }

    binaryController = new AbortController();
    checksumController = new AbortController();
    const activeBinaryController = binaryController;
    const activeChecksumController = checksumController;
    const signal = activeBinaryController.signal;
    binaryTimeout = setTimeout(() => {
      timedOut = true;
      activeBinaryController.abort();
    }, DOWNLOAD_TIMEOUT_MS);
    checksumTimeout = setTimeout(() => {
      timedOut = true;
      activeChecksumController.abort();
    }, DOWNLOAD_TIMEOUT_MS);
    // Only historical tags can need the manifest before choosing an asset URL.
    const [gzipBody, checksumResponse] = await Promise.all([
      rawAllowed ? null : fetchReleaseAsset(releaseUrl, assetName, true, signal),
      outboundFetch(checksumUrl, { signal: activeChecksumController.signal }),
    ]);

    // Verify checksum - MANDATORY for security
    if (!checksumResponse.ok) {
      warn(
        `Checksum verification failed: no checksums.sha256 found for ${tag}. ` +
          "Binary download aborted for security reasons.",
      );
      return null;
    }

    const checksumText = await readChecksumManifest(checksumResponse);
    clearTimeout(checksumTimeout);
    checksumTimeout = null;
    const expectedHash = parseChecksumForAsset(checksumText, assetName);
    if (!expectedHash) {
      warn(
        `Checksum verification failed: checksums.sha256 found but no entry for ${assetName}. ` +
          "Binary download aborted for security reasons.",
      );
      return null;
    }

    const launcherHash = launcherAsset ? parseChecksumForAsset(checksumText, launcherAsset) : null;
    if (launcherAsset && !launcherHash) {
      throw new Error(`Checksum verification failed: no entry for ${launcherAsset} in ${tag}`);
    }

    // An old tag with any compressed entry is not a raw-only release, even if
    // a compressed entry for the current platform is missing or malformed.
    const gzipRequired = !rawAllowed || /^[ \t]*\S+[ \t]+\S+\.gz[ \t\r]*$/m.test(checksumText);
    const binaryGzipHash = releaseGzipHash(checksumText, assetName, gzipRequired, tag);
    const launcherGzipHash = launcherAsset
      ? releaseGzipHash(checksumText, launcherAsset, gzipRequired, tag)
      : undefined;
    const binaryBody =
      gzipBody ?? (await fetchReleaseAsset(releaseUrl, assetName, gzipRequired, signal));

    if (launcherAsset && launcherHash) {
      stagingDir = mkdtempSync(join(versionedCacheDir, `.download-${platformKey}-`));
      tmpPath = join(stagingDir, binaryName);
      const tmpLauncher = join(stagingDir, MXC_LAUNCHER_NAME);
      await writeVerifiedAsset(
        binaryBody,
        assetName,
        tmpPath,
        expectedHash,
        signal,
        binaryGzipHash,
      );
      const launcherBody = await fetchReleaseAsset(releaseUrl, launcherAsset, gzipRequired, signal);
      await writeVerifiedAsset(
        launcherBody,
        launcherAsset,
        tmpLauncher,
        launcherHash,
        signal,
        launcherGzipHash,
      );
      // Publish both executables and their identity sidecars in the same
      // directory rename so readers never see a partial pair.
      writeBinaryIdentitySidecar(tmpPath, tag, expectedHash);
      writeBinaryIdentitySidecar(tmpLauncher, tag, launcherHash);
      signal.throwIfAborted();
      publishWindowsBundle(stagingDir, binaryDir);
    } else {
      await writeVerifiedAsset(
        binaryBody,
        assetName,
        tmpPath,
        expectedHash,
        signal,
        binaryGzipHash,
      );
      signal.throwIfAborted();
      chmodSync(tmpPath, 0o755);
      renameSync(tmpPath, binaryPath);
      try {
        writeBinaryIdentitySidecar(binaryPath, tag, expectedHash);
      } catch (err) {
        warn(
          `Could not record identity for ${binaryPath}: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
    }
    clearTimeout(binaryTimeout);
    binaryTimeout = null;

    log(`Checksum verified (SHA-256: ${expectedHash.slice(0, 16)}...)`);
    await touchBinaryCacheEntry(versionedCacheDir);
    log(`AFT binary ready at ${binaryPath}`);
    return binaryPath;
  } catch (err) {
    const msg = formatFetchError(err, { timedOut, timeoutMs: DOWNLOAD_TIMEOUT_MS });
    error(`Failed to download AFT binary: ${msg}`);

    cleanUpPartialDownload();
    return null;
  } finally {
    process.off("SIGINT", handleSigint);
    process.off("exit", handleExit);
    if (binaryTimeout) {
      binaryController?.abort();
      clearTimeout(binaryTimeout);
    }
    if (checksumTimeout) {
      checksumController?.abort();
      clearTimeout(checksumTimeout);
    }
    releaseLock?.();
  }
}

function isHistoricalStableRelease(tag: string): boolean {
  const version = expectedVersionFromTag(tag);
  const parsed = parseSemver(version);
  return parsed?.core.join(".") === version && compareSemver(version, LAST_RAW_RELEASE) <= 0;
}

async function fetchReleaseAsset(
  releaseUrl: string,
  name: string,
  gzip: boolean,
  signal: AbortSignal,
): Promise<ReadableStream<Uint8Array>> {
  const url = `${releaseUrl}/${name}${gzip ? ".gz" : ""}`;
  const response = await outboundFetch(url, {
    signal,
    headers: gzip ? { "Accept-Encoding": "identity" } : undefined,
  });
  try {
    if (!response.ok) throw new Error(`HTTP ${response.status}: ${response.statusText} (${url})`);
    if (!response.body) throw new Error(`Download response for ${url} had no body`);
    // The .gz file itself must be the body. Fetch decodes HTTP content encodings
    // before handing us the stream, so encoded responses cannot be trusted as-is.
    const encoding = response.headers.get("content-encoding")?.trim().toLowerCase();
    if (gzip && encoding && encoding !== "identity") {
      throw new Error(`Unexpected Content-Encoding ${encoding} for ${url}`);
    }
    const limit = gzip ? MAX_DOWNLOAD_BYTES : MAX_BINARY_BYTES;
    const advertised = Number.parseInt(response.headers.get("content-length") ?? "", 10);
    if (advertised > limit) {
      throw new Error(`Content-Length ${advertised} exceeds max ${limit}`);
    }
    return response.body;
  } catch (err) {
    void response.body?.cancel().catch(() => undefined);
    throw err;
  }
}

function releaseGzipHash(
  manifest: string,
  name: string,
  required: boolean,
  tag: string,
): string | undefined {
  if (!required) return undefined;
  const hash = parseChecksumForAsset(manifest, `${name}.gz`);
  if (!hash) throw new Error(`Checksum verification failed: no entry for ${name}.gz in ${tag}`);
  return hash;
}

function publishWindowsBundle(stagingDir: string, binaryDir: string): void {
  // The download lock excludes other writers. An existing directory is
  // already unusable; set it aside without deleting it in case the rename fails.
  const previous = existsSync(binaryDir) ? `${stagingDir}.old` : null;
  if (previous) renameSync(binaryDir, previous);
  try {
    renameSync(stagingDir, binaryDir);
  } catch (err) {
    if (previous) renameSync(previous, binaryDir);
    throw err;
  }
  if (previous) {
    try {
      rmSync(previous, { recursive: true, force: true });
    } catch {
      // A stale directory is swept by a later lock holder.
    }
  }
}

/** Limit decoded body bytes, even if a compressed or chunked response has a smaller header. */
async function readChecksumManifest(response: Response): Promise<string> {
  const advertised = Number.parseInt(response.headers.get("content-length") ?? "", 10);
  if (advertised > MAX_CHECKSUM_BYTES) {
    void response.body?.cancel().catch(() => undefined);
    throw new Error(`Content-Length ${advertised} exceeds max ${MAX_CHECKSUM_BYTES}`);
  }
  if (!response.body) return "";

  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let bytes = 0;
  let text = "";
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) return text + decoder.decode();
      bytes += value.byteLength;
      if (bytes > MAX_CHECKSUM_BYTES) {
        void reader.cancel().catch(() => undefined);
        throw new Error(
          `download exceeded ${MAX_CHECKSUM_BYTES} bytes after streaming (server lied about size or sent unbounded body)`,
        );
      }
      text += decoder.decode(value, { stream: true });
    }
  } finally {
    reader.releaseLock();
  }
}

/** In-process single-flight for plugin startup and first-tool-call resolution. */
const ensureBinaryInFlight = new Map<string, Promise<string | null>>();

function ensureBinaryKey(version?: string): string {
  if (!version) return "latest";
  return version.startsWith("v") ? version : `v${version}`;
}

/**
 * Ensure the AFT binary is available: check cache, then download if needed.
 * This is the main entry point called by the resolver and by plugin startup
 * warmups. Sharing the promise keeps those two paths on one download while the
 * filesystem lock still coordinates separate host processes.
 *
 * @param version - Git tag (e.g. `"v0.25.1"` or `"0.25.1"` — both accepted).
 *   Normalized to a `v`-prefixed tag internally so the on-disk cache layout
 *   stays consistent regardless of caller convention.
 */
export async function ensureBinary(version?: string): Promise<string | null> {
  const key = ensureBinaryKey(version);
  const existing = ensureBinaryInFlight.get(key);
  if (existing) return existing;

  const task = (async () => {
    if (version) {
      // Normalize tag for cache lookup so a caller passing the bare version
      // (e.g. "0.25.1") finds the same cache entry that `downloadBinary`
      // and `findBinarySync` write to.
      const tag = ensureBinaryKey(version);

      // When a specific version is requested, ONLY check the versioned cache.
      // Do NOT fall back to legacy flat cache — it may contain a different version,
      // causing an infinite spawn-check-replace loop.
      const versionCached = getCachedBinaryPath(tag);
      if (versionCached && (await isExpectedCachedBinary(versionCached, tag))) {
        log(`Found cached binary for ${tag}: ${versionCached}`);
        await maintainBinaryCache(getAftBinaryCacheDir(), versionCached);
        return versionCached;
      }
      log(`No cached binary for ${tag}, downloading...`);
      return downloadBinary(tag);
    }
    // No version requested — download latest.
    log("No cached binary found, downloading latest...");
    return downloadBinary();
  })();
  ensureBinaryInFlight.set(key, task);
  try {
    return await task;
  } finally {
    if (ensureBinaryInFlight.get(key) === task) ensureBinaryInFlight.delete(key);
  }
}

function sweepStaleDownloadTemps(
  versionedCacheDir: string,
  binaryName: string,
  windowsPlatform: string | null,
): void {
  const tempPrefix = `${binaryName}.`;
  try {
    for (const entry of readdirSync(versionedCacheDir, { withFileTypes: true })) {
      const partialFile =
        entry.isFile() && entry.name.startsWith(tempPrefix) && entry.name.endsWith(".tmp");
      const partialBundle =
        windowsPlatform &&
        entry.isDirectory() &&
        entry.name.startsWith(`.download-${windowsPlatform}-`);
      if (!partialFile && !partialBundle) continue;
      const tempPath = join(versionedCacheDir, entry.name);
      const ageMs = Date.now() - statSync(tempPath).mtimeMs;
      // Treat large future ages as stale too; a backward clock adjustment
      // should not make an interrupted artifact permanent.
      if (Math.abs(ageMs) > DOWNLOAD_LOCK_STALE_MS) {
        if (partialBundle) rmSync(tempPath, { recursive: true, force: true });
        else unlinkSync(tempPath);
      }
    }
  } catch {
    // Temp cleanup is best-effort. A failed sweep must not block a download.
  }
}

/**
 * Parse a checksums.sha256 file (GNU coreutils format) and return the hash
 * for the given asset name, or null if not found.
 *
 * Expected format: `<hex-hash>  <filename>` (two spaces between hash and name)
 */
function parseChecksumForAsset(checksumText: string, assetName: string): string | null {
  for (const line of checksumText.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    // Format: "abc123...  aft-darwin-arm64"
    const match = trimmed.match(/^([0-9a-f]{64})\s+(.+)$/);
    if (match && match[2] === assetName) {
      return match[1];
    }
  }
  return null;
}

/** Fetch the latest release tag from GitHub API. */
async function fetchLatestTag(): Promise<string | null> {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), LATEST_TAG_TIMEOUT_MS);
  try {
    const response = await outboundFetch(`https://api.github.com/repos/${REPO}/releases/latest`, {
      headers: { Accept: "application/vnd.github.v3+json" },
      signal: controller.signal,
    });
    if (!response.ok) return null;
    const data = (await response.json()) as { tag_name?: string };
    return data.tag_name ?? null;
  } catch {
    return null;
  } finally {
    clearTimeout(timeout);
  }
}

export const __test__ = {
  acquireDownloadLock,
};
