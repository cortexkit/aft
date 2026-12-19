import { randomUUID } from "node:crypto";
import { promises as fs } from "node:fs";
import { isAbsolute, join, relative, sep } from "node:path";
import { warn } from "./active-logger.js";
import { DOWNLOAD_LOCK_NAME, tryAcquireDownloadLock } from "./download-lock.js";
import { PLATFORM_ARCH_MAP } from "./platform.js";
import { compareSemver, parseSemver } from "./semver.js";

const RETAINED_VERSIONS = 3;
const LAST_USED_NAME = ".last-used";
const RETAINED_AGE_MS = 30 * 24 * 60 * 60 * 1000;
const PRUNE_PREFIX = ".prune-";

function ignoreMissing(err: unknown): void {
  if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
}

function cacheTagContaining(cacheDir: string, binaryPath: string): string | undefined {
  const path = relative(cacheDir, binaryPath);
  const [tag, child] = path.split(sep);
  return child && tag !== ".." && !isAbsolute(path) ? tag : undefined;
}

export function versionedCacheTag(cacheDir: string, binaryPath: string): string | undefined {
  const tag = cacheTagContaining(cacheDir, binaryPath);
  if (
    tag?.startsWith("v") &&
    parseSemver(tag.slice(1)) &&
    [tag, ...windowsArchitectureDirs(tag)].some(
      (dir) => relative(cacheDir, binaryPath) === join(dir, binaryName()),
    )
  ) {
    return tag;
  }
}

function binaryName(): string {
  return process.platform === "win32" ? "aft.exe" : "aft";
}

function windowsArchitectureDirs(dir: string): string[] {
  return process.platform === "win32"
    ? Object.values(PLATFORM_ARCH_MAP.win32).map((platform) => join(dir, platform))
    : [];
}

export async function touchBinaryCacheEntry(dir: string): Promise<void> {
  const stampPath = join(dir, LAST_USED_NAME);
  const now = new Date();
  try {
    // Update the stamp itself, never a possible symlink target elsewhere in the cache.
    await fs.lutimes(stampPath, now, now);
  } catch (err) {
    try {
      ignoreMissing(err);
      await fs.writeFile(stampPath, "", { flag: "wx" });
    } catch (writeErr) {
      if ((writeErr as NodeJS.ErrnoException).code !== "EEXIST") {
        warn(`Could not stamp AFT binary cache entry ${dir}: ${String(writeErr)}`);
      }
    }
  }
}

async function removeRetiredEntry(dir: string): Promise<void> {
  try {
    await fs.rm(dir, { recursive: true, force: true });
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== "ENOENT") {
      warn(`Could not prune AFT binary cache entry ${dir}: ${String(err)}`);
    }
  }
}

/** Record the selected binary, then prune old releases outside the newest three. */
export async function maintainBinaryCache(
  cacheDir: string,
  binaryPath: string,
  version?: string,
): Promise<void> {
  try {
    // A PATH hit or explicit override can be a symlink into the versioned cache.
    // Preserve both the path the caller will spawn and its target.
    const [realCacheDir, realBinaryPath] = await Promise.all([
      fs.realpath(cacheDir),
      fs.realpath(binaryPath).catch((err: unknown) => {
        ignoreMissing(err);
        return binaryPath;
      }),
    ]);
    const protectedTags = new Set([
      cacheTagContaining(cacheDir, binaryPath),
      cacheTagContaining(realCacheDir, realBinaryPath),
      version && (version.startsWith("v") ? version : `v${version}`),
    ]);
    const usedTag = versionedCacheTag(realCacheDir, realBinaryPath);
    if (usedTag) await touchBinaryCacheEntry(join(realCacheDir, usedTag));

    const entries = await fs.readdir(cacheDir, { withFileTypes: true });
    const versions = entries.filter(
      (entry) =>
        entry.isDirectory() && entry.name.startsWith("v") && parseSemver(entry.name.slice(1)),
    );
    versions.sort(
      (a, b) => compareSemver(b.name.slice(1), a.name.slice(1)) || (a.name < b.name ? -1 : 1),
    );

    for (const { name } of versions.slice(RETAINED_VERSIONS)) {
      if (protectedTags.has(name)) continue;
      const dir = join(cacheDir, name);
      let releaseLock: (() => void) | null = null;
      try {
        const binary = join(dir, binaryName());
        const old = async () => {
          const cutoff = Date.now() - RETAINED_AGE_MS;
          const lastUsed = await fs.lstat(join(dir, LAST_USED_NAME)).catch(ignoreMissing);
          if (lastUsed) return lastUsed.mtimeMs < cutoff;
          // Entries copied before usage stamps can contain either layout or both.
          const binaries = [
            binary,
            ...windowsArchitectureDirs(dir).map((arch) => join(arch, binaryName())),
          ];
          const stats = await Promise.all(
            binaries.map((path) => fs.stat(path).catch(ignoreMissing)),
          );
          return stats.some(Boolean) && stats.every((stat) => !stat || stat.mtimeMs < cutoff);
        };
        if (!(await old())) continue;
        releaseLock = tryAcquireDownloadLock(join(dir, DOWNLOAD_LOCK_NAME));
        // A writer may have refreshed the entry while we were acquiring the lock.
        if (!releaseLock || !(await old())) continue;
        if (process.platform === "win32") {
          const archDirs = await Promise.all(
            windowsArchitectureDirs(dir).map((path) => fs.lstat(path).catch(ignoreMissing)),
          );
          // Retire directories containing a binary and launcher as a unit so
          // a refused rename cannot leave an incomplete pair.
          if (!archDirs.some(Boolean)) {
            // Try the flat executable first so a sharing violation leaves the entry intact.
            await fs.unlink(binary).catch(ignoreMissing);
          }
        }
        // Detach the directory while its lock is still in place. A recursive rm
        // at the public path could unlink the lock before it removes the other files.
        const retired = join(cacheDir, `${PRUNE_PREFIX}${randomUUID()}`);
        await fs.rename(dir, retired);
        await removeRetiredEntry(retired);
      } catch (err) {
        if ((err as NodeJS.ErrnoException).code !== "ENOENT") {
          warn(`Could not prune AFT binary cache entry ${dir}: ${String(err)}`);
        }
      } finally {
        releaseLock?.();
      }
    }

    // Use the initial scan so a failed removal above is retried on a later pass.
    for (const entry of entries) {
      if (
        entry.isDirectory() &&
        entry.name.startsWith(PRUNE_PREFIX) &&
        !protectedTags.has(entry.name)
      ) {
        await removeRetiredEntry(join(cacheDir, entry.name));
      }
    }
  } catch (err) {
    // A cache directory is not required when the binary came from outside it.
    if ((err as NodeJS.ErrnoException).code !== "ENOENT") {
      warn(`Could not scan AFT binary cache ${cacheDir}: ${String(err)}`);
    }
  }
}
