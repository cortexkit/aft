import { promises as fs } from "node:fs";
import { isAbsolute, join, relative, sep } from "node:path";
import { warn } from "./active-logger.js";
import { compareSemver, parseSemver } from "./semver.js";

export const DOWNLOAD_LOCK_NAME = ".download.lock";
const RETAINED_VERSIONS = 3;

function ignoreMissing(err: unknown): void {
  if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
}

function cacheTagContaining(cacheDir: string, binaryPath: string): string | undefined {
  const path = relative(cacheDir, binaryPath);
  const [tag, child] = path.split(sep);
  return child && tag !== ".." && !isAbsolute(path) ? tag : undefined;
}

/** Keep the three newest releases and the binary selected for the next spawn. */
export async function pruneBinaryCache(
  cacheDir: string,
  binaryPath: string,
  version?: string,
): Promise<void> {
  try {
    const entries = await fs.readdir(cacheDir, { withFileTypes: true });
    const versions = entries.filter(
      (entry) =>
        entry.isDirectory() && entry.name.startsWith("v") && parseSemver(entry.name.slice(1)),
    );
    if (versions.length <= RETAINED_VERSIONS) return;
    versions.sort(
      (a, b) => compareSemver(b.name.slice(1), a.name.slice(1)) || (a.name < b.name ? -1 : 1),
    );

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

    for (const { name } of versions.slice(RETAINED_VERSIONS)) {
      if (protectedTags.has(name)) continue;
      const dir = join(cacheDir, name);
      try {
        const downloadLock = await fs.lstat(join(dir, DOWNLOAD_LOCK_NAME)).catch(ignoreMissing);
        if (downloadLock) continue;
        if (process.platform === "win32") {
          // A running Windows executable cannot be unlinked. Try it first so
          // a sharing violation leaves the rest of the cache entry intact.
          await fs.unlink(join(dir, "aft.exe")).catch(ignoreMissing);
        }
        await fs.rm(dir, { recursive: true, force: true });
      } catch (err) {
        warn(`Could not prune AFT binary cache entry ${dir}: ${String(err)}`);
      }
    }
  } catch (err) {
    // A cache directory is not required when the binary came from outside it.
    if ((err as NodeJS.ErrnoException).code !== "ENOENT") {
      warn(`Could not scan AFT binary cache ${cacheDir}: ${String(err)}`);
    }
  }
}
