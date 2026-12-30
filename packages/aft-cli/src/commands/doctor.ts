import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
  clearMigrationNotices,
  hasPendingWindowsUserConfigMove,
  NPM_INSTALL_TIMEOUT_MS,
  npmInvocation,
  npmSpawnEnv,
  pluginRetirementNotice,
  type ResolvedNpm,
  resolveCortexKitUserConfigReadPath,
  resolveNpm,
  spawn,
  spawnSync,
  terminateNpmProcessTree,
} from "@cortexkit/aft-bridge";

import { getAllAdapters } from "../adapters/index.js";
import { OpenCodeAdapter } from "../adapters/opencode.js";
import type { HarnessAdapter } from "../adapters/types.js";
import { diskSpaceLines } from "../doctor/disk-space.js";
import {
  type FeatureStatusFinding,
  type GitState,
  renderFeatureStatus,
} from "../doctor/features.js";
import { indexPauseLines } from "../doctor/index-pauses.js";
import { diagnoseOpenCodeLoad } from "../doctor/opencode.js";
import { recentLogLines } from "../doctor/recent-logs.js";
import { type AftResponse, sendAftRequest } from "../lib/aft-bridge.js";
import { getBinaryCacheInfo } from "../lib/binary-cache.js";
import { type BinaryDownloader, cachedBinaryFor, obtainAftBinary } from "../lib/binary-install.js";
import { findAftBinary, missingAftBinaryMessage, probeAftBinary } from "../lib/binary-probe.js";
import { buildRecentAftToolFailuresSectionFromLog } from "../lib/bridge-tool-failures.js";
import {
  DOCTOR_BUILD_BREAKER_RESET_COMMAND,
  formatBuildBreakerSuspension,
  resetBuildBreakerSuspension,
} from "../lib/build-breaker.js";
import { CLI } from "../lib/cli.js";
import { installCliLogger } from "../lib/cli-logger.js";
import {
  type ConfigMigrationTarget,
  configMigrationTargets,
  describeConfigChange,
  diffConfig,
  previewConfigMigration,
  readPlainConfig,
} from "../lib/config-migration.js";
import {
  collectDiagnosticIssues,
  collectDiagnostics,
  type DiagnosticReport,
  findPluginCliVersionSkews,
  formatDiagnosticIssuesSection,
  ONNX_CACHE_PIN_WARNING,
  pluginVersionSkewFor,
  renderDiagnosticsMarkdown,
  tailLogFile,
} from "../lib/diagnostics.js";
import { CLI_VERSION_CACHED_LABEL, describeCliBinary } from "../lib/doctor-labels.js";
import { engineLogFiles } from "../lib/engine-log-files.js";
import {
  explicitHarness,
  loadFeaturePlan,
  type NativeRunner,
  runConfigFix,
  runNative,
  withCliCommands,
} from "../lib/feature-plan.js";
import { formatFsError } from "../lib/fs-errors.js";
import { dirSize, formatBytes } from "../lib/fs-util.js";
import { createGitHubIssue, isGhInstalled, openBrowser } from "../lib/github.js";
import { resolveAdaptersForCommand } from "../lib/harness-select.js";
import { capBodyToGithubLimit, extractRecentErrors } from "../lib/issue-body.js";
import { nativeJsonLaunchError, writeNativeJson } from "../lib/json-output.js";
import {
  AFT_SCHEMA_URL,
  ensureAftSchemaUrl,
  type JsoncFormat,
  readJsoncFile,
} from "../lib/jsonc.js";
import { type ClearResult, clearLspCaches } from "../lib/lsp-cache.js";
import { findOnnxFixCandidates, runOnnxFix } from "../lib/onnx-fix.js";
import { describePluginVersion, doctorInstalledVersion } from "../lib/opencode-plugin-cache.js";
import { getAftBinaryCacheDir } from "../lib/paths.js";
import { confirm, intro, log, note, outro, selectMany, selectOne, text } from "../lib/prompts.js";
import { projectRootsFromValue, sanitizeContent } from "../lib/sanitize.js";
import { getSelfVersion } from "../lib/self-version.js";
import { compareSemver } from "../lib/semver.js";
import { readLogHistory, readSessionLog } from "../lib/session-log.js";
import { listRecentSessions, type RecentSession, truncateTitle } from "../lib/sessions.js";
import {
  checkGhStatus,
  type FeatureSetupDeps,
  type GhStatus,
  runFeatureSetup,
} from "../setup/feature-wizard.js";
import {
  describeOpenCodeHost,
  formatHostGenerations,
  type OpenCodeHostDetection,
} from "../setup/host-generation.js";
import {
  AFT_OPENCODE_PACKAGE,
  doctorNoDowngradeMessage,
  exactPinnedVersion,
  OPENCODE_HOST_TOOL_NAMES,
  OPENCODE_HOST_TOOLS,
  type OpenCodeHostTool,
  pinnedPluginEntry,
  preserveDoctorPluginEntry,
} from "../setup/opencode-config.js";

export type DoctorClearTarget = "plugin-cache" | "lsp-cache" | "binary-cache";

export const DOCTOR_CLEAR_TARGET_OPTIONS: { label: string; value: DoctorClearTarget }[] = [
  {
    label: "Plugin npm cache (~/.cache/opencode/packages/@cortexkit/aft-opencode@latest, etc.)",
    value: "plugin-cache",
  },
  {
    label: "LSP install cache (~/.cache/aft/lsp-packages/, ~/.cache/aft/lsp-binaries/)",
    value: "lsp-cache",
  },
  {
    label: "Old aft binaries (~/.cache/aft/bin/v* — keeps the version matching this CLI)",
    value: "binary-cache",
  },
];

export const DOCTOR_FORCE_CLEAR_TARGETS: DoctorClearTarget[] = ["plugin-cache"];

export interface DoctorOptions {
  clear: boolean;
  fix: boolean;
  force: boolean;
  issue: boolean;
  argv: string[];
  /** Optional adapter override lets tests render doctor output without launching a host. */
  resolveAdapters?: typeof resolveAdaptersForCommand;
  collectDiagnostics?: typeof collectDiagnostics;
  collectRemovalHealth?: typeof collectRemovalHealth;
  detectOpenCodeHost?: () => OpenCodeHostDetection;
  /** Optional ONNX repair override lets tests exercise --fix without a download. */
  applyOnnxFix?: typeof runOnnxFix;
  /** `doctor --reconfigure`: rerun the feature wizard. */
  reconfigure?: boolean;
  /** Native binary runner for doctor diagnostics and config migration (tests stub it). */
  runNative?: NativeRunner;
  /** Overrides for the reconfigure wizard's prompts. */
  features?: FeatureSetupDeps;
  /** Binary downloader for --fix (tests stub it). */
  downloadBinary?: BinaryDownloader;
  /** `npm install` runner for the --fix plugin update (tests stub it). */
  runNpmInstall?: PluginNpmInstaller;
  /** GitHub CLI check for the GitHub read/write report (tests stub it). */
  checkGh?: () => GhStatus;
}

function openCodeAdapter(adapters: HarnessAdapter[]): HarnessAdapter | undefined {
  return adapters.find((adapter) => adapter.kind === "opencode");
}

function detectOpenCodeForCommand(
  adapters: HarnessAdapter[],
  override?: () => OpenCodeHostDetection,
): OpenCodeHostDetection | null {
  const adapter = openCodeAdapter(adapters);
  if (!adapter) return null;
  if (!(adapter instanceof OpenCodeAdapter)) return override ? override() : null;
  const detection = override ? override() : adapter.detectHostGeneration();
  // Config reads and writes pick their key from the generation, so the adapter
  // works from the same detection this command reports.
  adapter.useHostDetection(detection);
  return detection;
}

function refuseAmbiguousOpenCodeWrites(detection: OpenCodeHostDetection | null): boolean {
  if (detection?.status !== "ambiguous") return false;
  log.error(
    "OpenCode: host generation ambiguous (V1, V2); refusing configuration writes until only one generation is selected on PATH.",
  );
  return true;
}

function adapterConfigNeedsUpdate(adapter: HarnessAdapter, tui = false): boolean {
  const method = tui ? "needsTuiPluginEntryUpdate" : "needsPluginEntryUpdate";
  const candidate = adapter as HarnessAdapter &
    Partial<Record<typeof method, (options?: { doctor: boolean }) => boolean>>;
  return candidate[method]?.({ doctor: true }) ?? false;
}

export interface RemovalHealth {
  available: boolean;
  usageWindowDays?: number;
  projectRootsServed?: number;
  sessionsServed?: number;
  projectRootsSource?: string;
  runningBackgroundTasks?: number;
  undoHistorySessions?: number;
  message?: string;
  /**
   * Whether AFT may run git. The same status request that reports removal
   * state carries it, so doctor learns it without a second binary call.
   */
  git?: GitState;
}

export interface CacheClearSummary {
  hadErrors: boolean;
  pluginCache?: {
    cleared: number;
    totalBytes: number;
    errors: number;
  };
  lspCache?: {
    cleared: number;
    totalBytes: number;
    errors: number;
  };
  binaryCache?: {
    cleared: number;
    totalBytes: number;
    errors: number;
  };
}

export interface CacheClearOptions {
  clearLspCaches?: () => ClearResult;
  includePluginBytes?: boolean;
}

/** Build native arguments for `doctor --profile [seconds]` without changing profile semantics. */
export function buildDoctorProfileArgs(argv: string[]): string[] {
  const profileIndex = argv.indexOf("--profile");
  const profileArgs = argv.slice(profileIndex + 1);
  const seconds = profileArgs[0];
  if (seconds && /^\d+$/.test(seconds)) {
    return ["profile", "--seconds", seconds, ...profileArgs.slice(1)];
  }
  return ["profile", ...profileArgs];
}

/** Run the native sampler directly so doctor does not add its normal diagnostics output. */
export function runDoctorProfile(argv: string[]): number {
  const path = "doctor --profile";
  const args = buildDoctorProfileArgs(argv);
  const binary = findAftBinary();
  if (args.includes("--json")) {
    if (!binary) return nativeJsonLaunchError(path, missingAftBinaryMessage(`${CLI} ${path}`));
    const result = spawnSync(binary, args, {
      encoding: "utf8",
      env: process.env,
      maxBuffer: Infinity,
    });
    if (result.error) return nativeJsonLaunchError(path, result.error.message);
    return writeNativeJson(path, {
      stdout: result.stdout,
      stderr: result.stderr,
      status: result.status ?? 1,
    });
  }
  if (!binary) {
    console.error(missingAftBinaryMessage(`${CLI} doctor --profile`));
    return 1;
  }
  const result = spawnSync(binary, args, {
    stdio: "inherit",
    env: process.env,
  });
  if (result.error) {
    console.error(`aft profile failed to start ${binary}: ${result.error.message}`);
    return 1;
  }
  return result.status ?? 1;
}

export async function runDoctor(options: DoctorOptions): Promise<number> {
  if (options.issue) {
    return runIssueFlow(options.argv);
  }
  const featureArgs = options.argv.filter((arg) => arg !== "--reconfigure");
  const featureDeps = { ...options.features, run: options.runNative ?? options.features?.run };
  if (options.reconfigure && featureArgs.includes("--plan")) {
    return runFeatureSetup(featureArgs, featureDeps, "doctor --reconfigure");
  }
  installCliLogger({ verbose: options.argv.includes("--verbose") });
  // Name the command as it was run, flags included, so a `--fix` run is not
  // headed as if it were a plain read-only check.
  intro(doctorCommandLine(options.argv));

  if (options.reconfigure) {
    return runFeatureSetup(featureArgs, featureDeps, "doctor --reconfigure");
  }

  if (options.fix) {
    return runFixFlow(
      options.argv,
      options.detectOpenCodeHost,
      options.resolveAdapters,
      options.collectDiagnostics,
      options.applyOnnxFix,
      options.runNative,
      options.downloadBinary,
      options.runNpmInstall,
    );
  }

  if (options.clear) {
    return runClearFlow(options.argv);
  }

  const resolveAdapters = options.resolveAdapters ?? resolveAdaptersForCommand;
  const adapters = await resolveAdapters(options.argv, {
    allowMulti: false,
    verb: "diagnose",
  });

  const hostDetection = detectOpenCodeForCommand(adapters, options.detectOpenCodeHost);
  const report = await (options.collectDiagnostics ?? collectDiagnostics)(adapters);
  const removalHealth = await (options.collectRemovalHealth ?? collectRemovalHealth)(adapters);
  const opencodeAdapter = openCodeAdapter(adapters);
  const opencodeHarness = report.harnesses.find((harness) => harness.kind === "opencode");
  const opencodeDoctor =
    hostDetection && opencodeAdapter && opencodeHarness
      ? diagnoseOpenCodeLoad({
          detection: hostDetection,
          configPath: opencodeHarness.configPaths.harnessConfig,
          logPath: opencodeHarness.logFile.path,
          pluginCachePath: opencodeHarness.pluginCache.path,
          cachedPluginVersion: doctorInstalledVersion(opencodeHarness.pluginCache),
          expectedPluginEntry: opencodeAdapter.pluginEntryWithVersion,
          acceptExplicitPluginVersion: hostDetection.status === "v1",
        })
      : null;
  const opencodeSkew = opencodeHarness ? pluginVersionSkewFor(report, opencodeHarness) : null;

  log.info(
    `AFT CLI v${report.cliVersion}, ${describeCliBinary(report.binaryVersion, report.binaryPath)}`,
  );
  if (!report.binaryVersion) {
    const hasEnabledRegisteredHarness = report.harnesses.some(
      (h) => h.pluginRegistered && h.aftConfig.enabled,
    );
    const hasRegisteredHarness = report.harnesses.some((h) => h.pluginRegistered);
    const binaryIssue = collectDiagnosticIssues(report).find(
      (issue) => issue.code === "binary_missing",
    );
    if (hasEnabledRegisteredHarness && binaryIssue?.severity === "info") {
      log.info(
        `  no matching aft binary detected — it will self-install when the next AFT-enabled session starts (or run \`${CLI} doctor --fix\`)`,
      );
    } else if (hasEnabledRegisteredHarness) {
      log.warn(
        `  no matching aft binary detected — run \`${CLI} doctor --fix\` to download, or start an AFT-enabled session to trigger plugin-side install`,
      );
    } else if (hasRegisteredHarness) {
      log.info(
        "  no matching aft binary detected; all registered AFT harnesses are disabled by config",
      );
    } else {
      log.warn(`  no matching aft binary detected — run \`${CLI} doctor --fix\` to download`);
    }
    logUnmatchedBinaryCandidates(report.cliVersion);
  }
  log.info(
    `Binary cache: ${report.binaryCache.versions.length} version(s), ${formatBytes(report.binaryCache.totalSize)} at ${report.binaryCache.path}; ${CLI_VERSION_CACHED_LABEL}: ${report.binaryCache.activeVersion ?? "no"}`,
  );
  logBuildBreakerSuspensions(report);

  const features = logFeatureStatus(options.argv, options.runNative, {
    checkGh: options.checkGh ?? checkGhStatus,
    git: removalHealth.git ?? null,
  });
  const featuresFailed = features.configRejected || features.problems > 0;

  log.step("If you remove AFT");
  for (const line of renderRemovalSection(removalHealth)) {
    log.info(`  ${line}`);
  }

  const npmCount = report.lspCache.npm.entries.length;
  const ghCount = report.lspCache.github.entries.length;
  if (npmCount + ghCount > 0) {
    log.info(
      `LSP cache: ${npmCount} npm + ${ghCount} github install(s), ${formatBytes(report.lspCache.totalSize)} total`,
    );
  }

  log.step("Free disk space");
  const disks = diskSpaceLines(report.harnesses, options.runNative ?? runNative);
  for (const { text, low } of disks) log[low ? "warn" : "info"](`  ${text}`);

  log.step("Disk-full index pauses");
  const indexPauses = indexPauseLines(options.runNative ?? runNative);
  for (const line of indexPauses.lines) log[indexPauses.paused ? "warn" : "info"](`  ${line}`);

  const hadProblems =
    hasDoctorProblems(report) || Boolean(opencodeDoctor?.problems.length) || featuresFailed;
  for (const h of report.harnesses) {
    log.step(`${h.displayName}`);
    if (!h.hostInstalled) {
      log.warn(`  host not installed — install from: ${describeAdapterInstallHint(h.kind)}`);
      continue;
    }
    log.info(`  host: ${h.hostVersion ?? "unknown version"}`);
    if (h.kind === "opencode" && hostDetection) {
      log.info(`  host generation: ${formatHostGenerations(hostDetection)}`);
      if (opencodeDoctor?.takenLoadPath) {
        log.info(`  load path: ${opencodeDoctor.takenLoadPath}`);
      }
      if (
        opencodeDoctor?.expectedLoadPath &&
        opencodeDoctor.takenLoadPath !== opencodeDoctor.expectedLoadPath
      ) {
        log.error(`  expected load path: ${opencodeDoctor.expectedLoadPath}`);
      }
      for (const problem of opencodeDoctor?.problems ?? []) {
        // An entry that needs pinning beside a plugin older than this CLI is
        // one problem with one fix; the version-skew line below names both.
        if (opencodeSkew && problem === opencodeDoctor?.pinProblem) continue;
        log.error(`  ${problem}`);
      }
      // Same text as the "Issues found" entry, so the two never disagree.
      if (opencodeSkew) log.error(`  ${opencodeSkew.message} ${opencodeSkew.remediation}`);
      else if (opencodeDoctor?.versionNotice) log.info(`  ${opencodeDoctor.versionNotice}`);
      for (const hostTool of OPENCODE_HOST_TOOL_NAMES) {
        const line = hostToolDoctorLine(opencodeAdapter, hostTool);
        if (line) log[line.level](`  ${line.text}`);
      }
    }
    const blockers = h.pluginLoad?.blockers ?? [];
    if (h.pluginRegistered && blockers.length > 0) {
      // Registered and loaded, but in the config error state: the tools are
      // there and every call fails. The issues list below has the fix.
      log.error("  plugin registered: yes, but every AFT tool call fails (see Issues found)");
    } else {
      log.info(`  plugin registered: ${h.pluginRegistered ? "yes" : "no"}`);
    }
    log.info(`  plugin version: ${describePluginVersion(h.pluginCache)}`);
    if (h.subcPluginRetired) {
      if (h.kind === "opencode" && hostDetection?.status === "ambiguous") {
        log.info(`  OpenCode 1: ${pluginRetirementNotice(false)}`);
        log.info(`  OpenCode 2: ${pluginRetirementNotice(true)}`);
      } else {
        log.info(
          `  ${pluginRetirementNotice(h.kind === "pi" || (hostDetection?.status === "v2" && h.kind === "opencode"))}`,
        );
      }
    }
    if (!h.aftConfig.enabled) {
      log.info(
        `  AFT disabled by config${h.aftConfig.enabledSource ? ` (${h.aftConfig.enabledSource})` : ""}; plugin will stay inert`,
      );
    }
    if (!h.pluginRegistered) {
      log.warn(
        `  plugin registration can be fixed with \`${CLI} setup\` or \`${CLI} doctor --fix\``,
      );
    }

    log.info(`  aft config: ${h.aftConfig.exists ? h.configPaths.aftConfig : "(not set)"}`);
    if (h.aftConfig.parseError) {
      log.error(`  aft config parse error: ${h.aftConfig.parseError}`);
    } else if (h.aftConfig.exists) {
      const { value } = readJsoncFile(h.configPaths.aftConfig);
      const schemaSet = value?.$schema === AFT_SCHEMA_URL;
      log.info(
        `  aft config $schema: ${schemaSet ? "set" : `not set — run \`${CLI} doctor --fix\` for editor autocomplete`}`,
      );
    }

    log.info(`  storage: ${formatDoctorStorageStatus(h)}`);

    if (h.onnxRuntime.required) {
      const parts: string[] = [];
      parts.push(`required: yes (${h.onnxRuntime.platform})`);
      if (h.onnxRuntime.cachedPath) {
        parts.push(
          `cached: ${h.onnxRuntime.cachedVersion ?? "unknown"}${h.onnxRuntime.cachedCompatible === false ? " (incompatible)" : ""}`,
        );
      }
      if (h.onnxRuntime.systemPath) {
        parts.push(
          `system: ${h.onnxRuntime.systemVersion ?? "unknown"}${h.onnxRuntime.systemCompatible === false ? " (incompatible)" : ""}`,
        );
      }
      if (h.onnxRuntime.ignoredSystemPath) {
        parts.push(
          `system: ${h.onnxRuntime.ignoredSystemReason} at ${h.onnxRuntime.ignoredSystemPath}`,
        );
      }
      if (!h.onnxRuntime.cachedPath && !h.onnxRuntime.systemPath) {
        parts.push(`not installed — ${h.onnxRuntime.installHint}`);
      }
      if (
        (h.onnxRuntime.cachedCompatible === false && !h.onnxRuntime.cachedPinMismatch) ||
        h.onnxRuntime.systemCompatible === false
      ) {
        parts.push(`needs reinstall — run \`${CLI} doctor --fix\``);
      }
      log.info(`  onnx runtime: ${parts.join(" · ")}`);
      if (h.onnxRuntime.cachedPinMismatch) log.warn(ONNX_CACHE_PIN_WARNING);
    } else {
      const load = h.pluginLoad;
      const why =
        load?.semanticIndex && load.semanticBackend !== "fastembed"
          ? `the semantic backend is ${load.semanticBackend}, a remote embedding service`
          : "the semantic index is off";
      log.info(`  onnx runtime: not required (${why})`);
    }

    log.info(
      `  log: ${h.logFile.exists ? `${h.logFile.path} (${h.logFile.sizeKb} KB)` : "(not written yet)"}`,
    );
  }

  log.step("Recent AFT log warnings and errors");
  for (const line of recentLogLines(
    report.harnesses.map((h) => h.logFile.path),
    {
      projectRoots: diagnosticProjectRoots(adapters, report),
    },
  )) {
    log.info(`  ${line}`);
  }

  // Compatibility: `doctor --force` only clears the plugin package cache.
  // Plain `doctor` must remain strictly read-only: plugin registration is only
  // mutated by `aft setup` or the explicit `aft doctor --fix` flow.
  if (options.force) {
    if (refuseAmbiguousOpenCodeWrites(hostDetection)) return 1;
    await clearDoctorCaches(adapters, DOCTOR_FORCE_CLEAR_TARGETS, { includePluginBytes: false });
  }

  if (hadProblems) {
    logDoctorIssues(report);
    note(
      `Run \`${CLI} setup\` or \`${CLI} doctor --fix\` to register AFT with any harness showing \`plugin registered: no\`. Run \`${CLI} doctor --fix\` for ONNX Runtime issues or to download a missing aft binary.`,
      "Tips",
    );
    outro("Done — some issues found.");
    return 1;
  }
  // A machine fact such as git being off on a Mac without developer tools is
  // the normal state of a fresh machine, not a fault, so it does not fail the
  // run; the outro still points at it so the summary never contradicts it.
  outro(
    disks.some(({ low }) => low) || indexPauses.paused
      ? "Done — see the notes above."
      : features.notes > 0
        ? "No problems found; see the notes above."
        : "Everything looks good.",
  );
  return 0;
}

/** The doctor invocation as the user typed it, for the run's header. */
export function doctorCommandLine(argv: string[]): string {
  return [`${CLI} doctor`, ...argv].join(" ");
}

async function collectRemovalHealth(adapters: HarnessAdapter[]): Promise<RemovalHealth> {
  const adapter = adapters[0];
  if (!adapter) {
    return { available: false, message: "no harness storage root was selected" };
  }

  const binary = findAftBinary(getSelfVersion());
  if (!binary) {
    return { available: false, message: "the aft binary could not be found" };
  }

  try {
    const response = await sendAftRequest(binary, {
      id: "doctor-removal-status",
      command: "status",
      // The Rust status handler opens this exact database read-only. Doctor must
      // not configure a bridge just to inspect what removal would leave behind.
      removal_storage_dir: adapter.getStorageDir(),
    });
    return coerceRemovalHealth(response);
  } catch (error) {
    return {
      available: false,
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

function coerceRemovalHealth(response: AftResponse): RemovalHealth {
  const git = coerceGitState(response.git);
  const health = coerceRemovalState(response);
  return git ? { ...health, git } : health;
}

/** The status payload's `git` object, or undefined when an older binary omits it. */
function coerceGitState(raw: unknown): GitState | undefined {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const git = raw as Record<string, unknown>;
  if (typeof git.available !== "boolean") return undefined;
  return {
    available: git.available,
    ...(typeof git.reason === "string" ? { reason: git.reason } : {}),
    ...(typeof git.message === "string" ? { message: git.message } : {}),
  };
}

function coerceRemovalState(response: AftResponse): RemovalHealth {
  if (!response.success) {
    return { available: false, message: response.message ?? response.code ?? "status failed" };
  }
  const raw = response.removal;
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { available: false, message: "the aft binary did not return removal state" };
  }
  const removal = raw as Record<string, unknown>;
  if (removal.available !== true) {
    return {
      available: false,
      message:
        typeof removal.message === "string" ? removal.message : "removal state is unavailable",
    };
  }

  const usageWindowDays = nonNegativeInteger(removal.usage_window_days);
  const projectRootsServed = nonNegativeInteger(removal.project_roots_served);
  const sessionsServed = nonNegativeInteger(removal.sessions_served);
  const runningBackgroundTasks = nonNegativeInteger(removal.running_background_tasks);
  const undoHistorySessions = nonNegativeInteger(removal.undo_history_sessions);
  if (
    usageWindowDays === null ||
    projectRootsServed === null ||
    sessionsServed === null ||
    runningBackgroundTasks === null ||
    undoHistorySessions === null ||
    typeof removal.project_roots_source !== "string"
  ) {
    return { available: false, message: "the aft binary returned incomplete removal state" };
  }

  return {
    available: true,
    usageWindowDays,
    projectRootsServed,
    sessionsServed,
    projectRootsSource: removal.project_roots_source,
    runningBackgroundTasks,
    undoHistorySessions,
  };
}

function nonNegativeInteger(value: unknown): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/** Render AFT's durable removal costs; the section is shown even when state is unavailable. */
export function renderRemovalSection(health: RemovalHealth): string[] {
  if (!health.available) {
    return [`usage and deferred work: unavailable (${health.message ?? "unknown error"})`];
  }

  const usageWindowDays = health.usageWindowDays ?? 7;
  const projectRootsServed = health.projectRootsServed ?? 0;
  const sessionsServed = health.sessionsServed ?? 0;
  const runningBackgroundTasks = health.runningBackgroundTasks ?? 0;
  const undoHistorySessions = health.undoHistorySessions ?? 0;

  return [
    `last ${usageWindowDays} days: ${projectRootsServed} ${plural(projectRootsServed, "project root")} served (approx. from durable task/backup project keys; root paths are not retained)`,
    `last ${usageWindowDays} days: ${sessionsServed} ${plural(sessionsServed, "session")} served (durable task/backup activity)`,
    runningBackgroundTasks === 0
      ? "no running tasks"
      : `${runningBackgroundTasks} running background ${plural(runningBackgroundTasks, "task")} would orphan`,
    undoHistorySessions === 0
      ? "no undo history recorded"
      : `undo history for ${undoHistorySessions} ${plural(undoHistorySessions, "session")} becomes unreachable (files themselves are untouched)`,
  ];
}

function plural(count: number, singular: string): string {
  return count === 1 ? singular : `${singular}s`;
}

export function hasDoctorProblems(report: DiagnosticReport): boolean {
  // GitHub #46 follow-up: an absent aft binary is a real problem the user
  // should see flagged, not buried under a misleading "Everything looks
  // good." outro. Reproducer: `rm -rf ~/.cache/aft/bin && bunx --bun
  // @cortexkit/aft doctor` previously printed "AFT binary unknown" + "Binary
  // cache: 0 versions" and then "Everything looks good." at the bottom.
  return (
    collectDiagnosticIssues(report).some((issue) => issue.severity !== "info") ||
    (report.buildBreakerSuspensions?.length ?? 0) > 0
  );
}

export function logBuildBreakerSuspensions(report: DiagnosticReport): void {
  for (const suspension of report.buildBreakerSuspensions ?? []) {
    log.warn(formatBuildBreakerSuspension(suspension));
  }
}

export async function runDoctorBuildBreakerReset(argv: string[]): Promise<number> {
  const optionValue = (name: string): string | undefined => {
    const index = argv.indexOf(name);
    return index >= 0 ? argv[index + 1] : undefined;
  };
  const root = optionValue("--root");
  const domain = optionValue("--domain");
  const fingerprint = optionValue("--fingerprint");
  if (!root || !domain || !fingerprint) {
    log.error(
      `Usage: ${DOCTOR_BUILD_BREAKER_RESET_COMMAND} --root <root> --domain <domain> --fingerprint <fingerprint>`,
    );
    return 2;
  }

  const adapters = await resolveAdaptersForCommand(argv, {
    allowMulti: false,
    verb: "reset the build breaker for",
  });
  const storageRoot = adapters[0]?.getStorageDir();
  if (!storageRoot) {
    log.error("No AFT storage root was found for the selected harness.");
    return 1;
  }
  const reset = resetBuildBreakerSuspension(storageRoot, { root, domain, fingerprint });
  if (reset === 0) {
    log.warn("No matching build-breaker suspension was found; no records were changed.");
    return 1;
  }
  log.success(`Reset build breaker for root=${root} domain=${domain}.`);
  return 0;
}

async function runClearFlow(argv: string[]): Promise<number> {
  const targets = await selectMany<DoctorClearTarget>(
    "What do you want to clear?",
    DOCTOR_CLEAR_TARGET_OPTIONS,
    undefined,
    false,
  );

  if (targets.length === 0) {
    log.info("No cache categories selected; nothing to clear.");
    outro("Done.");
    return 0;
  }

  const adapters = targets.includes("plugin-cache")
    ? await resolveAdaptersForCommand(argv, {
        allowMulti: true,
        verb: "clear plugin cache for",
      })
    : [];

  const summary = await clearDoctorCaches(adapters, targets);
  outro(summary.hadErrors ? "Done — some cache entries could not be cleared." : "Done.");
  return summary.hadErrors ? 1 : 0;
}

export async function clearDoctorCaches(
  adapters: HarnessAdapter[],
  targets: readonly DoctorClearTarget[],
  options: CacheClearOptions = {},
): Promise<CacheClearSummary> {
  const summary: CacheClearSummary = { hadErrors: false };

  if (targets.includes("plugin-cache")) {
    let cleared = 0;
    let totalBytes = 0;
    let errors = 0;

    for (const adapter of adapters) {
      const result = await clearPluginCache(adapter, options.includePluginBytes ?? true);
      if (result.action === "cleared") {
        cleared += 1;
        totalBytes += result.bytes;
      } else if (result.action === "error") {
        errors += 1;
        summary.hadErrors = true;
      }
    }

    summary.pluginCache = { cleared, totalBytes, errors };
  }

  if (targets.includes("lsp-cache")) {
    const cleanup = (options.clearLspCaches ?? clearLspCaches)();
    reportLspCacheClear(cleanup);
    if (cleanup.errors.length > 0) {
      summary.hadErrors = true;
    }
    summary.lspCache = {
      cleared: cleanup.cleared.length,
      totalBytes: cleanup.totalBytes,
      errors: cleanup.errors.length,
    };
  }

  if (targets.includes("binary-cache")) {
    const result = clearOldBinaries();
    if (result.errors.length > 0) {
      summary.hadErrors = true;
    }
    summary.binaryCache = {
      cleared: result.cleared,
      totalBytes: result.bytesReclaimed,
      errors: result.errors.length,
    };
  }

  return summary;
}

/**
 * Clear cached `aft` binaries except the version this CLI ships with.
 *
 * Each release of `@cortexkit/aft` bundles a matching binary version; the
 * plugin downloads it on first use into `~/.cache/aft/bin/v<version>/aft`.
 * Older versions are kept around for rollback and to handle the
 * "old plugin instance still running" scenario, but they pile up over
 * time and a single binary is ~30 MB on macOS / Linux. Clearing keeps
 * the version that matches the running CLI so we don't yank the binary
 * a live OpenCode/Pi process is currently executing from.
 */
export interface BinaryCacheClearResult {
  cleared: number;
  bytesReclaimed: number;
  errors: { path: string; error: string }[];
  keptVersion: string | null;
}

export function clearOldBinaries(
  cliVersion = getSelfVersion(),
  plugins: Pick<
    HarnessAdapter,
    "getPluginCacheInfo" | "pluginPackageName" | "getConfiguredPluginEntry"
  >[] = getAllAdapters(),
): BinaryCacheClearResult {
  // Retain both the CLI binary and versions installed or pinned by a harness.
  const knownVersion = /^(?:v)?\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;
  const keepTag = `v${cliVersion.replace(/^v/, "")}`;
  const info = getBinaryCacheInfo(cliVersion);
  const result: BinaryCacheClearResult = {
    cleared: 0,
    bytesReclaimed: 0,
    errors: [],
    keptVersion: keepTag,
  };

  if (!existsSync(info.path)) {
    log.info(`Binary cache: nothing to clear at ${info.path}`);
    return result;
  }

  if (!knownVersion.test(cliVersion)) {
    result.keptVersion = null;
    return result;
  }
  const retained = new Set([keepTag]);
  for (const plugin of plugins) {
    try {
      const info = plugin.getPluginCacheInfo();
      // Failed metadata reads cannot establish that a plugin's binary is unused.
      if (info.readError !== undefined) return result;
      const entry = (info.configuredEntry ?? plugin.getConfiguredPluginEntry?.())?.replace(
        /^npm:/,
        "",
      );
      const prefix = `${plugin.pluginPackageName}@`;
      const pinned = entry?.startsWith(prefix) ? entry.slice(prefix.length) : undefined;
      for (const version of [info.cached, pinned]) {
        if (version && knownVersion.test(version)) retained.add(`v${version.replace(/^v/, "")}`);
      }
    } catch {
      // Unreadable registration is not evidence that its binary is unused.
      return result;
    }
  }
  const stale = info.versions.filter((v) => !retained.has(v));

  if (stale.length === 0) {
    log.info(
      `Binary cache: only the active version (${keepTag}) is present at ${info.path}; nothing to clear`,
    );
    return result;
  }

  for (const version of stale) {
    const dir = join(info.path, version);
    let bytes = 0;
    try {
      bytes = statSync(dir).isDirectory() ? dirSize(dir) : 0;
    } catch {
      bytes = 0;
    }
    try {
      rmSync(dir, { recursive: true, force: true });
      result.cleared += 1;
      result.bytesReclaimed += bytes;
      log.success(`Binary cache: cleared ${dir} (reclaimed ${formatBytes(bytes)})`);
    } catch (err) {
      const message = formatFsError(err, dir);
      log.error(`Binary cache: failed to remove ${dir}: ${message}`);
      result.errors.push({ path: dir, error: message });
    }
  }

  if (result.cleared > 0) {
    log.success(
      `Binary cache: kept ${keepTag}, removed ${result.cleared} old version(s), reclaimed ${formatBytes(result.bytesReclaimed)}`,
    );
  }

  return result;
}

/**
 * The doctor line for OpenCode 2's built-in shell tool plugin, or null on any
 * other host. A warning only when AFT's bash is enabled and the host's shell is
 * still there beside it; `doctor --fix` and `aft setup` disable it then.
 */
export function hostShellDoctorLine(
  adapter: HarnessAdapter | undefined,
): { level: "info" | "warn"; text: string } | null {
  return hostToolDoctorLine(adapter, "shell");
}

/** Report each built-in separately; doctor --fix only removes usable duplicates. */
export function hostToolDoctorLine(
  adapter: HarnessAdapter | undefined,
  hostTool: OpenCodeHostTool,
): { level: "info" | "warn"; text: string } | null {
  if (!(adapter instanceof OpenCodeAdapter)) return null;
  const { disableEntry, aftTool } = OPENCODE_HOST_TOOLS[hostTool];
  const state = adapter.hostToolState(hostTool);
  if (state === "not_applicable") return null;
  const replacementOn = adapter.aftHostReplacementEnabled(hostTool);
  if (state === "disabled") {
    if (!replacementOn) {
      return {
        level: "warn",
        text: `OpenCode's own ${hostTool} tool: disabled (${disableEntry} is set), and AFT's ${aftTool} is disabled too, so agents have neither — run \`${CLI} setup\` to enable OpenCode's ${hostTool} again, or enable AFT's ${aftTool} in ${adapter.detectConfigPaths().aftConfig}`,
      };
    }
    return {
      level: "info",
      text: `OpenCode's own ${hostTool} tool: disabled (${disableEntry} is set); agents use AFT's ${aftTool}`,
    };
  }
  if (!replacementOn) {
    return {
      level: "info",
      text: `OpenCode's own ${hostTool} tool: enabled (AFT's ${aftTool} is disabled, so it stays)`,
    };
  }
  return {
    level: "warn",
    text: `OpenCode's own ${hostTool} tool: enabled beside AFT's ${aftTool} — run \`${CLI} doctor --fix\` or \`${CLI} setup\` to disable it (${disableEntry})`,
  };
}

/** Built-ins that doctor can remove without disabling the only available implementation. */
function hostToolFixTargets(adapters: HarnessAdapter[]): Array<{
  adapter: OpenCodeAdapter;
  hostTool: OpenCodeHostTool;
}> {
  const adapter = openCodeAdapter(adapters);
  if (!(adapter instanceof OpenCodeAdapter)) return [];
  return OPENCODE_HOST_TOOL_NAMES.filter(
    (hostTool) =>
      adapter.hostToolState(hostTool) === "enabled" && adapter.aftHostReplacementEnabled(hostTool),
  ).map((hostTool) => ({ adapter, hostTool }));
}

export interface DoctorFixPlanItem {
  kind: "plugin" | "plugin-update" | "binary" | "onnx" | "storage" | "schema" | "config";
  message: string;
}

/**
 * Harnesses whose installed plugin is OLDER than this CLI (the
 * `plugin_cli_version_skew` diagnostic). This is the case where the plugin's own
 * auto-updater couldn't run `npm install` (commonly because a GUI/Desktop launch
 * had no npm on PATH), so the user is stuck on the old plugin. `doctor --fix`
 * can reinstall the plugin via the npm we resolve beyond PATH.
 */
interface PluginUpdateTarget {
  adapter: HarnessAdapter;
  installDir: string;
  cached: string;
  latest: string;
  /**
   * The older exact version the config entry pins, when it pins one. OpenCode
   * keeps one cache directory per entry, and that directory's package.json asks
   * for exactly this version, so `npm install` there can never move past it.
   * Such a target is not installed by doctor: the registration fix re-pins the
   * entry to this CLI's version and OpenCode installs that on its next start.
   */
  oldPin: string | null;
}

function findPluginUpdateTargets(
  adapters: HarnessAdapter[],
  report: DiagnosticReport,
): PluginUpdateTarget[] {
  const adaptersByKind = new Map(adapters.map((a) => [a.kind, a]));
  const targets: PluginUpdateTarget[] = [];
  for (const harness of report.harnesses) {
    // Only OpenCode reinstalls a plugin npm package this way; Pi manages its own
    // packages via `pi install`, handled by the plugin-registration fix.
    if (harness.kind !== "opencode") continue;
    if (!harness.aftConfig.enabled) continue;
    if (!harness.hostInstalled || !harness.pluginRegistered) continue;
    const cache = harness.pluginCache;
    if (cache.local) continue;
    const cliVersion = cache.cliVersion ?? cache.latest ?? report.cliVersion;
    if (!cache?.exists || !cache.cached) continue;
    if (preserveDoctorPluginEntry(cliVersion, cache.configuredEntry, doctorInstalledVersion(cache)))
      continue;
    if ((compareSemver(cache.cached, cliVersion) ?? 0) >= 0) continue;
    const adapter = adaptersByKind.get(harness.kind);
    if (!adapter) continue;
    const pin = cache.configuredEntry ? exactPinnedVersion(cache.configuredEntry) : null;
    targets.push({
      adapter,
      installDir: cache.path,
      cached: cache.cached,
      latest: cliVersion,
      oldPin: pin !== null && pin !== cliVersion ? pin : null,
    });
  }
  return targets;
}

interface SchemaFixTarget {
  adapter: HarnessAdapter;
  aftConfig: string;
  aftConfigFormat: JsoncFormat;
}

/**
 * Installed harnesses whose AFT config is missing the `$schema` URL (so editor
 * autocomplete/validation won't kick in). `aft setup` already sets this; this
 * is the `--fix` counterpart for configs created before setup or hand-edited.
 * Plain `aft doctor` stays read-only and only reports it.
 */
function findSchemaFixTargets(adapters: HarnessAdapter[]): SchemaFixTarget[] {
  if (hasPendingWindowsUserConfigMove()) return [];
  const targets: SchemaFixTarget[] = [];
  for (const adapter of adapters) {
    if (!adapter.isInstalled()) continue;
    let aftConfig: string;
    let aftConfigFormat: JsoncFormat;
    try {
      ({ aftConfig, aftConfigFormat } = adapter.detectConfigPaths("write"));
    } catch {
      continue;
    }
    const { value } = readJsoncFile(aftConfig);
    if (value?.$schema === AFT_SCHEMA_URL) continue;
    targets.push({ adapter, aftConfig, aftConfigFormat });
  }
  return targets;
}

/** Runs the plugin's `npm install` for `doctor --fix`; exported for its test. */
export async function runDoctorNpmInstall(npm: ResolvedNpm, installDir: string): Promise<void> {
  const invocation = npmInvocation(npm, [
    "install",
    "--no-audit",
    "--no-fund",
    "--no-progress",
    "--ignore-scripts",
  ]);
  await new Promise<void>((resolve, reject) => {
    const child = spawn(invocation.command, invocation.args, {
      cwd: installDir,
      env: { ...npmSpawnEnv(npm), ...invocation.env },
      stdio: ["ignore", "ignore", "pipe"],
      windowsVerbatimArguments: invocation.windowsVerbatimArguments,
    });
    let stderr = "";
    let settled = false;
    let terminating = false;
    let timeout: ReturnType<typeof setTimeout> | null = null;
    const finish = (error?: Error) => {
      if (settled) return;
      settled = true;
      if (timeout) clearTimeout(timeout);
      if (error) reject(error);
      else resolve();
    };
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
      if (stderr.length > 16 * 1024) stderr = stderr.slice(-16 * 1024);
    });
    child.once("error", (error) => {
      if (terminating) return;
      finish(error);
    });
    child.once("exit", (code) => {
      if (terminating) return;
      const detail = stderr.trim();
      if (code !== 0) {
        finish(new Error(`npm install exited with code ${code}${detail ? `: ${detail}` : ""}`));
      } else {
        finish();
      }
    });
    timeout = setTimeout(() => {
      if (settled) return;
      terminating = true;
      void terminateNpmProcessTree(child, invocation).then(
        () => finish(new Error("npm install did not finish within 15 minutes")),
        (error) =>
          finish(
            new Error(`npm install timed out and termination outcome is unknown: ${String(error)}`),
          ),
      );
    }, NPM_INSTALL_TIMEOUT_MS);
  });
}

/** Runs `npm install` in a plugin cache directory; tests stub it. */
export type PluginNpmInstaller = (installDir: string) => Promise<void>;

interface PluginUpdateSummary {
  /** npm ran and the plugin in the cache directory is now this CLI's version. */
  updated: number;
  /** The plugin is still not this CLI's version; reported as a warning. */
  notUpdated: number;
  errors: number;
}

/** The plugin version `npm install` left in a cache directory, or null when unreadable. */
function installedPluginVersion(installDir: string): string | null {
  const manifest = join(
    installDir,
    "node_modules",
    ...AFT_OPENCODE_PACKAGE.split("/"),
    "package.json",
  );
  try {
    const pkg = JSON.parse(readFileSync(manifest, "utf-8")) as { version?: unknown };
    return typeof pkg.version === "string" ? pkg.version : null;
  } catch {
    return null;
  }
}

/**
 * Report a target whose entry pins an older exact version. npm is not run in
 * its cache directory, whose package.json asks for that old version, so the
 * install would change nothing. The update happens when OpenCode starts with
 * the entry re-pinned to this CLI's version, which the registration fix earlier
 * in this run should have written; this checks the config really says so.
 */
function reportNextStartInstall(
  target: PluginUpdateTarget,
  oldPin: string,
  summary: PluginUpdateSummary,
): void {
  const name = target.adapter.displayName;
  const wanted = pinnedPluginEntry(target.latest);
  const configured = target.adapter.getPluginCacheInfo().configuredEntry;
  if (configured === wanted) {
    log.info(
      `${name} will install ${wanted} on its next start (restart ${name} to apply). npm was not run in ${target.installDir}: that cache pins ${oldPin}, so npm cannot update it.`,
    );
    return;
  }
  summary.notUpdated += 1;
  log.warn(
    `${name}: plugin not updated; it stays on ${target.cached}. The plugin entry is ${configured ?? "missing"}, not ${wanted}, and npm cannot update ${target.installDir} because that cache pins ${oldPin}. Pin the entry to ${wanted}, then restart ${name}.`,
  );
}

async function applyPluginUpdates(
  targets: PluginUpdateTarget[],
  runNpmInstall?: PluginNpmInstaller,
): Promise<PluginUpdateSummary> {
  const summary: PluginUpdateSummary = { updated: 0, notUpdated: 0, errors: 0 };
  const npmTargets: PluginUpdateTarget[] = [];
  for (const target of targets) {
    if (target.oldPin !== null) {
      reportNextStartInstall(target, target.oldPin, summary);
    } else {
      npmTargets.push(target);
    }
  }
  if (npmTargets.length === 0) return summary;

  let install = runNpmInstall;
  if (!install) {
    const npm = resolveNpm();
    if (!npm) {
      summary.errors += npmTargets.length;
      log.error(
        "Could not find npm on PATH or in known version-manager locations, so the plugin cannot be updated automatically. Install Node/npm, or launch your editor from a shell where npm is available.",
      );
      return summary;
    }
    install = (installDir) => runDoctorNpmInstall(npm, installDir);
  }

  for (const target of npmTargets) {
    const name = target.adapter.displayName;
    log.info(
      `${name}: npm is installing the plugin. On a slow connection this can take several minutes; AFT stops it after 15.`,
    );
    try {
      // `npm install` in the plugin's cache dir reinstalls against the
      // package.json dependency spec OpenCode wrote for the configured entry
      // (a dist-tag such as `latest`, or no version). Mirrors the plugin
      // auto-updater's install flags.
      await install(target.installDir);
    } catch (err) {
      summary.errors += 1;
      const message = err instanceof Error ? err.message : String(err);
      log.error(`${name}: plugin update failed: ${message}`);
      continue;
    }
    // A clean npm exit says nothing about which version it resolved, so the
    // report names the version that is actually installed now.
    const installed = installedPluginVersion(target.installDir);
    if (installed === target.latest) {
      summary.updated += 1;
      log.success(
        `${name}: plugin updated ${target.cached} → ${installed} in ${target.installDir} (restart ${name} to apply)`,
      );
    } else {
      summary.notUpdated += 1;
      log.warn(
        `${name}: npm install finished in ${target.installDir}, but the installed plugin is ${installed ?? "unreadable"}, not ${target.latest}; the plugin was not updated.`,
      );
    }
  }
  return summary;
}

function applySchemaFixes(targets: SchemaFixTarget[]): { changed: number; errors: number } {
  let changed = 0;
  let errors = 0;
  for (const target of targets) {
    try {
      const result = ensureAftSchemaUrl(target.aftConfig, target.aftConfigFormat);
      if (result.action === "added" || result.action === "updated") {
        changed += 1;
        log.success(`${target.adapter.displayName}: ${result.message}`);
      }
    } catch (error) {
      errors += 1;
      log.warn(
        `${target.adapter.displayName}: could not set $schema on ${target.aftConfig}: ${formatFsError(
          error,
          target.aftConfig,
        )}`,
      );
    }
  }
  return { changed, errors };
}

export function buildDoctorFixPlan(
  adapters: HarnessAdapter[],
  report: DiagnosticReport,
): DoctorFixPlanItem[] {
  const items: DoctorFixPlanItem[] = [];
  const adaptersByKind = new Map<string, HarnessAdapter>(
    adapters.map((adapter) => [adapter.kind, adapter]),
  );

  for (const harness of report.harnesses) {
    const adapter = adaptersByKind.get(harness.kind);
    if (!adapter || !harness.hostInstalled) continue;
    const needsPluginConfig = !harness.pluginRegistered || adapterConfigNeedsUpdate(adapter);
    if (!needsPluginConfig) continue;
    if (adapter.kind === "pi") {
      items.push({
        kind: "plugin",
        message: `Will run \`pi install ${adapter.pluginEntryWithVersion}\` to register ${adapter.displayName}`,
      });
    } else if (adapter.kind === "omp") {
      items.push({
        kind: "plugin",
        message: `Will ask OMP to install or enable ${adapter.pluginPackageName}`,
      });
    } else {
      items.push({
        kind: "plugin",
        message: `Will ${harness.pluginRegistered ? "update" : "add"} ${adapter instanceof OpenCodeAdapter ? adapter.doctorPluginEntry() : adapter.pluginEntryWithVersion} ${harness.pluginRegistered ? "in" : "to"} ${harness.configPaths.harnessConfig}`,
      });
    }
  }

  for (const harness of report.harnesses) {
    const adapter = adaptersByKind.get(harness.kind);
    if (!adapter || !harness.hostInstalled) continue;
    if (!adapter.ensureTuiPluginEntry || !adapter.hasTuiPluginEntry) continue;
    // OpenCode 2 reads no TUI config: a missing entry is not a planned change,
    // and ensureTuiPluginEntry would write nothing for it.
    if (adapter.tuiPluginEntryApplies?.() === false) continue;
    const hasTuiEntry = adapter.hasTuiPluginEntry();
    if (hasTuiEntry && !adapterConfigNeedsUpdate(adapter, true)) continue;
    items.push({
      kind: "plugin",
      message: `Will ${hasTuiEntry ? "update" : "add"} ${adapter instanceof OpenCodeAdapter ? adapter.doctorPluginEntry(true) : adapter.pluginEntryWithVersion} ${hasTuiEntry ? "in" : "to"} ${harness.configPaths.tuiConfig} (TUI sidebar)`,
    });
  }

  for (const { adapter, hostTool } of hostToolFixTargets(adapters)) {
    const { disableEntry, aftTool } = OPENCODE_HOST_TOOLS[hostTool];
    items.push({
      kind: "plugin",
      message: `Will add ${disableEntry} to ${adapter.detectConfigPaths().harnessConfig} so agents use AFT's ${aftTool} instead of OpenCode's own ${hostTool} tool`,
    });
  }

  for (const target of findPluginUpdateTargets(adapters, report)) {
    const name = target.adapter.displayName;
    if (target.oldPin !== null) {
      // This outcome depends on the registration write that re-pins the entry,
      // so it is a "plugin" item: withheld along with that write when config
      // writes are refused.
      items.push({
        kind: "plugin",
        message: `Will not run npm for ${name} plugin ${target.cached}: its cache ${target.installDir} pins ${target.oldPin}. With the entry pinned to ${pinnedPluginEntry(target.latest)}, ${name} will install ${target.latest} on its next start`,
      });
      continue;
    }
    items.push({
      kind: "plugin-update",
      message: `Will update ${name} plugin ${target.cached} → ${target.latest} via npm install in ${target.installDir} (the plugin's own auto-update could not run, often no npm on PATH)`,
    });
  }

  const hasEnabledHarness = report.harnesses.some((harness) => {
    return harness.hostInstalled && harness.aftConfig.enabled;
  });
  if (!report.binaryVersion && hasEnabledHarness) {
    const skews = findPluginCliVersionSkews(report);
    const cached = cachedBinaryFor(report.cliVersion);
    items.push({
      kind: "binary",
      message:
        skews.length > 0
          ? `Will ask before caching CLI v${report.cliVersion} because the installed plugin will not use it until updated`
          : cached
            ? `Will check the cached aft binary at ${cached} (it did not answer the quick version check) and download v${report.cliVersion} only if it is not that version`
            : `Will download the aft binary v${report.cliVersion} into ${getAftBinaryCacheDir()}`,
    });
  }

  for (const preview of previewConfigMigration(configMigrationTargets(userAftConfigPath(report)))) {
    items.push({
      kind: "config",
      message: [
        `Will migrate retired keys in the ${preview.tier} config ${preview.path}:`,
        ...preview.changes.map((change) => `    ${describeConfigChange(change)}`),
      ].join("\n"),
    });
  }

  for (const harness of report.harnesses) {
    if (!harness.hostInstalled || !harness.pluginRegistered || !harness.aftConfig.enabled) continue;
    if (harness.storageDir.exists) continue;
    items.push({
      kind: "storage",
      message: `Will create AFT storage directory at ${harness.storageDir.path}`,
    });
  }

  for (const candidate of findOnnxFixCandidates(report)) {
    if (candidate.storageOnnxBytes > 0) {
      items.push({
        kind: "onnx",
        message: `Will replace AFT-managed ONNX cache at ${candidate.storageOnnxDir} (${formatBytes(candidate.storageOnnxBytes)}) and download a compatible runtime`,
      });
    } else {
      items.push({
        kind: "onnx",
        message: `Will leave system ONNX untouched and download a compatible AFT-managed runtime for ${candidate.harness.displayName}`,
      });
    }
  }

  for (const target of findSchemaFixTargets(adapters)) {
    items.push({
      kind: "schema",
      message: `Will add the AFT config $schema URL to ${target.aftConfig} (editor autocomplete + validation)`,
    });
  }

  return items;
}

/** The shared user AFT config every harness reads (the same path for all of them). */
function userAftConfigPath(report: DiagnosticReport): string {
  return report.harnesses[0]?.configPaths.aftConfig ?? resolveCortexKitUserConfigReadPath();
}

/** Size, mtime and inode of a file, to tell whether it was replaced; null when unreadable. */
function fileIdentity(path: string): string | null {
  try {
    const stat = statSync(path);
    return `${stat.size}:${stat.mtimeMs}:${stat.ino}`;
  } catch {
    return null;
  }
}

export function shouldSkipDoctorFixConfirmation(argv: string[]): boolean {
  if (argv.includes("--yes") || argv.includes("-y")) return true;
  if (argv.includes("--ci")) return true;
  return process.stdin.isTTY !== true || process.stdout.isTTY !== true;
}

export function doctorSkewBinaryDownloadDecision(argv: string[]): "prompt" | "proceed" | "skip" {
  if (argv.includes("--yes") || argv.includes("-y")) return "proceed";
  if (argv.includes("--ci")) return "skip";
  if (process.stdin.isTTY !== true || process.stdout.isTTY !== true) return "skip";
  return "prompt";
}

async function confirmDoctorFixPlan(
  plan: readonly DoctorFixPlanItem[],
  argv: string[],
): Promise<boolean> {
  if (plan.length === 0) return true;
  if (shouldSkipDoctorFixConfirmation(argv)) return true;
  // The user already asked for fixes by running --fix, so the default is Yes.
  return confirm("Apply these changes?", true);
}

function logUnmatchedBinaryCandidates(expectedVersion: string): void {
  const probe = probeAftBinary(expectedVersion);
  const unmatched = probe.candidates.filter((candidate) => candidate.status === "unmatched");
  if (unmatched.length === 0) return;

  const expected = probe.expectedMajorMinor
    ? `${probe.expectedMajorMinor}.x`
    : probe.expectedVersion;
  log.warn(`  found unmatched aft binary candidate(s); expected ${expected}:`);
  for (const candidate of unmatched) {
    log.warn(`  unmatched: ${candidate.path} reported v${candidate.version ?? "unknown"}`);
  }
}

/**
 * Detect repairable plugin registration and version config, package cache,
 * storage, schema, native binary, and ONNX issues, then apply them with consent.
 */
async function runFixFlow(
  argv: string[],
  detectOpenCodeHost?: () => OpenCodeHostDetection,
  resolveAdapters: typeof resolveAdaptersForCommand = resolveAdaptersForCommand,
  collect: typeof collectDiagnostics = collectDiagnostics,
  applyOnnxFix: typeof runOnnxFix = runOnnxFix,
  runNativeFn: NativeRunner = runNative,
  downloadBinaryFn?: BinaryDownloader,
  runNpmInstall?: PluginNpmInstaller,
): Promise<number> {
  const adapters = await resolveAdapters(argv, {
    allowMulti: false,
    verb: "auto-fix issues for",
  });
  const hostDetection = detectOpenCodeForCommand(adapters, detectOpenCodeHost);
  // The ambiguity guard answers exactly one question: which config key an
  // OpenCode host reads its plugin registration from. Nothing else --fix does
  // depends on the answer — the ONNX Runtime download, the aft binary
  // download, the storage directory and the `$schema` line are the same work
  // on either generation — so only the registration write is withheld here.
  // Aborting the whole run instead left a user whose ONNX Runtime was missing
  // with no supported way to install it: doctor told them to run --fix, and
  // --fix reported that it had changed nothing.
  const configWritesRefused = refuseAmbiguousOpenCodeWrites(hostDetection);
  const skipped: string[] = [];
  if (configWritesRefused) {
    skipped.push(
      "plugin registration in the OpenCode config (leave one OpenCode generation on PATH and re-run)",
    );
  }
  if (hostDetection?.status === "unknown") {
    log.warn(
      "OpenCode: host generation is unavailable; applying only generation-independent exact-pin config fixes.",
    );
  } else if (hostDetection) {
    log.info(`Found ${describeOpenCodeHost(hostDetection)}.`);
  }

  log.info("Running diagnostics to identify auto-fixable issues…");
  const report = await collect(adapters);
  for (const harness of report.harnesses) {
    const cache = harness.pluginCache;
    if (
      harness.kind === "opencode" &&
      preserveDoctorPluginEntry(
        report.cliVersion,
        cache.configuredEntry,
        doctorInstalledVersion(cache),
      )
    ) {
      log.info(
        doctorNoDowngradeMessage(
          report.cliVersion,
          cache.configuredEntry,
          doctorInstalledVersion(cache),
        ),
      );
    }
  }
  if (!report.binaryVersion) {
    logUnmatchedBinaryCandidates(report.cliVersion);
  }

  // A withheld fix is not a planned change, so it never reaches the prompt.
  const plan = buildDoctorFixPlan(adapters, report).filter(
    (item) => !(configWritesRefused && item.kind === "plugin"),
  );
  if (plan.length > 0) {
    log.warn("Planned changes:");
    for (const item of plan) {
      log.info(`  • ${item.message}`);
    }
    if (!(await confirmDoctorFixPlan(plan, argv))) {
      log.info("Skipped — no changes made.");
      outro("Done.");
      return 0;
    }
  }

  const pluginEntrySummary = configWritesRefused
    ? { changed: 0, errors: 0 }
    : await fixPluginEntries(adapters);
  // Restoring a removed host plugin remains an explicit choice in setup.
  for (const { adapter, hostTool } of configWritesRefused ? [] : hostToolFixTargets(adapters)) {
    const result = adapter.setHostToolDisabled(hostTool, true);
    if (result.ok) {
      if (result.action !== "already_present") log.success(`OpenCode: ${result.message}`);
      pluginEntrySummary.changed += result.action === "already_present" ? 0 : 1;
    } else {
      log.error(`OpenCode: ${result.message}`);
      pluginEntrySummary.errors += 1;
    }
  }
  const pluginUpdateSummary = await applyPluginUpdates(
    findPluginUpdateTargets(adapters, report),
    runNpmInstall,
  );
  const storageSummary = ensureStorageDirsForRegisteredPlugins(adapters);

  // Ensure aft.jsonc carries the $schema URL (editor autocomplete + validation).
  // `aft setup` already does this; --fix covers configs created/edited outside
  // setup. Plain `aft doctor` stays read-only and only reports the gap.
  const schemaSummary = applySchemaFixes(findSchemaFixTargets(adapters));

  // GitHub #46 follow-up: download the binary if it's missing. Without this,
  // doctor would silently say "everything looks good" while the user
  // explicitly tried to recover from a wiped cache. ensureBinary first checks
  // the cache (so it's idempotent if the binary was downloaded concurrently
  // by another OpenCode session) and only hits the network when needed.
  let binaryDownloaded = false;
  let binaryVerified = false;
  let binaryDownloadSkipped = false;
  let binaryDownloadError: string | null = null;
  if (!report.binaryVersion) {
    const shouldDownload = await confirmBinaryDownloadDespitePluginSkew(report, argv);
    if (!shouldDownload) {
      binaryDownloadSkipped = true;
      skipped.push("aft binary download (declined because the installed plugin would not use it)");
    } else {
      const cached = cachedBinaryFor(report.cliVersion);
      const cachedBefore = cached ? fileIdentity(cached) : null;
      log.info(
        cached
          ? `Checking the cached AFT binary at ${cached}…`
          : `Downloading the AFT binary v${report.cliVersion}…`,
      );
      const obtained = await obtainAftBinary(report.cliVersion, downloadBinaryFn);
      if (obtained.ok) {
        // The downloader replaces a cached file that turns out to be the
        // wrong version in place, so the same path alone does not mean
        // nothing was downloaded; the file must also be unchanged.
        const reused =
          obtained.path === cached &&
          cachedBefore !== null &&
          cachedBefore === fileIdentity(obtained.path);
        log.success(
          reused
            ? `The cached AFT binary at ${obtained.path} is v${report.cliVersion}; nothing to download.`
            : `AFT binary installed at ${obtained.path}`,
        );
        binaryDownloaded = !reused;
        binaryVerified = reused;
      } else {
        log.error(`AFT binary download failed: ${obtained.message}`);
        binaryDownloadError = obtained.message;
      }
    }
  }

  // Apply the ONNX Runtime repair when diagnostics found a managed-runtime issue.
  const onnxResult = await applyOnnxFix(adapters, report, { yes: true });

  // Rewrite retired config keys to their canonical replacements. Loading
  // already rewrites the user file and translates a project file in memory;
  // this is how a project file gets updated.
  const configSummary = applyConfigMigration(
    runNativeFn,
    binaryDownloadError !== null,
    configMigrationTargets(userAftConfigPath(report)),
  );

  const applied: string[] = [];
  if (pluginEntrySummary.changed > 0) applied.push("plugin registration");
  if (pluginUpdateSummary.updated > 0) applied.push("plugin package update");
  if (storageSummary.created > 0) applied.push("AFT storage directory");
  if (schemaSummary.changed > 0) applied.push("AFT config $schema");
  if (configSummary.changed > 0) applied.push("AFT config migration");
  if (binaryDownloaded) applied.push("aft binary download");
  if (binaryVerified) applied.push("cached aft binary verified");
  if ((onnxResult?.installed ?? 0) > 0) applied.push("ONNX Runtime install");

  // Decide outro state based on combined results. We can have any
  // combination of: ONNX fix attempted/skipped/failed, binary
  // downloaded/skipped/failed, plus pre-existing harness issues left over
  // that this --fix run can't remediate (plugin entry, host install, etc).
  const nothingAttempted =
    onnxResult === null &&
    !binaryDownloaded &&
    !binaryVerified &&
    !binaryDownloadSkipped &&
    !binaryDownloadError &&
    storageSummary.created === 0 &&
    storageSummary.errors === 0 &&
    schemaSummary.changed === 0 &&
    schemaSummary.errors === 0 &&
    configSummary.changed === 0 &&
    configSummary.errors === 0 &&
    pluginEntrySummary.changed === 0 &&
    pluginEntrySummary.errors === 0 &&
    pluginUpdateSummary.updated === 0 &&
    pluginUpdateSummary.notUpdated === 0 &&
    pluginUpdateSummary.errors === 0;
  if (nothingAttempted && skipped.length === 0) {
    log.info("No auto-fixable issues detected.");
    note(
      `If you're still seeing 'Semantic Index: failed' in the TUI sidebar, run \`${CLI} doctor\` (without --fix) for a full diagnostic dump.`,
      "Tip",
    );
  } else {
    logDoctorFixSummary(applied, skipped);
  }

  const hadErrors =
    (onnxResult?.errors.length ?? 0) > 0 ||
    binaryDownloadError !== null ||
    storageSummary.errors > 0 ||
    schemaSummary.errors > 0 ||
    configSummary.errors > 0 ||
    pluginEntrySummary.errors > 0 ||
    pluginUpdateSummary.errors > 0;
  const afterReport = await collect(adapters);
  const stillHasProblems = hasDoctorProblems(afterReport);
  // Name what is still wrong, with each remedy, so the run never ends on a
  // bare "some issues remain" that sends the user off to rerun plain doctor.
  if (stillHasProblems) {
    logDoctorIssues(afterReport, "Remaining issues");
    logBuildBreakerSuspensions(afterReport);
  }
  outro(
    hadErrors
      ? "Done — some fixes failed."
      : skipped.length > 0
        ? "Done — some fixes were skipped."
        : stillHasProblems
          ? "Done — some issues remain."
          : "Done.",
  );
  return hadErrors || stillHasProblems || configWritesRefused ? 1 : 0;
}

/**
 * Name what this run changed and what it deliberately left alone, so a run
 * that withheld one fix can never read as a run that had nothing to do.
 */
function logDoctorFixSummary(applied: string[], skipped: string[]): void {
  log.info(applied.length > 0 ? `Applied: ${applied.join(", ")}.` : "Applied: no changes.");
  if (skipped.length > 0) log.warn(`Skipped: ${skipped.join("; ")}.`);
}

/**
 * Report the catalog features from `aft setup --plan`, compressed to one line
 * per group, followed by the features that are on but cannot work here and
 * the machine facts that switch features off. `configRejected` is true when
 * ordinary loading rejects the configuration; a missing or older binary that
 * cannot produce a plan is only a warning, because the binary check reports
 * it separately.
 */
function logFeatureStatus(
  argv: string[],
  run: NativeRunner = runNative,
  context: { checkGh?: () => GhStatus; git?: GitState | null } = {},
): { configRejected: boolean; problems: number; notes: number } {
  log.step("Features");
  const loaded = loadFeaturePlan(explicitHarness(argv), run);
  if (!loaded.ok) {
    const message = `  ${loaded.error.split("\n").join("\n  ")}`;
    if (loaded.configRejected) log.error(message);
    else log.warn(message);
    return { configRejected: loaded.configRejected, problems: 0, notes: 0 };
  }
  if (loaded.warnings) log.warn(`  ${loaded.warnings}`);
  const report = renderFeatureStatus(loaded.plan, context);
  for (const line of report.lines) log.info(`  ${line}`);
  // Problems and notes are printed as warnings so they stand apart from the
  // plain on/off lines above.
  for (const finding of [...report.problems, ...report.notes]) logFinding(finding);
  return { configRejected: false, problems: report.problems.length, notes: report.notes.length };
}

function logFinding(finding: FeatureStatusFinding): void {
  log.warn(`  ${finding.text}${finding.remedy ? `\n    ${finding.remedy}` : ""}`);
}

/**
 * Run the config migration and log each file's outcome.
 *
 * The migration runs inside the native binary. Without one it cannot check
 * the configuration at all, which is not a migration failure: on a fresh
 * install there is usually nothing to migrate. That case is reported as a
 * skipped check, once, and never tells the user to rerun `doctor --fix`
 * (the command they are running). When the binary download already failed
 * in this run, that error is the one to act on and this stays quiet.
 */
function applyConfigMigration(
  run: NativeRunner,
  binaryDownloadFailed = false,
  targets: ConfigMigrationTarget[] = [],
): { changed: number; errors: number } {
  // Snapshot each file first so the report can say exactly what changed.
  const before = new Map(targets.map((target) => [target.path, readPlainConfig(target.path)]));
  const result = runConfigFix(run);
  if (!result.ok) {
    if (result.missingBinary) {
      if (!binaryDownloadFailed) {
        log.warn(
          "Config migration check skipped: it runs inside the AFT binary, which is not installed.",
        );
      }
      return { changed: 0, errors: 0 };
    }
    log.error(`AFT config migration failed: ${withCliCommands(result.error)}`);
    return { changed: 0, errors: 1 };
  }
  let changed = 0;
  let errors = 0;
  for (const file of result.files) {
    if (file.status === "rewritten") {
      changed += 1;
      const previous = before.get(file.path);
      const current = readPlainConfig(file.path);
      const changes = previous && current ? diffConfig(previous, current) : [];
      log.success(
        [
          `Migrated ${file.tier} config ${file.path}${changes.length > 0 ? ":" : ""}`,
          ...changes.map((change) => `  ${describeConfigChange(change)}`),
        ].join("\n"),
      );
      // Only a successfully rewritten file loses its delivered-notice records,
      // so its next notice (if any still applies) is delivered afresh.
      try {
        clearMigrationNotices(file.path);
      } catch (error) {
        log.warn(
          `  could not clear migration notice records for ${file.path}: ${error instanceof Error ? error.message : String(error)}`,
        );
      }
    } else if (file.status === "failed") {
      errors += 1;
      log.error(
        `Could not migrate ${file.tier} config ${file.path}: ${file.error ?? "unknown error"}`,
      );
    }
    for (const line of file.notes) log.warn(`  ${line}`);
  }
  for (const path of result.cacheCleanup?.removed ?? []) {
    changed += 1;
    log.success(`Removed inactive rebuildable cache ${path}`);
  }
  for (const skipped of result.cacheCleanup?.skipped ?? [])
    log.warn(`Inactive cache retained: ${skipped}`);
  for (const partial of result.cacheCleanup?.partial ?? []) {
    changed += 1;
    log.warn(
      `Partially cleared ${partial.path}: removed ${partial.removed_entries} file/directory entries before repair stopped`,
    );
  }
  for (const warning of result.cacheCleanup?.warnings ?? []) log.warn(warning);
  if (result.cacheCleanup?.error) {
    errors += 1;
    log.error(`Inactive cache cleanup refused: ${result.cacheCleanup.error}`);
  }
  return { changed, errors };
}

function logDoctorIssues(report: DiagnosticReport, heading?: string): void {
  const lines = formatDiagnosticIssuesSection(report);
  if (lines.length === 0) return;

  log.warn(heading ? `${heading}:` : lines[0]);
  for (let i = 1; i < lines.length; i += 2) {
    const issue = lines[i];
    const remediation = lines[i + 1];
    if (issue.startsWith("[HIGH]")) {
      log.error(issue);
    } else if (issue.startsWith("[INFO]")) {
      log.info(issue);
    } else {
      log.warn(issue);
    }
    if (remediation) log.warn(remediation);
  }
}

export function formatDoctorStorageStatus(h: DiagnosticReport["harnesses"][number]): string {
  const state = h.storageDir.exists
    ? h.storageDir.path
    : `${h.storageDir.path} (${h.pluginRegistered ? "not yet created (lazy — created on first tool call)" : "not created"})`;
  const legacyDuplication = formatLegacyDuplication(h.storageDir.legacyDuplication);
  let cacheWarning = "";
  if (h.storageDir.cacheRoot) {
    try {
      const parent = realpathSync(dirname(h.storageDir.cacheRoot));
      let durable = h.storageDir.path;
      while (!existsSync(durable) && dirname(durable) !== durable) durable = dirname(durable);
      let registered = false;
      const history = join(h.storageDir.path, "retention/cache-parents.json");
      if (existsSync(history)) {
        const saved = JSON.parse(readFileSync(history, "utf8")) as {
          parents?: { path?: string }[];
        };
        registered = saved.parents?.some((entry) => entry.path === parent) === true;
      }
      if (!registered && statSync(parent).dev === statSync(durable).dev) {
        cacheWarning = "; cache_dir_on_storage_device: first enrollment requires another volume";
      }
    } catch {
      // Native configure owns admission and reports unreadable or absent roots.
    }
  }
  return `${state}${h.storageDir.cacheRoot ? `; cache root: ${h.storageDir.cacheRoot} (configured; unavailable roots disable caches)${cacheWarning}` : ""} (${[
    formatStorageSizes(h.storageDir.sizesByKey),
    legacyDuplication,
  ]
    .filter((part): part is string => Boolean(part))
    .join("; ")})`;
}

async function confirmBinaryDownloadDespitePluginSkew(
  report: DiagnosticReport,
  argv: string[],
): Promise<boolean> {
  const skews = findPluginCliVersionSkews(report);
  if (skews.length === 0) return true;

  log.warn("Plugin/CLI version mismatch detected before binary download:");
  for (const skew of skews) {
    log.warn(`  ${skew.scope}: ${skew.message}`);
    log.warn(`  ${skew.remediation}`);
  }
  log.warn(
    "A newly cached binary will not be used by the older plugin until the plugin is updated.",
  );

  const decision = doctorSkewBinaryDownloadDecision(argv);
  if (decision === "proceed") {
    log.info("Proceeding because --yes/-y was provided.");
    return true;
  }
  if (decision === "skip") {
    log.info(
      `Skipped binary download. Update the plugin to ${report.cliVersion} as described above, then rerun \`${CLI} doctor --fix\`.`,
    );
    return false;
  }
  return confirm(
    "Download/cache the CLI-matching binary anyway for after you update the plugin?",
    false,
  );
}

function ensureStorageDirsForRegisteredPlugins(adapters: HarnessAdapter[]): {
  created: number;
  errors: number;
} {
  const summary = { created: 0, errors: 0 };

  for (const adapter of adapters) {
    let storageDir: string | undefined;
    try {
      if (!adapter.isInstalled() || !adapter.hasPluginEntry()) continue;
      storageDir = adapter.getStorageDir();
      if (existsSync(storageDir)) continue;
      mkdirSync(storageDir, { recursive: true });
      summary.created += 1;
      log.success(`${adapter.displayName}: created AFT storage directory at ${storageDir}`);
    } catch (err) {
      summary.errors += 1;
      log.error(
        `${adapter.displayName}: failed to create AFT storage directory: ${formatFsError(err, storageDir)}`,
      );
    }
  }

  return summary;
}

async function clearPluginCache(
  adapter: HarnessAdapter,
  includeBytes: boolean,
): Promise<{ action: "cleared" | "not_applicable" | "not_found" | "error"; bytes: number }> {
  const info = adapter.getPluginCacheInfo();
  const bytes = info.exists ? dirSize(info.path) : 0;
  const result = await adapter.clearPluginCache(true);

  if (result.legacy_path_cleared) {
    log.success(`${adapter.displayName}: legacy_path_cleared at ${result.legacy_path_cleared}`);
  }

  if (result.action === "cleared" || result.action === "legacy_path_cleared") {
    const suffix = includeBytes ? `, reclaimed ${formatBytes(bytes)}` : "";
    log.success(`${adapter.displayName}: cleared plugin cache at ${result.path}${suffix}`);
    return { action: "cleared", bytes };
  }
  if (result.action === "not_applicable") {
    log.info(`${adapter.displayName}: no user-managed plugin cache to clear`);
    return { action: "not_applicable", bytes: 0 };
  }
  if (result.action === "not_found") {
    log.info(`${adapter.displayName}: no plugin cache found at ${result.path}`);
    return { action: "not_found", bytes: 0 };
  }
  if (result.action === "error") {
    log.error(
      `${adapter.displayName}: cache clear failed: ${
        result.error ? formatFsError(new Error(result.error), result.path) : "unknown"
      }`,
    );
    return { action: "error", bytes: 0 };
  }

  return { action: "not_found", bytes: 0 };
}

function reportLspCacheClear(cleanup: ClearResult): void {
  if (cleanup.cleared.length === 0) {
    log.info("LSP install cache: nothing to clear, reclaimed 0 B");
  } else {
    log.success(
      `LSP install cache: cleared ${cleanup.cleared.length} install(s), reclaimed ${formatBytes(cleanup.totalBytes)}`,
    );
  }
  for (const err of cleanup.errors) {
    log.error(
      `LSP install cache: failed to remove ${err.path}: ${formatFsError(new Error(err.error), err.path)}`,
    );
  }
}

export async function fixPluginEntries(
  adapters: HarnessAdapter[],
): Promise<{ changed: number; errors: number }> {
  const summary = { changed: 0, errors: 0 };
  for (const adapter of adapters) {
    const result = await maybeFixPlugin(adapter);
    summary.changed += result.changed;
    summary.errors += result.errors;
  }
  return summary;
}

async function maybeFixPlugin(
  adapter: HarnessAdapter,
): Promise<{ changed: number; errors: number }> {
  const summary = { changed: 0, errors: 0 };
  if (!adapter.isInstalled()) return summary;
  if (!adapter.hasPluginEntry() || adapterConfigNeedsUpdate(adapter)) {
    log.info(`${adapter.displayName}: attempting to register or update plugin config…`);
    const result = await adapter.ensurePluginEntry({ doctor: true });
    if (result.ok) {
      if (result.action === "added" || result.action === "updated") summary.changed += 1;
      log.success(`${adapter.displayName}: ${result.message}`);
    } else {
      summary.errors += 1;
      log.error(`${adapter.displayName}: ${result.message}`);
    }
  }
  // TUI sidebar entry is setup/doctor-owned, so runtime startup never reverses
  // a user's deliberate removal. Explicit --fix may register or update it.
  if (
    adapter.ensureTuiPluginEntry &&
    adapter.hasTuiPluginEntry &&
    adapter.tuiPluginEntryApplies?.() !== false
  ) {
    const hasTuiEntry = adapter.hasTuiPluginEntry();
    if (!hasTuiEntry || adapterConfigNeedsUpdate(adapter, true)) {
      const result = await adapter.ensureTuiPluginEntry({ doctor: true });
      if (result.ok && (result.action === "added" || result.action === "updated")) {
        summary.changed += 1;
        log.success(`${adapter.displayName}: ${result.message}`);
      } else if (!result.ok) {
        summary.errors += 1;
        log.error(`${adapter.displayName}: ${result.message}`);
      }
    }
  }
  return summary;
}

function describeAdapterInstallHint(kind: string): string {
  if (kind === "opencode") return "https://opencode.ai/docs/install";
  if (kind === "pi") return "https://github.com/badlogic/pi-mono";
  if (kind === "omp") return "https://omp.sh";
  return "(unknown harness)";
}

function formatStorageSizes(sizes: Record<string, number>): string {
  const projectParts = Object.entries(sizes)
    .filter(([key, size]) => key !== "logs" && size > 0)
    .map(([key, size]) => `${key}: ${formatBytes(size)}`);
  const logsSize = sizes.logs ?? 0;
  const parts = [...projectParts];
  if (logsSize > 0) parts.push(`logs: ${formatBytes(logsSize)}`);
  if (projectParts.length > 0) return parts.join(", ");
  return logsSize > 0 ? `${parts[0]}; no project data yet` : "empty";
}

function formatLegacyDuplication(
  summary: DiagnosticReport["harnesses"][number]["storageDir"]["legacyDuplication"],
): string | null {
  if (!summary || summary.totalPartitions === 0) return null;
  const byHarness = summary.byHarness
    .map(
      (entry) => `${entry.harness}: ${entry.partitions} partition(s) / ${formatBytes(entry.bytes)}`,
    )
    .join("; ");
  return `legacy duplication: ${summary.totalPartitions} partition(s), ${formatBytes(summary.totalBytes)} total [${byHarness}]`;
}

interface IssueReviewFile {
  path: string;
  realPath: string;
}

function isInteractiveTerminal(): boolean {
  return process.stdin.isTTY === true && process.stdout.isTTY === true;
}

export function renderIssueDescription(description: string): string {
  let longestBacktickRun = 0;
  for (const match of description.matchAll(/`+/g)) {
    longestBacktickRun = Math.max(longestBacktickRun, match[0].length);
  }
  const fence = "`".repeat(Math.max(3, longestBacktickRun + 1));
  return `${fence}\n${description}\n${fence}`;
}

function issueDescriptionSummaryFromBody(body: string): string {
  const lines = body.split(/\r?\n/);
  const descriptionStart = lines.findIndex((line) => line.trim() === "## Description");
  if (descriptionStart !== -1) {
    const parts: string[] = [];
    let descriptionFence: string | null = null;
    for (let i = descriptionStart + 1; i < lines.length; i += 1) {
      const trimmed = lines[i].trim();
      if (trimmed.startsWith("## ")) break;
      if (!trimmed) continue;
      if (descriptionFence === null && parts.length === 0 && /^`{3,}$/.test(trimmed)) {
        descriptionFence = trimmed;
        continue;
      }
      if (descriptionFence !== null && trimmed === descriptionFence) break;
      parts.push(trimmed);
      if (parts.join(" ").length >= 72) break;
    }
    const summary = parts.join(" ").replace(/\s+/g, " ").trim();
    if (summary) return summary;
  }

  return (
    lines
      .map((line) => line.trim())
      .find((line) => line.length > 0 && !line.startsWith("#") && !line.startsWith("```")) ??
    "diagnostic report"
  );
}

export function deriveIssueTitleFromBody(body: string): string {
  const summary = issueDescriptionSummaryFromBody(sanitizeContent(body));
  return sanitizeContent(`AFT issue: ${summary.slice(0, 72)}`);
}

function writeIssueReviewFile(body: string): IssueReviewFile | null {
  let reviewDir: string | null = null;
  try {
    reviewDir = mkdtempSync(join(tmpdir(), "aft-issue-"));
    if (process.platform !== "win32") {
      chmodSync(reviewDir, 0o700);
    }
    const outPath = join(reviewDir, "issue.md");
    writeFileSync(outPath, `${body}\n`, { encoding: "utf8", mode: 0o600, flag: "wx" });
    return { path: outPath, realPath: realpathSync(outPath) };
  } catch (err) {
    if (reviewDir) {
      try {
        rmSync(reviewDir, { recursive: true, force: true });
      } catch {
        // ignore cleanup failures after a failed review-file write
      }
    }
    log.error(
      `Failed to write sanitized issue report: ${err instanceof Error ? err.message : String(err)}`,
    );
    return null;
  }
}

function readReviewedIssueFile(reviewFile: IssueReviewFile): string | null {
  try {
    const realPath = realpathSync(reviewFile.path);
    if (realPath !== reviewFile.realPath) {
      log.error(`Review file path changed before filing; refusing to read ${reviewFile.path}.`);
      return null;
    }
    return readFileSync(reviewFile.path, "utf8");
  } catch (err) {
    log.error(
      `Failed to read reviewed issue report: ${err instanceof Error ? err.message : String(err)}`,
    );
    return null;
  }
}

async function promptForIssueSession(adapter: HarnessAdapter): Promise<RecentSession | null> {
  const sessions = listRecentSessions(adapter);
  if (sessions.length === 0) return null;

  const allLogsValue = "__all__";
  const selected = await selectOne("Is this issue about a specific session?", [
    { label: "General — not session-specific (include all logs)", value: allLogsValue },
    ...sessions.map((session) => ({
      label: truncateTitle(session.title),
      value: session.id,
      hint: shortSessionId(session.id),
    })),
  ]);

  if (selected === allLogsValue) return null;
  return sessions.find((session) => session.id === selected) ?? null;
}

function shortSessionId(id: string): string {
  const bareId = id.replace(/^ses_/, "");
  return bareId.length <= 12 ? bareId : bareId.slice(0, 12);
}

/** Select matching lines across log history; the most recent lines may belong to other sessions. */
export function collectIssueLog(
  path: string,
  selectedSession: RecentSession | null,
): {
  logText: string;
  errors: string;
  notice: string;
} {
  if (!selectedSession) {
    return { logText: tailLogFile(path, 200), errors: tailLogFile(path, 4000), notice: "" };
  }
  const scoped = readSessionLog(path, selectedSession);
  return {
    logText: scoped.lines.join("\n"),
    errors: scoped.errors.join("\n"),
    notice: [
      ...(scoped.boundHit ? ["[scan limit reached; older session lines may be missing]"] : []),
      ...(scoped.lines.length === 0 ? ["[no lines found for selected session]"] : []),
    ].join("\n"),
  };
}

/** Collect engine history separately because plugin logs no longer duplicate it. */
export function collectIssueEngineLog(
  path: string,
  selectedSession: RecentSession | null,
  issuer?: string,
) {
  const result = readLogHistory(engineLogFiles(dirname(path)), selectedSession, undefined, issuer);
  return {
    logText: result.lines.join("\n"),
    errors: result.errors.join("\n"),
    notice: result.boundHit ? "[scan limit reached; older engine lines may be missing]" : "",
  };
}

function diagnosticProjectRoots(adapters: HarnessAdapter[], report: DiagnosticReport): string[] {
  return [
    ...adapters.flatMap((adapter) =>
      projectRootsFromValue(readJsoncFile(adapter.detectConfigPaths().aftConfig).value),
    ),
    ...projectRootsFromValue(report),
  ];
}

/**
 * `aft doctor --issue` flow — collect diagnostics, sanitize user paths,
 * prompt for an issue description, optionally file via `gh`.
 */
async function runIssueFlow(argv: string[]): Promise<number> {
  intro(`${CLI} doctor --issue`);

  if (!isInteractiveTerminal()) {
    note(
      `Non-interactive terminal — not collecting or filing automatically. Run \`${CLI} doctor --issue\` from an interactive terminal so you can describe and review the report before filing.`,
      "Manual filing",
    );
    outro("Done.");
    return 0;
  }

  const adapters = await resolveAdaptersForCommand(argv, {
    allowMulti: false,
    verb: "include in the issue",
  });

  const description = await text("Describe the problem you're running into:", {
    placeholder: "What happened? What did you expect? Steps to reproduce…",
    validate: (value) =>
      value.trim().length === 0 ? "Please enter a short description." : undefined,
  });

  const selectedSession = await promptForIssueSession(adapters[0]);
  const selectedBareSessionId = selectedSession?.id.replace(/^ses_/, "") ?? null;

  const report = await collectDiagnostics(adapters);

  const sanitizeContext = {
    projectRoots: [
      ...diagnosticProjectRoots(adapters, report),
      ...adapters.flatMap((adapter) => projectRootsFromValue(listRecentSessions(adapter))),
    ],
  };

  const logResults = adapters.flatMap((adapter) => {
    const path = adapter.getLogFile();
    const { logText, errors, notice } = collectIssueLog(path, selectedSession);
    // OMP uses the Pi plugin, which binds native routes as `pi`.
    const issuer = adapter.kind === "omp" ? "pi" : adapter.kind;
    const engine = collectIssueEngineLog(path, selectedSession, issuer);
    return [
      {
        section: `#### ${adapter.displayName} log (${path})\n\n${notice}\n\`\`\`\n${logText || "<no log output>"}\n\`\`\`\n`,
        errors,
      },
      {
        section: `#### Engine logs (${dirname(path)})\n\n${engine.notice}\n\`\`\`\n${engine.logText || "<no log output>"}\n\`\`\`\n`,
        errors: engine.errors,
      },
    ];
  });
  const logSections = logResults.map((result) => result.section).join("\n");
  const recentErrorLines = extractRecentErrors(
    logResults.map((result) => sanitizeContent(result.errors, sanitizeContext)).join("\n"),
    20,
  );
  const recentErrorsSection =
    recentErrorLines.length === 0
      ? "_No error-shaped log lines found in recent history._"
      : ["```", recentErrorLines.join("\n"), "```"].join("\n");

  const toolFailuresSection = buildRecentAftToolFailuresSectionFromLog();

  const rawBody = [
    "## Description",
    renderIssueDescription(description),
    "",
    "## Environment",
    `- AFT CLI: v${report.cliVersion}`,
    `- AFT binary: ${report.binaryVersion ?? "unknown"}`,
    `- OS: ${report.platform} ${report.arch}`,
    `- Node: ${report.nodeVersion}`,
    ...(selectedSession
      ? [`- Session: ses_${selectedBareSessionId} (${truncateTitle(selectedSession.title)})`]
      : []),
    "",
    "## Diagnostics",
    renderDiagnosticsMarkdown(report),
    "",
    "## Recent errors (last 20, sanitized)",
    recentErrorsSection,
    "",
    toolFailuresSection,
    "",
    selectedSession
      ? `## Logs (last 200 lines per source for session ${selectedSession.id}; project ${selectedSession.projectRoot ?? "unknown"}, ${selectedSession.startedAt !== undefined ? new Date(selectedSession.startedAt).toISOString() : "unknown start"}–${new Date(selectedSession.lastActivity).toISOString()})`
      : "## Logs (last 200 lines per source)",
    logSections,
    "_Usernames and home paths have been stripped from this report._",
  ].join("\n");

  // Sanitize the entire body (catches any path leakage from sections that
  // weren't already passed through sanitizeContent — diagnostics markdown,
  // description, etc.) and then cap it to GitHub's ~64KB issue-body
  // limit. The cap only shrinks the main `## Logs (last...` block, so
  // the Description/Environment/Diagnostics/Recent errors sections are
  // preserved intact.
  const body = capBodyToGithubLimit(sanitizeContent(rawBody, sanitizeContext));

  const reviewFile = writeIssueReviewFile(body);
  if (!reviewFile) {
    outro("Done — could not write the issue report.");
    return 1;
  }
  const outPath = reviewFile.path;
  log.success(`Wrote sanitized issue body to ${outPath}`);
  note(
    `Open and review the report before filing:\n  ${outPath}\n\nHome paths and your username have been stripped, but it still contains log lines and file paths from your project. Edit the file to remove anything you don't want public — your edits are used when you confirm below.`,
    "Review before filing",
  );

  // Never file automatically. Only file after the user confirms they have
  // reviewed (and possibly edited) the on-disk report.
  const proceed = await confirm(
    "Have you reviewed the report above? File it as a GitHub issue now?",
    false,
  );
  if (!proceed) {
    note(
      `No issue filed. When ready, file manually at\nhttps://github.com/cortexkit/aft/issues/new and paste the contents of ${outPath}.`,
      "Skipped",
    );
    outro("Done.");
    return 0;
  }

  // Re-read the file so any edits the user made during review are filed, and
  // re-sanitize + re-cap as defense-in-depth in case editing reintroduced a
  // home path or pushed the body over GitHub's limit. The filed title is also
  // derived from this reviewed body so edited-out secrets cannot survive in it.
  const reviewedBody = readReviewedIssueFile(reviewFile);
  if (reviewedBody === null) {
    note(
      "No issue filed. Please review the report path above and file manually if needed.",
      "Skipped",
    );
    outro("Done.");
    return 1;
  }
  const finalBody = capBodyToGithubLimit(sanitizeContent(reviewedBody, sanitizeContext));
  const finalTitle = deriveIssueTitleFromBody(finalBody);

  if (isGhInstalled()) {
    log.info("Opening GitHub issue via `gh`…");
    const result = createGitHubIssue("cortexkit/aft", finalTitle, finalBody);
    if (result.url) {
      log.success(`Issue filed: ${result.url}`);
      openBrowser(result.url);
      outro("Done.");
      return 0;
    }
    log.warn(`gh failed: ${result.stderr ?? "unknown error"}. Falling back to browser.`);
  }

  const fallback = `https://github.com/cortexkit/aft/issues/new?title=${encodeURIComponent(finalTitle)}&body=${encodeURIComponent(finalBody)}`;
  log.info("Opening GitHub issue form in your browser…");
  openBrowser(fallback);
  note(
    `If the browser didn't open, the sanitized body is at ${outPath}. Copy it into a new issue at https://github.com/cortexkit/aft/issues/new.`,
    "Fallback",
  );
  outro("Done.");
  return 0;
}
