/**
 * Live reload of AFT config file edits in a host plugin.
 *
 * The plugin keeps its own copy of the resolved config (`ctx.config`) for the
 * keys it enforces or uses itself, such as the path restriction pre-check and
 * the bash wait limits. The engine applies its own keys from the same files
 * separately, so this module only swaps the plugin's copy.
 *
 * Only keys that are safe to change under a running session are applied: the
 * ones the plugin reads from `ctx.config` on every tool call. Keys that change
 * the registered tools, their descriptions or the system text stay as loaded
 * and apply at the next host restart; they are reported as deferred.
 */

import { createHash } from "node:crypto";
import {
  closeSync,
  existsSync,
  type FSWatcher,
  fstatSync,
  openSync,
  readFileSync,
  readSync,
  realpathSync,
  statSync,
  watch,
} from "node:fs";
import { basename, dirname, resolve } from "node:path";
import { formatConfigParseErrorMessage } from "./config-error.js";
import { projectConfigText } from "./paths.js";
import { outsideProjectRank, type ProjectFilters } from "./settings-shape.js";

/** How long a burst of file events must be quiet before the files are read. */
export const CONFIG_WATCH_DEBOUNCE_MS = 150;

/**
 * Appended to a config error found by a live reload, in place of the
 * "restart the host" note a startup config error carries: the plugin keeps
 * running on the last valid configuration.
 */
export const CONFIG_LIVE_KEEP_NOTE =
  "AFT keeps using the last valid configuration until the file is fixed.";

/** One config key the plugin applies live: how to read it and write it. */
export interface LiveConfigKey<C> {
  /** Dotted config key, as the user writes it in aft.jsonc. */
  name: string;
  read(config: C): unknown;
  /** Return a copy of `config` with this key set to `value`. */
  write(config: C, value: unknown): C;
}

/** The bash settings this module needs from a host's `resolveBashConfig`. */
export interface ResolvedBashForLiveReload {
  changed_files?: "off" | "list" | "diff";
  project_filters: ProjectFilters;
  foreground_wait_window_ms: number;
  host_fallback: boolean;
  subagent_background: boolean;
  /** Absent on hosts that do not act on it. */
  match_unreadable_text?: boolean;
  watch_sync_max_ms: number;
  worker_wait_max_ms: number;
  memory_limit_mib?: number;
  env: Record<string, string>;
}

type AnyConfig = Record<string, unknown>;

function pathKey<C>(name: string): LiveConfigKey<C> {
  const segments = name.split(".");
  return {
    name,
    read(config) {
      let value: unknown = config;
      for (const segment of segments) {
        if (value === null || typeof value !== "object") return undefined;
        value = (value as AnyConfig)[segment];
      }
      return value;
    },
    write(config, value) {
      const set = (target: unknown, index: number): AnyConfig => {
        const copy: AnyConfig =
          target !== null && typeof target === "object" && !Array.isArray(target)
            ? { ...(target as AnyConfig) }
            : {};
        const segment = segments[index] as string;
        if (index === segments.length - 1) {
          if (value === undefined) delete copy[segment];
          else copy[segment] = value;
        } else {
          copy[segment] = set(copy[segment], index + 1);
        }
        return copy;
      };
      return set(config, 0) as C;
    },
  };
}

/**
 * Bash keys are read through the host's `resolveBashConfig`, because `bash`
 * may be a boolean or an object. A write
 * turns `bash` into the equivalent object form, so every other bash setting
 * (for example `compress` or `background`, which are not live) resolves to
 * the same value as before.
 */
function bashKey<C>(
  name: keyof ResolvedBashForLiveReload,
  resolveBash: (config: C) => ResolvedBashForLiveReload & Record<string, unknown>,
): LiveConfigKey<C> {
  return {
    name: `bash.${name}`,
    read: (config) => resolveBash(config)[name],
    write(config, value) {
      const current = (config as AnyConfig).bash;
      const resolved: Record<string, unknown> = {
        ...(typeof current === "object" && current !== null ? current : {}),
        ...resolveBash(config),
        [name]: value,
      };
      for (const key of Object.keys(resolved)) {
        if (resolved[key] === undefined) delete resolved[key];
      }
      return { ...(config as AnyConfig), bash: resolved } as C;
    },
  };
}

/**
 * Every key the plugins read that a live reload applies. The engine-side
 * list is `apply_live_config` in `crates/aft/src/config_live.rs`.
 */
export function aftLiveConfigKeys<C>(
  resolveBash: (config: C) => ResolvedBashForLiveReload & Record<string, unknown>,
): LiveConfigKey<C>[] {
  return [
    pathKey<C>("configure_warnings_delivery"),
    pathKey<C>("file_access.outside_project"),
    pathKey<C>("sandbox.escape"),
    pathKey<C>("sandbox.programs"),
    pathKey<C>("revision_reads"),
    pathKey<C>("documents.scans"),
    pathKey<C>("durability.macos_full_sync"),
    pathKey<C>("backup.enabled"),
    pathKey<C>("inspect.diagnostics_timeout_ms"),
    pathKey<C>("lsp.idle_minutes"),
    pathKey<C>("lsp.idle_shutdown"),
    pathKey<C>("lsp.max_servers"),
    pathKey<C>("lsp.worker_rust_analyzers"),
    ...[
      "diagnostics",
      "todos",
      "dead_code",
      "unused_exports",
      "duplicates",
      "cycles",
      "complexity",
    ].map((category) => pathKey<C>(`inspect.categories.${category}`)),
    bashKey<C>("foreground_wait_window_ms", resolveBash),
    bashKey<C>("host_fallback", resolveBash),
    pathKey<C>("remote_exec.enabled"),
    pathKey<C>("remote_exec.project_off"),
    bashKey<C>("subagent_background", resolveBash),
    bashKey<C>("match_unreadable_text", resolveBash),
    bashKey<C>("watch_sync_max_ms", resolveBash),
    bashKey<C>("worker_wait_max_ms", resolveBash),
    bashKey<C>("memory_limit_mib", resolveBash),
    bashKey<C>("env", resolveBash),
    bashKey<C>("changed_files", resolveBash),
    bashKey<C>("project_filters", resolveBash),
  ];
}

function sameValue(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function flattenLeaves(value: unknown, prefix: string, out: Map<string, string>): void {
  if (value !== null && typeof value === "object" && !Array.isArray(value)) {
    const entries = Object.entries(value as AnyConfig);
    if (entries.length === 0 && prefix) out.set(prefix, "{}");
    for (const [key, child] of entries) {
      flattenLeaves(child, prefix ? `${prefix}.${key}` : key, out);
    }
    return;
  }
  if (prefix) out.set(prefix, JSON.stringify(value));
}

/** What {@link applyLiveConfigKeys} changed and what it left for a restart. */
export interface LiveConfigApply<C> {
  /** `current` with only the changed live keys taken from `next`. */
  config: C;
  applied: string[];
  deferred: string[];
  /** Security keys a project edit would have loosened; they stay as they were. */
  held?: string[];
}

/**
 * Copy the live keys that differ from `current` out of `next`. `config` is a
 * new object whenever something was applied, so a caller that captured the
 * old one keeps a consistent snapshot. Other settings that differ from
 * `baseline` (the config the plugin loaded at startup) are listed in
 * `deferred` and not applied.
 */
export function applyLiveConfigKeys<C>(
  current: C,
  next: C,
  keys: readonly LiveConfigKey<C>[],
  baseline: C = current,
): LiveConfigApply<C> {
  let config = current;
  const applied: string[] = [];
  for (const key of keys) {
    const value = key.read(next);
    if (sameValue(key.read(current), value)) continue;
    config = key.write(config, value);
    applied.push(key.name);
  }

  const before = new Map<string, string>();
  const after = new Map<string, string>();
  flattenLeaves(baseline, "", before);
  flattenLeaves(next, "", after);
  const liveNames = keys.map((key) => key.name);
  const isLive = (leaf: string): boolean =>
    liveNames.some((name) => leaf === name || leaf.startsWith(`${name}.`));
  const deferred = new Set<string>();
  for (const leaf of new Set([...before.keys(), ...after.keys()])) {
    if (before.get(leaf) === after.get(leaf) || isLive(leaf)) continue;
    deferred.add(leaf);
  }
  return { config, applied, deferred: [...deferred].sort() };
}

/** Options for {@link watchAftConfigFiles}. */
export interface WatchAftConfigFilesOptions {
  /**
   * The config files to watch (user and project `aft.jsonc`). A function is
   * asked again after every accepted change, so the watch can follow a config
   * that moved to another path.
   */
  paths: readonly string[] | (() => readonly string[]);
  /**
   * Called after a quiet debounce window when any file's text changed.
   * Returning `false` means the new text was not accepted (for example a
   * half-written save): it is not recorded as seen, and the files are checked
   * again shortly even if no further event arrives. Returning a map records
   * the texts the callback actually accepted (path to text, `null` for an
   * absent file) instead of the texts this check read, which may differ if a
   * file changed in between. For a watched path that the map leaves out, the
   * text this check read is recorded.
   */
  onChange: () => unknown;
  debounceMs?: number;
  /**
   * The texts the caller already applied, keyed by path; a path that is not
   * listed was absent. When omitted, the texts are unknown, so the first
   * check calls `onChange`.
   */
  initialTexts?: Readonly<Record<string, string>>;
  /** Check the files once as soon as the watch is attached. */
  checkAtStart?: boolean;
  /** Test seam: replaces `fs.watch`. */
  watchImpl?: typeof watch;
  /** Test seam: runs between reading a directory's identity and watching it. */
  beforeWatchForTest?: (dir: string) => void;
}

function readTextOrNull(path: string): string | null {
  try {
    return readFileSync(path, "utf8");
  } catch {
    return null;
  }
}

/** How often the watches are checked against the directories on disk. */
const CONFIG_WATCH_REVALIDATE_MS = 2_000;
/**
 * Longest gap between those checks. While nothing changes the gap doubles up
 * to this, so an idle host is not woken every 2 s; any watch event brings it
 * back to {@link CONFIG_WATCH_REVALIDATE_MS}.
 */
const CONFIG_WATCH_REVALIDATE_IDLE_MAX_MS = 30_000;
/** How many times a rejected text is re-checked without a new event. */
const CONFIG_WATCH_REJECTED_RETRIES = 3;
/** Longest a stream of events may postpone a check. */
const CONFIG_WATCH_MAX_DELAY_MS = 1_000;
const CONFIG_READ_LIMIT = 1024 * 1024;

/** A bounded fallback for a symlink target whose directory cannot be watched. */
function contentFingerprint(path: string): string | null {
  let fd: number | undefined;
  try {
    fd = openSync(path, "r");
    const metadata = fstatSync(fd, { bigint: true });
    const bytes = Buffer.alloc(Math.min(Number(metadata.size), CONFIG_READ_LIMIT));
    let offset = 0;
    while (offset < bytes.length) {
      const read = readSync(fd, bytes, offset, bytes.length - offset, null);
      if (read === 0) break;
      offset += read;
    }
    const hash = createHash("sha256").update(bytes.subarray(0, offset)).digest("hex");
    return `${metadata.size}:${metadata.mtimeNs}:${hash}`;
  } catch {
    return null;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

/**
 * A directory's identity, which changes when the directory is replaced under
 * the same name.
 *
 * - Everywhere: device and inode. On Windows Node reports the volume serial
 *   number and the 64-bit file index there; `bigint` keeps the index exact.
 * - Not on Windows: also the birth time, because ext4 hands a freed inode
 *   number straight to the next directory created, so a directory deleted and
 *   recreated keeps its inode number while inotify's watch stays on the
 *   deleted one. On Windows the birth time is left out: NTFS file-name
 *   tunneling gives a name reused within about 15 s the creation time of the
 *   entry that last had it, so it carries no information there.
 *
 * Where a filesystem records no birth time it is 0 and the inode decides; the
 * delete event (see `watchAftConfigFiles`) re-arms the watch in that case.
 */
function identityOf(dir: string): string | null {
  try {
    const stat = statSync(dir, { bigint: true });
    const base = `${stat.dev}:${stat.ino}`;
    return process.platform === "win32" ? base : `${base}:${stat.birthtimeNs}`;
  } catch {
    return null;
  }
}

/**
 * The directory to watch for `file`: its own directory, or while that does
 * not exist, the nearest existing ancestor.
 */
function watchDirFor(file: string): string {
  let dir = dirname(file);
  while (dir !== dirname(dir) && identityOf(dir) === null) dir = dirname(dir);
  return dir;
}

function canonicalDirectory(dir: string): string {
  try {
    return realpathSync(dir);
  } catch {
    return resolve(dir);
  }
}

/**
 * Watch config files the way editors save them: the parent directory is
 * watched, because an editor replaces the file by renaming a temporary
 * sibling over it. Symlinks also watch the resolved target's directory, since
 * editing a target elsewhere sends no event to the link's directory. A
 * directory that does not exist yet is watched through its
 * nearest existing ancestor until it appears, and a watch whose directory was
 * replaced or failed is re-armed. Every event in a watched directory wakes
 * the check (platforms may coalesce several changes into one event naming a
 * different entry), and a steady stream of events delays it at most
 * {@link CONFIG_WATCH_MAX_DELAY_MS}. `onChange` runs only when a file's text
 * actually differs from what was last seen. Returns a function that stops
 * every watch.
 */
export function watchAftConfigFiles(options: WatchAftConfigFilesOptions): () => void {
  const debounceMs = options.debounceMs ?? CONFIG_WATCH_DEBOUNCE_MS;
  const { paths } = options;
  const currentPaths = typeof paths === "function" ? paths : () => paths;
  // `undefined` for a path means "not known", which differs from every text.
  const lastSeen = new Map<string, string | null | undefined>();
  for (const path of currentPaths()) {
    if (options.initialTexts) lastSeen.set(path, options.initialTexts[path] ?? null);
    else lastSeen.set(path, options.checkAtStart ? undefined : readTextOrNull(path));
  }
  let timer: ReturnType<typeof setTimeout> | null = null;
  let firstPendingAt: number | null = null;
  let stopped = false;
  const watchers = new Map<
    string,
    { watcher: FSWatcher; identity: string | null; stale: boolean }
  >();
  const targets = new Map<string, string>();
  const fallbackSeen = new Map<string, string | null>();

  const watchImpl = options.watchImpl ?? watch;
  let rejectedRetries = 0;
  // A new watch can start reporting some time after it is armed (on macOS the
  // event stream starts asynchronously, slower on a loaded machine), and an
  // edit made in that window sends no event at all. So the revalidation tick
  // after any watch is armed checks the files once more.
  let recheckAfterArming = false;
  const check = (): void => {
    if (retryTimer) clearTimeout(retryTimer);
    retryTimer = null;
    timer = null;
    firstPendingAt = null;
    if (stopped) return;
    if (revalidate()) recheckAfterArming = true;
    const seen = new Map<string, string | null>();
    const checked = currentPaths();
    for (const path of checked) {
      const text = readTextOrNull(path);
      if (text !== lastSeen.get(path)) seen.set(path, text);
    }
    if (seen.size === 0) return;
    const outcome = options.onChange();
    if (outcome === false) {
      // Not accepted: keep the old texts as seen so the next event retries,
      // and retry on our own a few times in case no further event comes (an
      // editor that finished its save before this check read the file).
      if (rejectedRetries < CONFIG_WATCH_REJECTED_RETRIES) {
        rejectedRetries += 1;
        retryTimer = setTimeout(check, CONFIG_WATCH_MAX_DELAY_MS);
        retryTimer.unref?.();
      }
      return;
    }
    rejectedRetries = 0;
    const accepted = currentPaths();
    if (outcome instanceof Map) {
      for (const path of accepted) {
        if (outcome.has(path)) lastSeen.set(path, outcome.get(path));
        else if (seen.has(path)) lastSeen.set(path, seen.get(path));
      }
    } else {
      for (const [path, text] of seen) lastSeen.set(path, text);
    }
    if (accepted.length !== checked.length || accepted.some((path) => !checked.includes(path))) {
      for (const path of checked) if (!accepted.includes(path)) lastSeen.delete(path);
      // Watch the new file's folder now, not at the next periodic check.
      if (revalidate()) recheckAfterArming = true;
    }
  };
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  const schedule = (): void => {
    if (stopped) return;
    if (retryTimer) clearTimeout(retryTimer);
    retryTimer = null;
    const now = Date.now();
    firstPendingAt ??= now;
    if (timer) clearTimeout(timer);
    const delay = Math.max(
      0,
      Math.min(debounceMs, firstPendingAt + CONFIG_WATCH_MAX_DELAY_MS - now),
    );
    timer = setTimeout(check, delay);
    timer.unref?.();
  };

  /** Bring the watches in line with the directories on disk. */
  function revalidate(): boolean {
    const configPaths = currentPaths();
    for (const path of targets.keys()) {
      if (configPaths.includes(path)) continue;
      targets.delete(path);
      fallbackSeen.delete(path);
    }
    const wanted = new Set<string>();
    const wantedCanonical = new Set<string>();
    const wantDirectory = (dir: string): void => {
      const canonical = canonicalDirectory(dir);
      if (wantedCanonical.has(canonical)) return;
      wantedCanonical.add(canonical);
      wanted.add(dir);
    };
    // Keep the literal folder watch when an ancestor alias (such as /var on
    // macOS) resolves to the same folder as the target. One watch sees both names.
    for (const path of configPaths) wantDirectory(watchDirFor(path));
    let moved = false;
    for (const path of configPaths) {
      try {
        // realpath follows links in any component, not just aft.jsonc itself.
        const resolved = realpathSync(path);
        const target = resolved === resolve(path) ? undefined : resolved;
        if (targets.get(path) !== target) {
          if (target) targets.set(path, target);
          else targets.delete(path);
          fallbackSeen.delete(path);
          moved = true;
        }
      } catch {
        // A dangling link retains its old target watch, so recreating the
        // target is noticed without an event in the link's directory.
      }
    }
    for (const target of targets.values()) wantDirectory(watchDirFor(target));
    for (const [dir, entry] of watchers) {
      // A directory that is no longer wanted (its child appeared) or that was
      // replaced under the watch is dropped and, if still wanted, re-armed.
      if (!wanted.has(dir) || entry.stale || identityOf(dir) !== entry.identity) {
        entry.watcher.close();
        watchers.delete(dir);
        moved = true;
      }
    }
    for (const dir of wanted) {
      if (watchers.has(dir)) continue;
      try {
        // Read the identity first and confirm it after: a directory replaced
        // in between would leave the watch on the old one under the new
        // one's identity, and it would never be re-armed.
        const identity = identityOf(dir);
        options.beforeWatchForTest?.(dir);
        const name = basename(dir);
        const watcher = watchImpl(dir, { persistent: false }, (event, filename) => {
          // A `rename` naming the watched directory itself means the
          // directory was deleted or moved: the watch follows the old one,
          // so the next check re-arms it on whatever now has this path.
          if (event === "rename" && filename === name) {
            const current = watchers.get(dir);
            if (current && current.watcher === watcher) current.stale = true;
          }
          wakeRevalidation();
          schedule();
        });
        if (identityOf(dir) !== identity) {
          watcher.close();
          moved = true;
          continue;
        }
        const entry = { watcher, identity, stale: false };
        entry.watcher.on("error", () => {
          entry.watcher.close();
          if (watchers.get(dir) === entry) watchers.delete(dir);
          // Re-arm on the next check rather than going silent.
          wakeRevalidation();
          schedule();
        });
        watchers.set(dir, entry);
        moved = true;
      } catch {
        // The directory vanished between the check and the watch; the next
        // revalidation finds its nearest existing ancestor.
      }
    }
    const watchedCanonical = new Set(Array.from(watchers.keys(), canonicalDirectory));
    for (const [path, target] of targets) {
      if (watchedCanonical.has(canonicalDirectory(dirname(target)))) {
        fallbackSeen.delete(path);
        continue;
      }
      // Do not read all configs on the interval: only the single file behind
      // a symlink whose target directory could not be attached needs polling.
      const fingerprint = contentFingerprint(path);
      if (!fallbackSeen.has(path) || fallbackSeen.get(path) !== fingerprint) moved = true;
      fallbackSeen.set(path, fingerprint);
    }
    return moved;
  }
  // Some platforms stop reporting on a deleted or replaced directory without
  // an error; a periodic check re-arms such a watch. Moving a watch (for
  // example once `.cortexkit/` is created) may reveal a file, so it checks.
  // The check backs off while nothing moves, except while a symlink target is
  // polled by content because its directory could not be watched.
  let revalidateDelay = CONFIG_WATCH_REVALIDATE_MS;
  let revalidateTimer: ReturnType<typeof setTimeout> | null = null;
  const armRevalidation = (): void => {
    if (revalidateTimer) clearTimeout(revalidateTimer);
    revalidateTimer = setTimeout(revalidateTick, revalidateDelay);
    revalidateTimer.unref?.();
  };
  function revalidateTick(): void {
    revalidateTimer = null;
    if (stopped) return;
    const moved = revalidate();
    if (moved || recheckAfterArming) schedule();
    recheckAfterArming = moved;
    revalidateDelay =
      moved || fallbackSeen.size > 0
        ? CONFIG_WATCH_REVALIDATE_MS
        : Math.min(revalidateDelay * 2, CONFIG_WATCH_REVALIDATE_IDLE_MAX_MS);
    armRevalidation();
  }
  /** A watch event ends the idle back-off: check again at the base interval. */
  function wakeRevalidation(): void {
    if (stopped || revalidateDelay === CONFIG_WATCH_REVALIDATE_MS) return;
    revalidateDelay = CONFIG_WATCH_REVALIDATE_MS;
    armRevalidation();
  }
  recheckAfterArming = revalidate();
  if (options.checkAtStart) check();
  armRevalidation();

  return () => {
    stopped = true;
    if (timer) clearTimeout(timer);
    if (retryTimer) clearTimeout(retryTimer);
    if (revalidateTimer) clearTimeout(revalidateTimer);
    for (const entry of watchers.values()) entry.watcher.close();
    watchers.clear();
  };
}

/**
 * Result of loading the config files for a live reload. `sources` lists the
 * config files the load actually read; a missing project source can represent
 * a valid config with no project tier.
 */
export type LiveConfigLoad<C> =
  | {
      ok: true;
      config: C;
      sources: readonly string[];
      /** The project config file's text as this load read it, or null when absent. */
      projectText?: string | null;
      /** The text of each file this load read, keyed by path. */
      texts?: Readonly<Record<string, string>>;
    }
  | { ok: false; message: string };

/** A reload rejects an invalid load rather than replacing live values with defaults. */
export function projectLiveConfigLoad<C>(load: {
  config: C;
  directory: string;
  parseErrors: readonly { path: string; message: string }[];
  validationErrors: readonly { path: string; message: string }[];
  sources: readonly string[];
  texts: ReadonlyMap<string, string>;
}): LiveConfigLoad<C> {
  const [failure] = load.parseErrors;
  if (failure) {
    return { ok: false, message: formatConfigParseErrorMessage(failure.path, failure.message) };
  }
  const [invalid] = load.validationErrors;
  if (invalid) {
    return {
      ok: false,
      message: `AFT config at ${invalid.path} has an invalid setting: ${invalid.message}`,
    };
  }
  const texts = Object.fromEntries(load.texts);
  return {
    ok: true,
    config: load.config,
    sources: [...load.sources],
    projectText: projectConfigText(load.directory, texts),
    texts,
  };
}

/**
 * A security key and which of two values is the stricter one. A project-file
 * edit may move these only towards strict while the host runs.
 */
export interface LiveSecurityKey<C> {
  key: LiveConfigKey<C>;
  /** Whether changing the value from `current` to `next` loosens it. */
  loosens(current: unknown, next: unknown): boolean;
}

/** The plugin-read security keys: the path restriction and host fallback. */
export function aftLiveSecurityKeys<C>(keys: readonly LiveConfigKey<C>[]): LiveSecurityKey<C>[] {
  const byName = new Map(keys.map((key) => [key.name, key]));
  const pick = (name: string) => {
    const key = byName.get(name);
    if (!key) throw new Error(`unknown live config key ${name}`);
    return key;
  };
  return [
    {
      key: pick("file_access.outside_project"),
      loosens: (current, next) => outsideProjectRank(next) < outsideProjectRank(current),
    },
    {
      key: pick("remote_exec.enabled"),
      loosens: (current, next) => current !== true && next === true,
    },
    {
      key: pick("bash.host_fallback"),
      loosens: (current, next) => current !== true && next === true,
    },
    {
      key: pick("lsp.idle_minutes"),
      loosens: (current, next) => {
        const minutes = (value: unknown) => (typeof value === "number" ? value : 60);
        return minutes(next) > minutes(current);
      },
    },
    {
      key: pick("lsp.idle_shutdown"),
      loosens: (current, next) => current !== false && next === false,
    },
    {
      key: pick("lsp.max_servers"),
      loosens: (current, next) =>
        (typeof next === "number" ? next : 8) > (typeof current === "number" ? current : 8),
    },
    {
      key: pick("lsp.worker_rust_analyzers"),
      loosens: (current, next) =>
        (typeof next === "number" ? next : 2) > (typeof current === "number" ? current : 2),
    },
    ...[
      "diagnostics",
      "todos",
      "dead_code",
      "unused_exports",
      "duplicates",
      "cycles",
      "complexity",
    ].map((category) => ({
      key: pick(`inspect.categories.${category}`),
      loosens: (current: unknown, next: unknown) => current === false && next !== false,
    })),
  ];
}

/** Options for {@link startLiveConfigReload}. */
export interface LiveConfigReloadOptions<C> {
  /**
   * The user and project `aft.jsonc` files at their current locations. They
   * are always watched; a file the config was actually read from is watched
   * too while it stands in for one of them.
   */
  paths: readonly string[];
  /** The project config file path, whose confirmed absence removes that tier. */
  projectPath: string;
  /**
   * Every path a project config may be read from; only `projectPath` when
   * omitted. All of them are watched while `projectPath` doesn't exist.
   */
  projectReadPaths?: readonly string[];
  /** Load and resolve both files. Anything but a clean load is `ok: false`. */
  load(): LiveConfigLoad<C>;
  /** The config files the startup load that produced `getConfig()` read. */
  initialSources: readonly string[];
  /** The project config text the startup load read, or null when absent. */
  initialProjectText?: string | null;
  /** The text of each file the startup load read, keyed by path. */
  initialTexts?: Readonly<Record<string, string>>;
  /** Keys a project-file edit may only tighten; see {@link aftLiveSecurityKeys}. */
  securityKeys?: readonly LiveSecurityKey<C>[];
  keys: readonly LiveConfigKey<C>[];
  getConfig(): C;
  setConfig(config: C): void;
  /** Informational log line. */
  log(message: string): void;
  /** A config error, logged and shown to the user once per distinct message. */
  reportError(message: string): void;
  /** Skip the file watch; tests call `reload()` directly. */
  watch?: boolean;
  debounceMs?: number;
}

/** Handle for a running live config reload. */
export interface LiveConfigReload {
  /** Read the files now and apply the live keys that changed. */
  reload(): LiveConfigApply<unknown> | null;
  stop(): void;
}

/** The log line a reload writes, in the same shape as the engine's. */
export function liveConfigReloadLogLine(applied: string[], deferred: string[]): string {
  let line = "config reload";
  if (applied.length > 0) line += ` applied=[${applied.join(",")}]`;
  if (deferred.length > 0) {
    line += ` deferred=[${deferred.join(",")}] (deferred keys apply on next connect/restart)`;
  }
  return line;
}

/**
 * Watch the config files and keep `ctx.config` current for the live keys.
 * An invalid or unreadable config keeps the last valid config. Removing the
 * project file reapplies ordinary settings from the remaining tiers, while
 * security settings that would loosen stay at their published values until
 * restart. The watch checks files on attachment so startup changes are not missed.
 */
export function startLiveConfigReload<C>(options: LiveConfigReloadOptions<C>): LiveConfigReload {
  const baseline = options.getConfig();
  let lastError: string | null = null;
  // The files the last accepted load read. A missing user config remains an
  // error, but a missing project config is a valid no-project-tier result.
  // Each tier reads one file, which may move from a legacy path to the current
  // one; only a tier that no longer reads any file has lost its config.
  let acceptedSources = new Set(options.initialSources);
  const projectPaths = new Set([options.projectPath, ...(options.projectReadPaths ?? [])]);
  const isProjectPath = (path: string): boolean => projectPaths.has(path);
  // Without the shared project file, a load falls back to the older places
  // (`.opencode`, `.pi`), so a file that appears there has to be noticed too.
  const watchedPaths = (): string[] => [
    ...new Set([
      ...options.paths,
      ...acceptedSources,
      ...(existsSync(options.projectPath) ? [] : (options.projectReadPaths ?? [])),
    ]),
  ];
  // The accepted project text is the reference for the security keys listed
  // in `aftLiveSecurityKeys`. Edits or deletion that weaken them wait for restart.
  let acceptedProjectText = options.initialProjectText ?? null;
  // The texts the last accepted load read, handed to the watch so it records
  // what was applied rather than what it happened to read.
  let acceptedTexts: Readonly<Record<string, string>> | undefined;
  const reload = (): LiveConfigApply<C> | null => {
    let loaded = options.load();
    if (loaded.ok) {
      const read = new Set(loaded.sources);
      const { projectText } = loaded;
      const deleted = [...acceptedSources].find((path) => {
        const project = isProjectPath(path);
        if ([...read].some((source) => isProjectPath(source) === project)) return false;
        return !project || projectText !== null;
      });
      if (deleted !== undefined) {
        loaded = { ok: false, message: `AFT config at ${deleted} was deleted` };
      } else {
        acceptedSources = read;
      }
    }
    if (!loaded.ok) {
      const message = `${loaded.message.trim().replace(/[.!?]?$/, ".")} ${CONFIG_LIVE_KEEP_NOTE}`;
      if (message !== lastError) {
        lastError = message;
        options.reportError(message);
      }
      return null;
    }
    lastError = null;
    acceptedTexts = loaded.texts;
    const current = options.getConfig();
    let next = loaded.config;
    const held: string[] = [];
    const projectText = loaded.projectText ?? null;
    if (loaded.projectText !== undefined && projectText !== acceptedProjectText) {
      for (const security of options.securityKeys ?? []) {
        const now = security.key.read(current);
        if (security.loosens(now, security.key.read(next))) {
          next = security.key.write(next, now);
          held.push(security.key.name);
        }
      }
      if (held.length === 0) acceptedProjectText = projectText;
    }
    const result = applyLiveConfigKeys(current, next, options.keys, baseline);
    if (result.applied.length > 0) options.setConfig(result.config);
    if (result.applied.length > 0 || result.deferred.length > 0 || held.length > 0) {
      let line = liveConfigReloadLogLine(result.applied, result.deferred);
      if (held.length > 0) {
        line += ` held=[${held.join(",")}] (not loosened while the project file differs from the one the published values came from; the next restart applies them)`;
      }
      options.log(line);
    }
    return { ...result, held };
  };
  const safeReload = (): false | ReadonlyMap<string, string | null> | true => {
    try {
      acceptedTexts = undefined;
      if (reload() === null) return false;
      const texts = acceptedTexts;
      if (!texts) return true;
      // A load reads one project file at most. When it read one, it doesn't tell
      // whether the others are absent, so they are left out of the map.
      const readProject = Object.keys(texts).some(isProjectPath);
      return new Map(
        watchedPaths()
          .filter(
            (path) =>
              Object.hasOwn(texts, path) ||
              options.paths.includes(path) ||
              !(readProject && isProjectPath(path)),
          )
          .map((path) => [path, texts[path] ?? null]),
      );
    } catch (err) {
      options.reportError(
        `AFT config reload failed: ${err instanceof Error ? err.message : String(err)}`,
      );
      return false;
    }
  };
  if (options.watch === false) {
    return { reload: reload as () => LiveConfigApply<unknown> | null, stop: () => {} };
  }
  // The first check runs as soon as the watch is attached, through the same
  // accepted-text and retry path as every later one, so an edit made while
  // the host was starting is applied and a transient rejection is retried.
  const stop = watchAftConfigFiles({
    paths: watchedPaths,
    debounceMs: options.debounceMs,
    onChange: safeReload,
    initialTexts: options.initialTexts,
    checkAtStart: true,
  });
  return { reload: reload as () => LiveConfigApply<unknown> | null, stop };
}
