import { existsSync, readFileSync, rmSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, parse, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  getOpenCodeCacheRoot,
  getOpenCodeConfigRoot,
  resolveAftLogPath,
  resolveCortexKitUserConfigPath,
  resolveCortexKitUserConfigReadPath,
} from "@cortexkit/aft-bridge";

import { formatFsError } from "../lib/fs-errors.js";
import { dirSize } from "../lib/fs-util.js";
import { detectJsoncFile, readJsoncFile, writeJsoncFile } from "../lib/jsonc.js";
import {
  discoverLocalOpenCodePlugin,
  discoverOpenCodePluginCache,
  doctorInstalledVersion,
} from "../lib/opencode-plugin-cache.js";
import { getCortexKitStorageRoot } from "../lib/paths.js";
import { getSelfVersion } from "../lib/self-version.js";
import { compareSemver } from "../lib/semver.js";
import {
  detectOpenCodeHostGeneration,
  findExecutableOnPath,
  type OpenCodeHostDetection,
} from "../setup/host-generation.js";
import {
  AFT_OPENCODE_PACKAGE,
  aftHostReplacementEnabled,
  doctorNoDowngradeMessage,
  ensurePinnedPluginConfig,
  exactPinnedVersion,
  hostToolPluginDisabled,
  isAftNpmEntry,
  OPENCODE_HOST_TOOLS,
  type OpenCodeConfigGeneration,
  type OpenCodeHostTool,
  openCodePluginKey,
  openCodePluginReadKeys,
  type PluginVersionPolicy,
  pinnedPluginEntry,
  pluginConfigNeedsUpdate,
  pluginEntryPackage,
  preserveDoctorPluginEntry,
  setHostToolPluginDisabled,
} from "../setup/opencode-config.js";
import type {
  HarnessAdapter,
  HarnessConfigPaths,
  PluginCacheInfo,
  PluginEntryResult,
} from "./types.js";

const PLUGIN_NAME = AFT_OPENCODE_PACKAGE;
const PLUGIN_ENTRY = pinnedPluginEntry(getSelfVersion());
const LEGACY_PLUGIN_ENTRY = `${PLUGIN_NAME}@latest`;

function getOpenCodeConfigDir(): string {
  const envDir = process.env.OPENCODE_CONFIG_DIR?.trim();
  if (envDir) return resolve(envDir);
  return getOpenCodeConfigRoot();
}

function getLegacyOpenCodePluginCachePath(primaryPath: string): string | null {
  if (process.platform !== "win32") return null;
  const localAppData = process.env.LOCALAPPDATA ?? join(homedir(), "AppData", "Local");
  const legacyPath = join(localAppData, "opencode", "packages", LEGACY_PLUGIN_ENTRY);
  return resolve(legacyPath) === resolve(primaryPath) ? null : legacyPath;
}

function clearLegacyOpenCodePluginCache(primaryPath: string): {
  clearedPath: string | null;
  error?: string;
} {
  const legacyPath = getLegacyOpenCodePluginCachePath(primaryPath);
  if (!legacyPath || !existsSync(legacyPath)) return { clearedPath: null };
  try {
    rmSync(legacyPath, { recursive: true, force: true });
    return { clearedPath: legacyPath };
  } catch (error) {
    return { clearedPath: null, error: error instanceof Error ? error.message : String(error) };
  }
}

function getOpenCodeCacheDir(): string {
  return getOpenCodeCacheRoot();
}

/** True when either generation's CLI is present on PATH. */
function hasOpenCodeCli(): boolean {
  return Boolean(findExecutableOnPath("opencode") ?? findExecutableOnPath("opencode2"));
}

/**
 * True when a known OpenCode Desktop or package-install marker exists.
 * Used when the config directory has not been created yet, such as after a fresh
 * install that has not been launched.
 */
function openCodeDesktopAppExists(): boolean {
  const candidates: string[] = [];
  if (process.platform === "darwin") {
    candidates.push(
      "/Applications/OpenCode.app",
      "/Applications/OpenCode Beta.app",
      join(homedir(), "Applications", "OpenCode.app"),
      join(homedir(), "Applications", "OpenCode Beta.app"),
    );
  } else if (process.platform === "win32") {
    const localAppData = process.env.LOCALAPPDATA ?? join(homedir(), "AppData", "Local");
    candidates.push(join(localAppData, "Programs", "opencode"), join(localAppData, "opencode"));
  } else {
    // Linux: common AppImage / package install hints.
    candidates.push(
      "/opt/OpenCode",
      "/usr/lib/opencode",
      join(homedir(), ".local", "share", "applications", "opencode.desktop"),
    );
  }
  return candidates.some((p) => {
    try {
      return existsSync(p);
    } catch {
      return false;
    }
  });
}

/**
 * Convert a plugin entry string to a filesystem path if it represents one.
 *
 * Plugin entries may be:
 * - npm package names: `@cortexkit/aft-opencode` (returns null)
 * - npm package@version: `@cortexkit/aft-opencode@latest` (returns null)
 * - file URLs: `file:///path/to/dir` (returns the resolved path)
 * - absolute Unix paths: `/Users/x/work/aft` (returns as-is)
 * - absolute Windows paths: `F:\path\to\plugin` or `C:/path/to/plugin` (returns as-is)
 */
function pathFromEntry(entry: string): string | null {
  if (entry.startsWith("file://")) {
    try {
      return fileURLToPath(entry);
    } catch {
      return null;
    }
  }
  if (entry.startsWith("/") || /^[A-Za-z]:[/\\]/.test(entry)) return entry;
  return null;
}

/**
 * Verify a path entry resolves to our actual plugin package by reading its
 * package.json and checking the name field. Required because the previous
 * substring-based heuristic (`includes("/opencode-plugin")`) produced false
 * positives for unrelated third-party plugins whose paths happened to contain
 * "opencode-plugin" — for example a user with
 * `file:///F:/hackingtool-plugin/opencode-plugin` in their config would have
 * AFT report itself as registered when it wasn't.
 */
function pathPointsToOurPlugin(entry: string): boolean {
  const fsPath = pathFromEntry(entry);
  if (!fsPath) return false;
  try {
    if (!existsSync(fsPath)) return false;
    let searchDir = statSync(fsPath).isDirectory() ? fsPath : dirname(fsPath);
    let pkgJsonPath: string | null = null;
    while (true) {
      const candidate = join(searchDir, "package.json");
      if (existsSync(candidate)) {
        pkgJsonPath = candidate;
        break;
      }
      const parent = dirname(searchDir);
      if (parent === searchDir || searchDir === parse(searchDir).root) break;
      searchDir = parent;
    }
    if (!pkgJsonPath) return false;
    const parsed = JSON.parse(readFileSync(pkgJsonPath, "utf-8")) as { name?: unknown };
    return parsed.name === PLUGIN_NAME;
  } catch {
    return false;
  }
}

function matchesPluginEntry(entry: string): boolean {
  if (entry === PLUGIN_NAME) return true;
  if (entry.startsWith(`${PLUGIN_NAME}@`)) return true;
  return pathPointsToOurPlugin(entry);
}

/**
 * True when any plugin list the given host generation reads registers AFT.
 *
 * Entries are unwrapped first: besides a bare string, a registration may be a
 * V1 `[package, options]` tuple or a V2 `{ package, options }` object, and all
 * three name the same package.
 */
function configRegistersAft(
  value: Record<string | symbol, unknown> | null,
  generation: OpenCodeConfigGeneration,
): boolean {
  if (!value) return false;
  return openCodePluginReadKeys(generation).some((key) => {
    const list = value[key];
    if (!Array.isArray(list)) return false;
    return list.some((entry) => {
      const packageSpec = pluginEntryPackage(entry);
      return packageSpec !== null && matchesPluginEntry(packageSpec);
    });
  });
}

export class OpenCodeAdapter implements HarnessAdapter {
  readonly kind = "opencode" as const;
  readonly displayName = "OpenCode";
  readonly pluginPackageName = PLUGIN_NAME;
  readonly pluginEntryWithVersion = PLUGIN_ENTRY;
  private hostDetection: OpenCodeHostDetection | undefined;

  isInstalled(): boolean {
    // Treat the configured root, known installation markers, or either CLI as
    // evidence that OpenCode is installed. Check filesystem signals before PATH
    // discovery so Desktop-only users can run setup without booting the host; a
    // prior self-resolution probe was slow and could recurse into this CLI.
    if (existsSync(getOpenCodeConfigDir())) return true;
    // App bundle exists but config dir not yet created (freshly installed,
    // never launched).
    if (openCodeDesktopAppExists()) return true;
    // Last resort: the CLI is on PATH but hasn't created a config dir yet.
    return hasOpenCodeCli();
  }

  detectHostGeneration(): OpenCodeHostDetection {
    this.hostDetection ??= detectOpenCodeHostGeneration();
    return this.hostDetection;
  }

  /**
   * Adopt a host detection the caller already made.
   *
   * Config reads and writes need the generation to pick the key the host
   * reads, but must never boot a host to learn it: the command that is already
   * detecting (setup, doctor) hands its result in, and until then the
   * generation stays unresolved.
   */
  useHostDetection(detection: OpenCodeHostDetection): void {
    this.hostDetection = detection;
  }

  private configGeneration(): OpenCodeConfigGeneration {
    return this.hostDetection?.status ?? "unknown";
  }

  getHostVersion(): string | null {
    const versions = this.detectHostGeneration()
      .evidence.map((item) => item.version)
      .filter((version): version is string => Boolean(version));
    return versions.length > 0 ? versions.join(" + ") : null;
  }

  detectConfigPaths(purpose: "read" | "write" = "read"): HarnessConfigPaths {
    const configDir = getOpenCodeConfigDir();
    const harness = detectJsoncFile(configDir, "opencode");
    // AFT config lives in the shared CortexKit location since the v0.40.0
    // consolidation, not the per-harness opencode config dir.
    const aftConfigPath =
      purpose === "write" ? resolveCortexKitUserConfigPath() : resolveCortexKitUserConfigReadPath();
    const aftConfigExists = existsSync(aftConfigPath);
    const tui = detectJsoncFile(configDir, "tui");
    return {
      configDir,
      harnessConfig: harness.path,
      harnessConfigFormat: harness.format,
      aftConfig: aftConfigPath,
      aftConfigFormat: aftConfigExists ? "jsonc" : "none",
      tuiConfig: tui.path,
      tuiConfigFormat: tui.format,
    };
  }

  hasPluginEntry(): boolean {
    const paths = this.detectConfigPaths();
    const { value } = readJsoncFile(paths.harnessConfig);
    return configRegistersAft(value, this.configGeneration());
  }

  async ensurePluginEntry(options: PluginVersionPolicy = {}): Promise<PluginEntryResult> {
    const paths = this.detectConfigPaths();
    return this.ensureConfigEntry(
      paths.harnessConfig,
      paths.harnessConfigFormat,
      "server config",
      options,
    );
  }

  needsPluginEntryUpdate(options: PluginVersionPolicy = {}): boolean {
    const paths = this.detectConfigPaths();
    return this.configEntryNeedsUpdate(paths.harnessConfig, paths.harnessConfigFormat, options);
  }

  doctorPluginEntry(tui = false): string {
    const paths = this.detectConfigPaths();
    const path = tui ? paths.tuiConfig : paths.harnessConfig;
    const value = path ? readJsoncFile(path).value : null;
    const policy = this.doctorVersionPolicy({ doctor: true });
    if (!value) return policy.fallbackEntry ?? PLUGIN_ENTRY;
    return ensurePinnedPluginConfig(
      JSON.parse(JSON.stringify(value)),
      getSelfVersion(),
      pathPointsToOurPlugin,
      this.configGeneration(),
      policy,
    ).entry;
  }

  private doctorVersionPolicy(policy: PluginVersionPolicy): PluginVersionPolicy {
    if (!policy.doctor) return policy;
    const cache = this.getPluginCacheInfo();
    const installedVersion = doctorInstalledVersion(cache);
    const configuredVersion = cache.configuredEntry
      ? exactPinnedVersion(cache.configuredEntry)
      : null;
    const newer =
      (configuredVersion && (compareSemver(configuredVersion, getSelfVersion()) ?? 0) > 0) ||
      (cache.cached && (compareSemver(cache.cached, getSelfVersion()) ?? 0) > 0);
    // A missing TUI entry is a new registration, not a replacement of the
    // server's unresolved tag. Only known newer versions require carrying
    // that server spec over instead of registering this CLI's exact version.
    const fallbackEntry = newer
      ? (cache.configuredEntry ?? (cache.cached ? pinnedPluginEntry(cache.cached) : undefined))
      : undefined;
    return { ...policy, installedVersion, fallbackEntry };
  }

  hasTuiPluginEntry(): boolean {
    const paths = this.detectConfigPaths();
    if (!paths.tuiConfig) return false;
    const { value } = readJsoncFile(paths.tuiConfig);
    return configRegistersAft(value, this.configGeneration());
  }

  /**
   * Register the TUI sidebar plugin in tui.json(c). Only setup/doctor call
   * this: the plugin itself must never auto-inject the entry at load time,
   * because that silently undoes a user's deliberate removal on every launch.
   *
   * V1 only. OpenCode 2 resolves a TUI plugin from the package's own `tui`
   * entrypoint, so there is nothing to register: the GA CLI (checked against
   * 2.0.14) contains no reference to `tui.json` or `tui.jsonc` at all. Writing
   * the file there left a config the host never reads, which reads to a user
   * like a setup step that did something.
   */
  async ensureTuiPluginEntry(options: PluginVersionPolicy = {}): Promise<PluginEntryResult> {
    const paths = this.detectConfigPaths();
    if (this.configGeneration() === "v2") {
      return {
        ok: true,
        action: "already_present",
        message:
          "OpenCode 2 loads the TUI plugin from its own entrypoint; no TUI config entry needed",
        configPath: paths.tuiConfig ?? paths.configDir,
      };
    }
    if (!paths.tuiConfig) {
      return {
        ok: false,
        action: "error",
        message: "No TUI config path detected",
        configPath: paths.configDir,
      };
    }
    return this.ensureConfigEntry(
      paths.tuiConfig,
      paths.tuiConfigFormat ?? "none",
      "TUI config",
      options,
    );
  }

  tuiPluginEntryApplies(): boolean {
    return this.configGeneration() !== "v2";
  }

  needsTuiPluginEntryUpdate(options: PluginVersionPolicy = {}): boolean {
    // V2 has no TUI config to update: the host loads the plugin from its own
    // entrypoint, so reporting work here would make doctor offer a repair that
    // writes a file OpenCode 2 never reads.
    if (this.configGeneration() === "v2") return false;
    const paths = this.detectConfigPaths();
    return paths.tuiConfig
      ? this.configEntryNeedsUpdate(paths.tuiConfig, paths.tuiConfigFormat ?? "none", options)
      : true;
  }

  private ensureConfigEntry(
    configPath: string,
    format: HarnessConfigPaths["harnessConfigFormat"],
    label: string,
    policy: PluginVersionPolicy = {},
  ): PluginEntryResult {
    const generation = this.configGeneration();
    const key = openCodePluginKey(generation);
    policy = this.doctorVersionPolicy(policy);
    const initialEntry = policy.fallbackEntry ?? PLUGIN_ENTRY;
    if (format === "none") {
      const failed = this.tryWrite(configPath, () =>
        writeJsoncFile(configPath, { [key]: [initialEntry] }, "json"),
      );
      if (failed) return failed;
      return {
        ok: true,
        action: "added",
        message: `Created ${configPath} and added ${initialEntry} under \`${key}\` (${label})`,
        configPath,
      };
    }

    const { value, error } = readJsoncFile(configPath);
    if (error || !value) {
      return {
        ok: false,
        action: "error",
        message: `Could not parse ${configPath}: ${error ?? "unknown error"}`,
        configPath,
      };
    }

    const update = ensurePinnedPluginConfig(
      value,
      getSelfVersion(),
      pathPointsToOurPlugin,
      generation,
      policy,
    );
    const preserved =
      policy.doctor &&
      preserveDoctorPluginEntry(
        getSelfVersion(),
        update.entry,
        doctorInstalledVersion(this.getPluginCacheInfo()),
      );
    const notice = preserved
      ? doctorNoDowngradeMessage(
          getSelfVersion(),
          update.entry,
          doctorInstalledVersion(this.getPluginCacheInfo()),
        )
      : "";
    if (!update.changed) {
      return {
        ok: true,
        action: "already_present",
        message:
          notice ||
          `${update.entry} is already registered under \`${update.key}\` in ${configPath}`,
        configPath,
      };
    }

    const failed = this.tryWrite(configPath, () => writeJsoncFile(configPath, value, format));
    if (failed) return failed;
    return {
      ok: true,
      action: update.action,
      message: `${update.action === "added" ? "Added" : "Updated"} ${update.entry} under \`${update.key}\` in ${configPath} (${label})${notice ? `. ${notice}` : ""}`,
      configPath,
    };
  }

  /**
   * Whether OpenCode 2's built-in shell tool plugin is removed in the server
   * config. `not_applicable` on any host that is not known to be OpenCode 2:
   * OpenCode 1 has no such plugin, and an unresolved generation must not be
   * guessed at.
   */
  hostShellState(): "disabled" | "enabled" | "not_applicable" {
    return this.hostToolState("shell");
  }

  hostToolState(hostTool: OpenCodeHostTool): "disabled" | "enabled" | "not_applicable" {
    if (this.configGeneration() !== "v2") return "not_applicable";
    const { value } = readJsoncFile(this.detectConfigPaths().harnessConfig);
    return hostToolPluginDisabled(value, hostTool) ? "disabled" : "enabled";
  }

  /** Whether the user AFT config leaves AFT's bash registered and runnable in OpenCode. */
  aftBashEnabled(): boolean {
    return this.aftHostReplacementEnabled("shell");
  }

  aftHostReplacementEnabled(hostTool: OpenCodeHostTool): boolean {
    const { value, error } = readJsoncFile(this.detectConfigPaths().aftConfig);
    // The plugin registers no tools while its settings file cannot be read, so
    // there is nothing to put in place of the host's tool.
    if (error) return false;
    return aftHostReplacementEnabled(value as Record<string, unknown> | null, hostTool);
  }

  /**
   * Add (`disabled: true`) or remove the `-opencode.tool.shell` entry in the
   * OpenCode 2 server config. Idempotent; refuses on any other generation.
   */
  setHostShellDisabled(disabled: boolean): PluginEntryResult {
    return this.setHostToolDisabled("shell", disabled);
  }

  /** Remove or restore a built-in OpenCode 2 plugin, not merely its tool definition. */
  setHostToolDisabled(hostTool: OpenCodeHostTool, disabled: boolean): PluginEntryResult {
    const { disableEntry, aftTool } = OPENCODE_HOST_TOOLS[hostTool];
    const configPath = this.detectConfigPaths().harnessConfig;
    const format = this.detectConfigPaths().harnessConfigFormat;
    if (this.configGeneration() !== "v2") {
      return {
        ok: false,
        action: "error",
        message: `only OpenCode 2 has a built-in ${hostTool} tool plugin to disable`,
        configPath,
      };
    }
    if (format === "none") {
      if (!disabled) {
        return { ok: true, action: "already_present", message: "no config to change", configPath };
      }
      const failed = this.tryWrite(configPath, () =>
        writeJsoncFile(configPath, { plugins: [disableEntry] }, "json"),
      );
      if (failed) return failed;
      return {
        ok: true,
        action: "added",
        message: `Created ${configPath} with ${disableEntry} under \`plugins\``,
        configPath,
      };
    }
    const { value, error } = readJsoncFile(configPath);
    if (error || !value) {
      return {
        ok: false,
        action: "error",
        message: `Could not parse ${configPath}: ${error ?? "unknown error"}`,
        configPath,
      };
    }
    const { changed } = setHostToolPluginDisabled(value, hostTool, disabled);
    if (!changed) {
      return {
        ok: true,
        action: "already_present",
        message: disabled
          ? `${disableEntry} is already set in ${configPath}`
          : `${disableEntry} is not set in ${configPath}`,
        configPath,
      };
    }
    const failed = this.tryWrite(configPath, () => writeJsoncFile(configPath, value, format));
    if (failed) return failed;
    return {
      ok: true,
      action: disabled ? "added" : "updated",
      message: disabled
        ? `Added ${disableEntry} under \`plugins\` in ${configPath}: OpenCode's own ${hostTool} tool is disabled, so agents use AFT's ${aftTool}`
        : `Removed ${disableEntry} from ${configPath}: OpenCode's own ${hostTool} tool is enabled again`,
      configPath,
    };
  }

  /**
   * Run a config write, turning a filesystem failure into an error result.
   * A host installed with `sudo npm i -g` can leave its config directory owned
   * by root; setup and doctor must report that with the fix, not crash.
   */
  private tryWrite(configPath: string, write: () => void): PluginEntryResult | null {
    try {
      write();
      return null;
    } catch (error) {
      return { ok: false, action: "error", message: formatFsError(error, configPath), configPath };
    }
  }

  private configEntryNeedsUpdate(
    configPath: string,
    format: HarnessConfigPaths["harnessConfigFormat"],
    policy: PluginVersionPolicy = {},
  ): boolean {
    if (format === "none") return true;
    const { value, error } = readJsoncFile(configPath);
    if (error || !value) return false;
    return pluginConfigNeedsUpdate(
      value,
      getSelfVersion(),
      pathPointsToOurPlugin,
      this.configGeneration(),
      this.doctorVersionPolicy(policy),
    );
  }

  getPluginCacheInfo(): PluginCacheInfo {
    const configPath = this.detectConfigPaths().harnessConfig;
    const { value } = readJsoncFile(configPath);
    const entries = openCodePluginReadKeys(this.configGeneration())
      .flatMap((key) => (Array.isArray(value?.[key]) ? (value[key] as unknown[]) : []))
      .map(pluginEntryPackage);
    const configuredEntry = entries.find(isAftNpmEntry);
    if (!configuredEntry) {
      const localEntry = entries.find((entry) => entry !== null && pathPointsToOurPlugin(entry));
      const localPath = localEntry ? pathFromEntry(localEntry) : null;
      const local = localPath
        ? discoverLocalOpenCodePlugin(localPath, getSelfVersion())
        : undefined;
      if (local) return local;
    }
    return discoverOpenCodePluginCache(
      getOpenCodeCacheDir(),
      configuredEntry ?? PLUGIN_ENTRY,
      this.configGeneration(),
      getSelfVersion(),
      configuredEntry,
    );
  }

  getStorageDir(): string {
    return getCortexKitStorageRoot();
  }

  getLogFile(): string {
    return resolveAftLogPath("aft-plugin.log");
  }

  getInstallHint(): string {
    return "Install OpenCode: https://opencode.ai/docs/install";
  }

  async clearPluginCache(force: boolean): Promise<{
    action:
      | "cleared"
      | "legacy_path_cleared"
      | "up_to_date"
      | "not_found"
      | "not_applicable"
      | "error";
    path: string;
    cached?: string;
    latest?: string;
    error?: string;
    legacy_path_cleared?: string;
  }> {
    const info = this.getPluginCacheInfo();
    if (info.local) return { action: "not_applicable", path: info.path };
    const clearLegacy = force ? clearLegacyOpenCodePluginCache(info.path) : { clearedPath: null };
    if (clearLegacy.error) {
      return {
        action: "error",
        path: info.path,
        error: `Could not clear legacy OpenCode cache: ${clearLegacy.error}`,
        ...(clearLegacy.clearedPath ? { legacy_path_cleared: clearLegacy.clearedPath } : {}),
      };
    }
    if (!info.exists) {
      return clearLegacy.clearedPath
        ? {
            action: "legacy_path_cleared",
            path: clearLegacy.clearedPath,
            legacy_path_cleared: clearLegacy.clearedPath,
          }
        : { action: "not_found", path: info.path };
    }
    if (!force && info.cached && info.cached === info.cliVersion) {
      return {
        action: "up_to_date",
        path: info.path,
        cached: info.cached,
        latest: info.cliVersion,
      };
    }
    try {
      rmSync(info.path, { recursive: true, force: true });
      return {
        action: "cleared",
        path: info.path,
        cached: info.cached,
        latest: info.cliVersion,
        ...(clearLegacy.clearedPath ? { legacy_path_cleared: clearLegacy.clearedPath } : {}),
      };
    } catch (error) {
      return {
        action: "error",
        path: info.path,
        cached: info.cached,
        latest: info.cliVersion,
        error: error instanceof Error ? error.message : String(error),
      };
    }
  }

  /** Exposed for diagnostic reporting — harness-specific side data. */
  getOpenCodeCacheDir(): string {
    return getOpenCodeCacheDir();
  }

  /** For doctor: directory size helpers for each storage subtree. */
  describeStorageSubtrees(): Record<string, number> {
    const storage = this.getStorageDir();
    return {
      index: dirSize(join(storage, "index")),
      semantic: dirSize(join(storage, "semantic")),
      backups: dirSize(join(storage, "backups")),
      url_cache: dirSize(join(storage, "url_cache")),
      onnxruntime: dirSize(join(storage, "onnxruntime")),
      logs: dirSize(join(storage, "logs")),
    };
  }
}
