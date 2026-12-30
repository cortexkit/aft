import {
  accessSync,
  closeSync,
  constants,
  existsSync,
  openSync,
  readSync,
  statSync,
} from "node:fs";
import { join } from "node:path";
import {
  isOrtAutoDownloadSupported,
  isPinnedOnnxRuntimeLibrary,
  probePluginRetirement,
  resolveCortexKitProjectConfigPath,
} from "@cortexkit/aft-bridge";

import type { HarnessAdapter } from "../adapters/types.js";
import {
  describePluginEntry,
  doctorNoDowngradeMessage,
  pinnedPluginEntry,
  preserveDoctorPluginEntry,
} from "../setup/opencode-config.js";
import { type BinaryCacheInfo, getBinaryCacheInfo } from "./binary-cache.js";
import { probeAftBinary } from "./binary-probe.js";
import { type BuildBreakerSuspension, readBuildBreakerSuspensions } from "./build-breaker.js";
import { CLI } from "./cli.js";
import { CLI_VERSION_CACHED_LABEL, describeCliBinary } from "./doctor-labels.js";
import { readJsoncFile } from "./jsonc.js";
import type { LegacyPartitionDuplicationSummary } from "./legacy-storage.js";
import { summarizeLegacyPartitionDuplication } from "./legacy-storage.js";
import { getLspCacheReport, type LspCacheReport } from "./lsp-cache.js";
import {
  detectOrtVersion,
  findCachedOnnxRuntime,
  findIgnoredWindowsSystemOnnxRuntime,
  getManualInstallHint,
  getOnnxLibraryName,
  inspectSystemOnnxRuntime,
  isOrtVersionCompatible,
  ONNX_RUNTIME_VERSION,
  REQUIRED_ORT_MAJOR,
  REQUIRED_ORT_MIN_MINOR,
} from "./onnx.js";
import { describePluginVersion, doctorInstalledVersion } from "./opencode-plugin-cache.js";
import {
  evaluatePluginLoad,
  type PluginLoadBlockerCode,
  type PluginLoadEvaluation,
} from "./plugin-load.js";
import { sanitizeValue } from "./sanitize.js";
import { getSelfVersion } from "./self-version.js";
import { compareSemver } from "./semver.js";

const ONNX_CACHE_PIN_MISMATCH = `ONNX Runtime in AFT's cache doesn't match the pinned ${ONNX_RUNTIME_VERSION} build; AFT won't load it.`;
const ONNX_CACHE_PIN_REMEDIATION = `Run: ${CLI} doctor --fix`;
export const ONNX_CACHE_PIN_WARNING = `${ONNX_CACHE_PIN_MISMATCH} ${ONNX_CACHE_PIN_REMEDIATION}`;
const ONNX_MANAGED_REMEDIATION = `Run \`${CLI} doctor --fix\` to download the AFT-managed ONNX Runtime.`;
const SUBC_SYSTEM_ONNX_MESSAGE = (library: string) =>
  `ONNX Runtime is installed at ${library}, but AFT running under CortexKit won't load it unless ORT_DYLIB_PATH names it when AFT starts.`;
const SUBC_SYSTEM_ONNX_REMEDIATION = (library: string) =>
  `Set ORT_DYLIB_PATH to ${library} in AFT's launch environment, then restart AFT.`;

export interface DiagnosticReport {
  timestamp: string;
  platform: string;
  arch: string;
  nodeVersion: string;
  cliVersion: string;
  binaryVersion: string | null;
  binaryPath?: string | null;
  harnesses: HarnessDiagnostic[];
  binaryCache: BinaryCacheInfo;
  /** LSP package and binary caches populated by plugin auto-install. */
  lspCache: LspCacheReport;
  /** Active durable build-breaker suspensions, grouped by their stored project root. */
  buildBreakerSuspensions?: BuildBreakerSuspension[];
}

export type DiagnosticIssueSeverity = "high" | "medium" | "low" | "info";

export interface DiagnosticIssue {
  code:
    | "binary_missing"
    | "host_missing"
    | "plugin_missing"
    | "config_parse_error"
    | "plugin_cli_version_skew"
    | "onnx_missing"
    | "onnx_incompatible"
    | PluginLoadBlockerCode;
  severity: DiagnosticIssueSeverity;
  scope: string;
  message: string;
  remediation: string;
}

export interface HarnessDiagnostic {
  kind: string;
  displayName: string;
  hostInstalled: boolean;
  hostVersion: string | null;
  pluginRegistered: boolean;
  configPaths: ReturnType<HarnessAdapter["detectConfigPaths"]>;
  aftConfig: {
    exists: boolean;
    parseError?: string;
    enabled: boolean;
    enabledSource?: string;
    flags: Record<string, unknown>;
  };
  pluginCache: ReturnType<HarnessAdapter["getPluginCacheInfo"]>;
  storageDir: {
    path: string;
    /** True when the storage directory is present on disk. */
    exists: boolean;
    /** True when the directory exists and is readable + writable. */
    accessible: boolean;
    sizesByKey: Record<string, number>;
    cacheRoot?: string;
    legacyDuplication?: LegacyPartitionDuplicationSummary;
  };
  onnxRuntime: {
    required: boolean;
    systemPath: string | null;
    systemVersion: string | null;
    systemCompatible: boolean | null;
    ignoredSystemPath?: string | null;
    ignoredSystemReason?: string | null;
    cachedPath: string | null;
    cachedVersion: string | null;
    cachedCompatible: boolean | null;
    cachedPinMismatch?: boolean;
    platform: string;
    installHint: string;
    /**
     * True when AFT downloads and manages the runtime itself on this
     * platform/arch. Where it is false there is no published build AFT can
     * fetch, and installing by hand is the only route.
     */
    autoDownloadable: boolean;
    requirement: string;
  };
  logFile: {
    path: string;
    exists: boolean;
    sizeKb: number;
  };
  /**
   * What the plugin will do with this config at startup: the conditions that
   * stop it from loading at all, and the effective semantic backend. Optional
   * so hand-built reports (tests, older callers) still type-check.
   */
  pluginLoad?: PluginLoadEvaluation;
  /** The configured service is reachable but no longer accepts this plugin. */
  subcPluginRetired?: boolean;
}

export async function collectDiagnostics(adapters: HarnessAdapter[]): Promise<DiagnosticReport> {
  const cliVersion = getSelfVersion();
  const binaryProbe = probeAftBinary(cliVersion);
  const binaryVersion = binaryProbe.version;

  const harnesses: HarnessDiagnostic[] = [];
  for (const adapter of adapters) {
    harnesses.push(await diagnoseHarness(adapter));
  }

  return {
    timestamp: new Date().toISOString(),
    platform: process.platform,
    arch: process.arch,
    nodeVersion: process.version,
    cliVersion,
    binaryVersion,
    binaryPath: binaryProbe.path,
    harnesses,
    binaryCache: getBinaryCacheInfo(cliVersion),
    lspCache: getLspCacheReport(),
    buildBreakerSuspensions: harnesses[0]
      ? readBuildBreakerSuspensions(harnesses[0].storageDir.path)
      : [],
  };
}

async function diagnoseHarness(adapter: HarnessAdapter): Promise<HarnessDiagnostic> {
  const configPaths = adapter.detectConfigPaths();
  const aftConfigRead = readJsoncFile(configPaths.aftConfig);
  const aftFlags = (sanitizeValue(aftConfigRead.value ?? {}) as Record<string, unknown>) ?? {};
  const projectConfigPath = resolveCortexKitProjectConfigPath(process.cwd());
  const projectConfigRead = readJsoncFile(projectConfigPath);
  const userEnabled = typeof aftFlags.enabled === "boolean" ? aftFlags.enabled : undefined;
  const projectEnabled =
    typeof projectConfigRead.value?.enabled === "boolean"
      ? projectConfigRead.value.enabled
      : undefined;
  const aftEnabled = projectEnabled ?? userEnabled ?? true;
  const aftEnabledSource =
    projectEnabled !== undefined
      ? projectConfigPath
      : userEnabled !== undefined
        ? configPaths.aftConfig
        : undefined;
  const storage = adapter.getStorageDir();
  const logPath = adapter.getLogFile();
  const pluginCache = adapter.getPluginCacheInfo();

  // Check if the storage directory exists and is accessible. We do NOT create
  // it here — the doctor command is a diagnostic tool and should not mutate
  // filesystem state. The bridge creates it lazily on first tool call.
  const storageAccessible = (() => {
    if (!existsSync(storage)) return false;
    try {
      accessSync(storage, constants.R_OK | constants.W_OK);
      return true;
    } catch {
      return false;
    }
  })();

  const describeStorage =
    "describeStorageSubtrees" in adapter &&
    typeof (adapter as unknown as { describeStorageSubtrees: () => Record<string, number> })
      .describeStorageSubtrees === "function"
      ? (
          adapter as unknown as { describeStorageSubtrees: () => Record<string, number> }
        ).describeStorageSubtrees()
      : {};
  const legacyDuplication = summarizeLegacyPartitionDuplication(storage);

  // ONNX Runtime is needed only when the semantic index is on AND the
  // effective backend is the local one; a remote embedding backend
  // (openai_compatible, ollama, ...) downloads nothing.
  const pluginLoad = evaluatePluginLoad({
    userConfigPath: configPaths.aftConfig,
    projectDirectory: process.cwd(),
    harness: adapter.kind === "opencode" ? "opencode" : "pi",
  });
  const semanticEnabled = aftEnabled && pluginLoad.onnxRequired;

  const systemInspection = inspectSystemOnnxRuntime();
  const systemOrtDir = systemInspection.path;
  const ignoredWindowsOrtDir = systemOrtDir ? null : findIgnoredWindowsSystemOnnxRuntime();
  // An unloadable system runtime is reported even when another candidate or
  // the managed runtime is used, so the broken copy stays visible.
  const ignoredSystem =
    systemInspection.ignored ??
    (ignoredWindowsOrtDir
      ? {
          path: ignoredWindowsOrtDir,
          reason: "version unreadable (Windows system copy) — ignored",
        }
      : null);
  const cachedOrtDir = findCachedOnnxRuntime(storage);
  const systemVersion = systemOrtDir ? detectOrtVersion(systemOrtDir) : null;
  const cachedVersion = cachedOrtDir ? detectOrtVersion(cachedOrtDir) : null;
  const cachedVersionCompatible = cachedVersion ? isOrtVersionCompatible(cachedVersion) : null;
  const cachedPinMismatch =
    cachedOrtDir !== null &&
    !(await isPinnedOnnxRuntimeLibrary(join(cachedOrtDir, getOnnxLibraryName())));
  const hostInstalled = adapter.isInstalled();
  const pluginRegistered = adapter.hasPluginEntry();
  const subcPluginRetired = Boolean(
    hostInstalled &&
      pluginRegistered &&
      pluginLoad.blockers.length === 0 &&
      pluginLoad.subcConnectionPath &&
      (await probePluginRetirement(
        pluginLoad.subcConnectionPath,
        process.cwd(),
        adapter.kind === "opencode" ? "opencode" : "pi",
      )),
  );

  return {
    kind: adapter.kind,
    displayName: adapter.displayName,
    hostInstalled,
    hostVersion: adapter.getHostVersion(),
    pluginRegistered,
    ...(subcPluginRetired ? { subcPluginRetired } : {}),
    configPaths,
    aftConfig: {
      exists: existsSync(configPaths.aftConfig),
      ...(aftConfigRead.error ? { parseError: aftConfigRead.error } : {}),
      enabled: aftEnabled,
      ...(aftEnabledSource ? { enabledSource: aftEnabledSource } : {}),
      flags: aftFlags,
    },
    pluginCache,
    storageDir: {
      path: storage,
      exists: existsSync(storage),
      accessible: storageAccessible,
      sizesByKey: describeStorage,
      ...(pluginLoad.cacheDir ? { cacheRoot: join(pluginLoad.cacheDir, "aft") } : {}),
      ...(legacyDuplication.totalPartitions > 0 ? { legacyDuplication } : {}),
    },
    onnxRuntime: {
      required: semanticEnabled,
      systemPath: systemOrtDir,
      systemVersion,
      systemCompatible: systemVersion ? isOrtVersionCompatible(systemVersion) : null,
      ignoredSystemPath: ignoredSystem?.path ?? null,
      ignoredSystemReason: ignoredSystem?.reason ?? null,
      cachedPath: cachedOrtDir,
      cachedVersion,
      cachedCompatible: cachedPinMismatch ? false : cachedVersionCompatible,
      ...(cachedPinMismatch ? { cachedPinMismatch } : {}),
      platform: `${process.platform}-${process.arch}`,
      installHint: getManualInstallHint(),
      autoDownloadable: isOrtAutoDownloadSupported(),
      requirement: `>=${REQUIRED_ORT_MAJOR}.${REQUIRED_ORT_MIN_MINOR}`,
    },
    logFile: {
      path: logPath,
      exists: existsSync(logPath),
      sizeKb: existsSync(logPath) ? Math.round(statSync(logPath).size / 1024) : 0,
    },
    pluginLoad,
  };
}

export function subcSystemOnnxIssue(harness: HarnessDiagnostic): DiagnosticIssue | null {
  const runtime = harness.onnxRuntime;
  if (
    !harness.pluginLoad?.usesSubc ||
    harness.subcPluginRetired ||
    !harness.aftConfig.enabled ||
    !runtime.required ||
    !runtime.systemPath ||
    runtime.cachedPath
  ) {
    return null;
  }
  // Finding a system library doesn't prove AFT was started with ORT_DYLIB_PATH.
  const library = join(runtime.systemPath, getOnnxLibraryName());
  return {
    code: "onnx_missing",
    severity: "medium",
    scope: harness.displayName,
    message: SUBC_SYSTEM_ONNX_MESSAGE(library),
    remediation: runtime.autoDownloadable
      ? ONNX_MANAGED_REMEDIATION
      : SUBC_SYSTEM_ONNX_REMEDIATION(library),
  };
}

export function renderDiagnosticsMarkdown(report: DiagnosticReport): string {
  const lines: string[] = [];
  lines.push(`- Timestamp: ${report.timestamp}`);
  lines.push(`- AFT CLI: v${report.cliVersion}`);
  lines.push(`- ${describeCliBinary(report.binaryVersion, report.binaryPath)}`);
  lines.push(`- OS: ${report.platform} ${report.arch}`);
  lines.push(`- Node: ${report.nodeVersion}`);

  const issues = collectDiagnosticIssues(report);
  if (issues.length > 0) {
    lines.push("");
    lines.push("### Issues found");
    for (const issue of issues) {
      lines.push(
        `- **${issue.severity.toUpperCase()}** ${issue.scope}: ${issue.message} Remediation: ${issue.remediation}`,
      );
    }
  }

  for (const h of report.harnesses) {
    lines.push("");
    lines.push(`### ${h.displayName}`);
    // Always render host version on its own line so its absence is explicit
    // ("unknown" rather than silently omitted). Triage tip: if hostInstalled
    // is true but hostVersion is unknown, the host's `--version` flag failed
    // — file an issue with the harness logs, not aft logs.
    lines.push(`- Host installed: ${h.hostInstalled}`);
    lines.push(`- Host version: ${h.hostVersion ?? "unknown"}`);
    lines.push(`- Plugin registered: ${h.pluginRegistered}`);
    lines.push(`- Plugin version: ${describePluginVersion(h.pluginCache)}`);
    lines.push(
      `- AFT enabled: ${h.aftConfig.enabled}${h.aftConfig.enabledSource ? ` (from ${h.aftConfig.enabledSource})` : ""}`,
    );
    lines.push(`- AFT config parse error: ${h.aftConfig.parseError ?? "none"}`);
    lines.push("");
    lines.push("#### Config paths");
    lines.push("```json");
    lines.push(JSON.stringify(h.configPaths, null, 2));
    lines.push("```");
    lines.push("");
    lines.push("#### AFT flags");
    lines.push("```json");
    lines.push(JSON.stringify(h.aftConfig.flags, null, 2));
    lines.push("```");
    lines.push("");
    lines.push("#### Plugin cache");
    lines.push("```json");
    lines.push(JSON.stringify(h.pluginCache, null, 2));
    lines.push("```");
    lines.push("");
    lines.push("#### Storage");
    lines.push("```json");
    lines.push(JSON.stringify(h.storageDir, null, 2));
    lines.push("```");
    lines.push("");
    lines.push("#### ONNX Runtime");
    lines.push("```json");
    lines.push(JSON.stringify(h.onnxRuntime, null, 2));
    lines.push("```");
    lines.push("");
    lines.push(`#### Log file`);
    lines.push(
      `\`${h.logFile.path}\` (${h.logFile.exists ? `${h.logFile.sizeKb} KB` : "missing"})`,
    );
  }

  lines.push("");
  lines.push("### Binary cache");
  lines.push("```json");
  const { activeVersion, ...cacheInventory } = report.binaryCache;
  lines.push(
    JSON.stringify({ ...cacheInventory, [CLI_VERSION_CACHED_LABEL]: activeVersion }, null, 2),
  );
  lines.push("```");

  lines.push("");
  lines.push("### LSP cache");
  lines.push("```json");
  lines.push(JSON.stringify(report.lspCache, null, 2));
  lines.push("```");
  return lines.join("\n");
}

function normalizeVersion(version: string): string {
  return version.trim().replace(/^v/, "");
}

function compareLooseSemver(a: string, b: string): number {
  const aParts = normalizeVersion(a)
    .split(/[.-]/)
    .slice(0, 3)
    .map((part) => Number.parseInt(part, 10));
  const bParts = normalizeVersion(b)
    .split(/[.-]/)
    .slice(0, 3)
    .map((part) => Number.parseInt(part, 10));
  for (let i = 0; i < 3; i += 1) {
    const av = Number.isFinite(aParts[i]) ? aParts[i] : 0;
    const bv = Number.isFinite(bParts[i]) ? bParts[i] : 0;
    if (av !== bv) return av - bv;
  }
  return 0;
}

function pluginPackageNameForHarness(kind: string): string {
  if (kind === "pi" || kind === "omp") return "@cortexkit/aft-pi";
  return "@cortexkit/aft-opencode";
}

/**
 * The OpenCode entry `doctor --fix` would rewrite: the configured npm entry
 * when it is anything other than this CLI's exact pin, otherwise null.
 */
function openCodeEntryToPin(harness: HarnessDiagnostic, cliVersion: string): string | null {
  if (harness.kind !== "opencode") return null;
  const entry = harness.pluginCache.configuredEntry;
  if (
    preserveDoctorPluginEntry(
      normalizeVersion(cliVersion),
      entry,
      doctorInstalledVersion(harness.pluginCache),
    )
  )
    return null;
  return entry && entry !== pinnedPluginEntry(normalizeVersion(cliVersion)) ? entry : null;
}

/**
 * How to bring the plugin to this CLI's version. Every harness gets an exact
 * version, never `@latest`: the plugin, the CLI and the binary must match, and
 * for OpenCode the text names exactly what `doctor --fix` does (it pins the
 * entry to this CLI's version and reinstalls the plugin package).
 */
function pluginVersionSkewRemediation(
  harness: HarnessDiagnostic,
  cliVersion: string,
  older: boolean,
): string {
  const version = normalizeVersion(cliVersion);
  const change = `${older ? "update" : "switch"} the plugin to ${version}`;
  if (harness.kind === "pi") {
    return `Run \`pi install npm:${pluginPackageNameForHarness(harness.kind)}@${version}\` to ${change}.`;
  }
  if (harness.kind === "omp") {
    return `In ${harness.displayName}, ${change} (\`${pluginPackageNameForHarness(harness.kind)}@${version}\`), the version of this CLI.`;
  }
  const entry = openCodeEntryToPin(harness, cliVersion);
  return entry
    ? `Run \`${CLI} doctor --fix\` to pin the plugin entry to ${pinnedPluginEntry(version)} and ${change}.`
    : `Run \`${CLI} doctor --fix\` to ${change}.`;
}

function pluginVersionSkewIssue(
  harness: HarnessDiagnostic,
  cliVersion: string,
): DiagnosticIssue | null {
  if (harness.pluginCache.local) return null;
  if (
    harness.kind === "opencode" &&
    preserveDoctorPluginEntry(
      normalizeVersion(cliVersion),
      harness.pluginCache.configuredEntry,
      doctorInstalledVersion(harness.pluginCache),
    )
  ) {
    return {
      code: "plugin_cli_version_skew",
      severity: "info",
      scope: harness.displayName,
      message: doctorNoDowngradeMessage(
        normalizeVersion(cliVersion),
        harness.pluginCache.configuredEntry,
        doctorInstalledVersion(harness.pluginCache),
      ),
      remediation: "",
    };
  }
  const pluginVersion = harness.pluginCache.cached;
  if (!pluginVersion) return null;
  if (normalizeVersion(pluginVersion) === normalizeVersion(cliVersion)) return null;

  const older =
    (compareSemver(normalizeVersion(pluginVersion), normalizeVersion(cliVersion)) ??
      compareLooseSemver(pluginVersion, cliVersion)) < 0;
  const skew = older
    ? `Plugin version (${pluginVersion}) is older than CLI (${cliVersion}). New binary cache won't be used until you update the plugin.`
    : `Plugin version (${pluginVersion}) does not match CLI (${cliVersion}). New binary cache may not be used until the plugin and CLI match.`;
  // An OpenCode entry that is not pinned to this CLI is the same problem with
  // the same fix, so it is described here rather than reported separately.
  const entry = openCodeEntryToPin(harness, cliVersion);
  return {
    code: "plugin_cli_version_skew",
    severity: "high",
    scope: harness.displayName,
    message: entry ? `${skew} The plugin entry ${entry} ${describePluginEntry(entry)}.` : skew,
    remediation: pluginVersionSkewRemediation(harness, cliVersion, older),
  };
}

/**
 * The plugin/CLI version-skew issue for one harness, or null when there is
 * none. Doctor prints it in the harness section as well as under "Issues
 * found", so both places carry the same text.
 */
export function pluginVersionSkewFor(
  report: DiagnosticReport,
  harness: HarnessDiagnostic,
): DiagnosticIssue | null {
  if (!harness.hostInstalled || !harness.aftConfig.enabled) return null;
  return pluginVersionSkewIssue(harness, report.cliVersion);
}

export function collectDiagnosticIssues(report: DiagnosticReport): DiagnosticIssue[] {
  const issues: DiagnosticIssue[] = [];

  const hasEnabledHarness = report.harnesses.some((h) => h.hostInstalled && h.aftConfig.enabled);
  const hasMatchingEnabledPlugin = report.harnesses.some(
    (h) =>
      h.pluginRegistered &&
      h.aftConfig.enabled &&
      h.pluginCache.cached &&
      normalizeVersion(h.pluginCache.cached) === normalizeVersion(report.cliVersion),
  );
  if (!report.binaryVersion && hasEnabledHarness) {
    issues.push({
      code: "binary_missing",
      severity: hasMatchingEnabledPlugin ? "info" : "high",
      scope: "AFT binary",
      message: hasMatchingEnabledPlugin
        ? `No aft binary matching CLI ${report.cliVersion} was detected; it will self-install when the next AFT-enabled session starts.`
        : `No aft binary matching CLI ${report.cliVersion} was detected.`,
      remediation: hasMatchingEnabledPlugin
        ? `Start an AFT-enabled session to install the matching binary automatically, or run \`${CLI} doctor --fix\`.`
        : `Run \`${CLI} doctor --fix\` to download the matching binary, or start an AFT-enabled session to trigger plugin-side install.`,
    });
  }

  for (const h of report.harnesses) {
    if (!h.hostInstalled) {
      issues.push({
        code: "host_missing",
        severity: "high",
        scope: h.displayName,
        message: "Host CLI is not installed or is not on PATH.",
        remediation: `Install ${h.displayName} and rerun \`${CLI} doctor\`.`,
      });
      continue;
    }

    if (!h.pluginRegistered) {
      issues.push({
        code: "plugin_missing",
        severity: "medium",
        scope: h.displayName,
        message: "AFT plugin is not registered with this harness.",
        remediation: `Run \`${CLI} setup\` or \`${CLI} doctor --fix\` to register the plugin.`,
      });
    }

    // Config conditions that put the plugin in its config error state
    // (rejected keys, a file that does not parse, a missing subc connection
    // file): the tools register but every call fails. They are HIGH: the host
    // starts either way, and only a tool call would otherwise reveal them.
    for (const blocker of h.pluginLoad?.blockers ?? []) {
      issues.push({
        code: blocker.code,
        severity: "high",
        scope: h.displayName,
        message: blocker.message,
        remediation: blocker.remediation,
      });
    }

    if (h.aftConfig.parseError && !h.pluginLoad) {
      issues.push({
        code: "config_parse_error",
        severity: "high",
        scope: h.displayName,
        message: `AFT config parse error: ${h.aftConfig.parseError}`,
        remediation: `Fix JSON/JSONC syntax in ${h.configPaths.aftConfig}.`,
      });
    }

    const skewIssue = pluginVersionSkewFor(report, h);
    if (skewIssue) issues.push(skewIssue);

    if (h.aftConfig.enabled && h.onnxRuntime.required) {
      const subcSystem = subcSystemOnnxIssue(h);
      if (subcSystem) {
        issues.push(subcSystem);
      } else if (!h.onnxRuntime.cachedPath && !h.onnxRuntime.systemPath) {
        issues.push({
          code: "onnx_missing",
          severity: "medium",
          scope: h.displayName,
          message: h.onnxRuntime.ignoredSystemPath
            ? `ONNX Runtime at ${h.onnxRuntime.ignoredSystemPath} was skipped (${h.onnxRuntime.ignoredSystemReason}); no compatible runtime was detected.`
            : "ONNX Runtime is required for semantic search but was not detected.",
          // Only send the user to a manual install where AFT has nothing to
          // download for them. On a platform AFT fetches the runtime for,
          // `doctor --fix` is the whole remediation, and offering a manual
          // install beside the sentence that says AFT does it automatically
          // contradicts itself.
          remediation: h.onnxRuntime.autoDownloadable
            ? ONNX_MANAGED_REMEDIATION
            : `Install ONNX Runtime manually (${h.onnxRuntime.installHint}); AFT has no ONNX Runtime download for ${h.onnxRuntime.platform}.`,
        });
      }
      if (h.onnxRuntime.cachedCompatible === false) {
        issues.push({
          code: "onnx_incompatible",
          severity: "medium",
          scope: h.displayName,
          message: h.onnxRuntime.cachedPinMismatch
            ? ONNX_CACHE_PIN_MISMATCH
            : `Cached ONNX Runtime ${h.onnxRuntime.cachedVersion ?? "unknown"} is incompatible (requires ${h.onnxRuntime.requirement}).`,
          remediation: h.onnxRuntime.cachedPinMismatch
            ? ONNX_CACHE_PIN_REMEDIATION
            : `Run \`${CLI} doctor --fix\` to refresh AFT-managed ONNX Runtime state.`,
        });
      }
      if (!subcSystem && h.onnxRuntime.systemCompatible === false) {
        issues.push({
          code: "onnx_incompatible",
          severity: "medium",
          scope: h.displayName,
          message: `System ONNX Runtime ${h.onnxRuntime.systemVersion ?? "unknown"} is incompatible (requires ${h.onnxRuntime.requirement}).`,
          remediation: "Install a compatible ONNX Runtime or let AFT use its managed runtime.",
        });
      }
    }
  }

  return issues;
}

export function findPluginCliVersionSkews(report: DiagnosticReport): DiagnosticIssue[] {
  return collectDiagnosticIssues(report).filter(
    (issue) => issue.code === "plugin_cli_version_skew",
  );
}

export function formatDiagnosticIssuesSection(report: DiagnosticReport): string[] {
  const issues = collectDiagnosticIssues(report);
  if (issues.length === 0) return [];

  const lines = ["--- Issues found ---"];
  for (const issue of issues) {
    lines.push(`[${issue.severity.toUpperCase()}] ${issue.scope}: ${issue.message}`);
    lines.push(`  Remediation: ${issue.remediation}`);
  }
  return lines;
}

/** Utility: read the tail of a log file, best-effort. */
export function tailLogFile(path: string, lines: number): string {
  if (!existsSync(path)) return "";
  if (lines <= 0) return "";
  const chunkSize = 64 * 1024;
  let fd: number | null = null;
  try {
    const size = statSync(path).size;
    fd = openSync(path, "r");
    const chunks: Buffer[] = [];
    let position = size;
    let newlineCount = 0;

    while (position > 0 && newlineCount <= lines) {
      const readLength = Math.min(chunkSize, position);
      position -= readLength;
      const buffer = Buffer.allocUnsafe(readLength);
      const bytesRead = readSync(fd, buffer, 0, readLength, position);
      const chunk = bytesRead === readLength ? buffer : buffer.subarray(0, bytesRead);
      chunks.unshift(chunk);
      for (let i = chunk.length - 1; i >= 0; i -= 1) {
        if (chunk[i] === 10) newlineCount += 1;
      }
    }

    return Buffer.concat(chunks)
      .toString("utf-8")
      .trimEnd()
      .split(/\r?\n/)
      .slice(-lines)
      .join("\n")
      .trim();
  } catch {
    return "";
  } finally {
    if (fd !== null) {
      try {
        closeSync(fd);
      } catch {
        // ignore close errors in best-effort diagnostics
      }
    }
  }
}
