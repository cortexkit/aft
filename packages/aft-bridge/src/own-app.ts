import { constants } from "node:fs";
import { lstat, open, realpath } from "node:fs/promises";
import { homedir } from "node:os";
import { isAbsolute, join } from "node:path";
import { resolveDataHome } from "./storage-paths.js";

export type OwnApp = "opencode2" | "pi";

export type OwnAppDecision =
  | { kind: "continue"; debug?: string }
  | { kind: "step-aside"; message: string };

const CONTINUE = { kind: "continue" } as const;
const MAX_FILE_BYTES = 16 * 1024;
const MAX_MOVE_MS = 10 * 60 * 1000;
const READ_DEADLINE_MS = 500;
const MESSAGES = {
  moving:
    "Setup is moving your data to the new CortexKit plugin. Close this window and open it again when Setup is done.",
  new_plugin: "The new CortexKit plugin does this now. You can remove this one from your settings.",
};

const PACKAGES: Record<OwnApp, string> = {
  opencode2: "@cortexkit/aft-opencode",
  pi: "@cortexkit/aft-pi",
};
/** Agreed with CortexKit's new plugin. Every plugin that steps aside uses it. */
const STEPS_ASIDE = Symbol.for("cortexkit.steps-aside/v1");

/**
 * Tell the new plugin in this process that this one does nothing. The new
 * plugin leaves all work to an old one that the settings still list, unless
 * the old one is named here. Without this, nobody would do the work.
 */
function announceStepAside(app: OwnApp): void {
  const shared = globalThis as Record<symbol, unknown>;
  const known = shared[STEPS_ASIDE];
  if (known instanceof Set) known.add(PACKAGES[app]);
  else shared[STEPS_ASIDE] = new Set([PACKAGES[app]]);
}

async function readMarker(path: string, signal: AbortSignal): Promise<unknown> {
  // Windows cannot open with O_NOFOLLOW. Only accept the regular file seen by lstat;
  // a racing link to that same file would still say exactly what Setup wrote.
  const before = process.platform === "win32" ? await lstat(path, { bigint: true }) : undefined;
  if (before && !before.isFile()) throw new Error("Not a regular ownership file");
  signal.throwIfAborted();
  // Opening a FIFO for reading without O_NONBLOCK can wait for a writer before stat.
  const flags = before
    ? constants.O_RDONLY
    : constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK;
  const file = await open(path, flags);
  try {
    signal.throwIfAborted();
    const stat = await file.stat({ bigint: true });
    if (
      !stat.isFile() ||
      stat.size > BigInt(MAX_FILE_BYTES) ||
      (before && (before.dev !== stat.dev || before.ino !== stat.ino))
    ) {
      throw new Error("Not a small regular ownership file");
    }

    // Read through the same handle. The extra byte detects growth since stat.
    const bytes = Buffer.alloc(MAX_FILE_BYTES + 1);
    let length = 0;
    while (length < bytes.length) {
      signal.throwIfAborted();
      const { bytesRead } = await file.read(bytes, length, bytes.length - length, length);
      if (bytesRead === 0) break;
      length += bytesRead;
    }
    if (length > MAX_FILE_BYTES) throw new Error("Ownership file grew while reading");
    return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, length)));
  } finally {
    await file.close();
  }
}

async function settingsIdentity(path: string, signal: AbortSignal): Promise<string> {
  signal.throwIfAborted();
  let identity = path;
  try {
    identity = await realpath(path);
  } catch {
    // Setup can name a directory that has not been created yet.
  }
  return process.platform === "win32" ? identity.toLowerCase() : identity;
}

async function decideOwnApp(
  app: OwnApp,
  settingsDir: string,
  now: number,
  signal: AbortSignal,
): Promise<OwnAppDecision> {
  const dataHome = resolveDataHome({
    lookup: (name) => (name === "HOME" ? process.env.HOME || homedir() : process.env[name]),
  });
  const marker = join(dataHome, "cortexkit", "setup", "own-apps", `${app}.json`);
  const value = await readMarker(marker, signal);
  if (value === null || typeof value !== "object" || Array.isArray(value)) return CONTINUE;
  const {
    schema,
    app: ownerApp,
    parts,
    config_dirs,
    state,
    since_ms,
    until_ms,
  } = value as Record<string, unknown>;
  if (
    schema !== "ck.own-app/v1" ||
    ownerApp !== app ||
    !Number.isSafeInteger(since_ms) ||
    !Array.isArray(parts) ||
    !parts.includes("aft") ||
    !Array.isArray(config_dirs) ||
    !config_dirs.every((dir) => typeof dir === "string" && isAbsolute(dir))
  ) {
    return CONTINUE;
  }
  if (state === "moving") {
    if (typeof until_ms !== "number" || !Number.isSafeInteger(until_ms)) return CONTINUE;
    const remaining = until_ms - now;
    if (!(remaining > 0 && remaining <= MAX_MOVE_MS)) return CONTINUE;
  } else if (state !== "new_plugin" || until_ms !== undefined) {
    return CONTINUE;
  }

  const settings = await settingsIdentity(settingsDir, signal);
  for (const dir of config_dirs) {
    if ((await settingsIdentity(dir, signal)) === settings) {
      return { kind: "step-aside", message: MESSAGES[state] };
    }
  }
  return CONTINUE;
}

/** Read Setup's marker once. An unreachable filesystem must not hold up the host. */
export async function readOwnApp(
  app: OwnApp,
  settingsDir: string,
  now: number,
): Promise<OwnAppDecision> {
  const controller = new AbortController();
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const deadline = new Promise<OwnAppDecision>((resolve) => {
      timer = setTimeout(() => {
        controller.abort();
        resolve({ kind: "continue", debug: "Setup ownership check timed out" });
      }, READ_DEADLINE_MS);
    });
    // Async filesystem calls can still be waiting on a mount after the deadline.
    // The signal prevents starting more work once the pending call returns.
    const decision = await Promise.race([
      decideOwnApp(app, settingsDir, now, controller.signal),
      deadline,
    ]);
    if (decision.kind === "step-aside") announceStepAside(app);
    return decision;
  } catch (error) {
    if ((error as NodeJS.ErrnoException)?.code === "ENOENT") return CONTINUE;
    return { kind: "continue", debug: "Could not read Setup ownership file" };
  } finally {
    clearTimeout(timer);
  }
}
