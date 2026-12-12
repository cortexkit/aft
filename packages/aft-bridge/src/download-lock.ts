import { randomUUID } from "node:crypto";
import { closeSync, mkdirSync, openSync, readFileSync, rmSync, statSync, writeSync } from "node:fs";
import { hostname } from "node:os";
import { dirname } from "node:path";

export const DOWNLOAD_LOCK_NAME = ".download.lock";
export const DOWNLOAD_LOCK_STALE_MS = 10 * 60_000;
// Let a waiter remain active past the stale threshold for an unreachable owner.
const DOWNLOAD_LOCK_TIMEOUT_MS = DOWNLOAD_LOCK_STALE_MS + 30_000;

type DownloadLockTiming = {
  timeoutMs?: number;
  staleMs?: number;
  pollIntervalMs?: number;
  createDirectory?: boolean;
};

function parseDownloadLockOwner(raw: string): { pid: number | null; hostname: string | null } {
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed === "object" && parsed !== null) {
      const { pid, hostname: ownerHostname } = parsed as Record<string, unknown>;
      return {
        pid: typeof pid === "number" && Number.isSafeInteger(pid) && pid > 0 ? pid : null,
        hostname: typeof ownerHostname === "string" && ownerHostname ? ownerHostname : null,
      };
    }
  } catch {
    // Older lock files used colon-delimited owner strings without a hostname.
  }

  const legacyPid = Number(raw.split(":", 1)[0]);
  return {
    pid: Number.isSafeInteger(legacyPid) && legacyPid > 0 ? legacyPid : null,
    hostname: null,
  };
}

function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    // Permission errors still mean the process exists.
    return (err as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

function reclaimDownloadLock(lockPath: string, expectedOwner: string): boolean {
  try {
    // Re-check ownership before removing the file so a waiter does not remove a replacement lock.
    if (readFileSync(lockPath, "utf-8") !== expectedOwner) return false;
    rmSync(lockPath, { force: true });
    return true;
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") return true;
    throw err;
  }
}

/** Take an available lock or reclaim a stale lock, without waiting on a live owner. */
export function tryAcquireDownloadLock(
  lockPath: string,
  staleMs = DOWNLOAD_LOCK_STALE_MS,
): (() => void) | null {
  const owner = JSON.stringify({
    pid: process.pid,
    hostname: hostname(),
    createdAt: Date.now(),
    token: randomUUID(),
  });
  while (true) {
    try {
      const fd = openSync(lockPath, "wx");
      try {
        writeSync(fd, owner);
      } finally {
        closeSync(fd);
      }
      return () => {
        try {
          if (readFileSync(lockPath, "utf-8") === owner) rmSync(lockPath, { force: true });
        } catch {
          // A pruner may already have removed the lock with its version directory.
        }
      };
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== "EEXIST") throw err;
    }

    let existingOwner: string;
    let ageMs: number;
    try {
      existingOwner = readFileSync(lockPath, "utf-8");
      ageMs = Date.now() - statSync(lockPath).mtimeMs;
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code === "ENOENT") continue;
      throw err;
    }

    const { pid, hostname: ownerHost } = parseDownloadLockOwner(existingOwner);
    // A foreign hostname is the only case where probing the recorded PID is unsafe.
    const ownerIsDead =
      (ownerHost === null || ownerHost === hostname()) && pid !== null && !isProcessAlive(pid);
    if (
      !(Math.abs(ageMs) > staleMs || ownerIsDead) ||
      !reclaimDownloadLock(lockPath, existingOwner)
    ) {
      return null;
    }
  }
}

export async function acquireDownloadLock(
  lockPath: string,
  timing: DownloadLockTiming = {},
): Promise<() => void> {
  const timeoutMs = timing.timeoutMs ?? DOWNLOAD_LOCK_TIMEOUT_MS;
  const pollIntervalMs = timing.pollIntervalMs ?? 100;
  const startedAt = Date.now();
  while (true) {
    try {
      const release = tryAcquireDownloadLock(lockPath, timing.staleMs);
      if (release) return release;
    } catch (err) {
      if (!timing.createDirectory || (err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
      // Pruning can detach the old version directory while a writer waits for its lock.
      mkdirSync(dirname(lockPath), { recursive: true });
      continue;
    }
    if (Date.now() - startedAt > timeoutMs) {
      throw new Error(`Timed out waiting for download lock: ${lockPath}`);
    }
    await new Promise((resolve) => setTimeout(resolve, pollIntervalMs));
  }
}
