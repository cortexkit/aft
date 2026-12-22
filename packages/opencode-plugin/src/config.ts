import { existsSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, parse as parsePath, resolve as resolvePath } from "node:path";
import {
  type AftConfigFileMigrationResult,
  CALLGRAPH_CHUNK_KEY,
  CARD_CHECK_VALUES,
  type CacheDirChoice,
  ConfigRejectedError,
  type ConfigTier,
  cardCheckDropReason,
  DATA_LAYER_RETIRED_PATHS,
  DEFAULT_DISABLED_TOOLS,
  DEFAULT_OUTSIDE_PROJECT,
  DEFAULT_PROJECT_FILTERS,
  DEFAULT_SANDBOX_PROFILES,
  DEFAULT_WORKER_WAIT_MAX_MS,
  deliverMigrationNoticeOnce,
  dropProjectFiltersOverride,
  dropSandboxEscapeOverride,
  hasMalformedCacheDirChoice,
  hasPendingWindowsUserConfigMove,
  IDLE_CHECKOUT_HOURS_MAX,
  IDLE_CHECKOUT_HOURS_MIN,
  isBlockedBashEnvKey,
  isCacheDirChoice,
  isProjectBlockedBashEnvKey,
  legacyConfigNoticeMessage,
  legacyProjectConfigLocationNotice,
  MIN_WORKER_WAIT_MAX_MS,
  malformedSecurityConfigErrors,
  mergeHarnessFileAccess,
  mergeIndexes,
  migrateAftConfigFile as migrateLegacyAftConfigFile,
  noticeDigest,
  noticeProjection,
  nullSettingPath,
  OUTSIDE_PROJECT_VALUES,
  PI_ONLY_KEYS,
  PROJECT_FILTERS_VALUES,
  type ProjectFilters,
  partitionProjectDisables,
  REMOVED_DATA_LAYER_PATHS,
  REMOVED_PROVIDER_ENV_PATHS,
  type ResolvedIndexesConfig,
  readConfigTiers,
  removedConfigKeyErrors,
  resolveCortexKitConfigPaths,
  resolveCortexKitUserConfigReadPath,
  resolveIndexes,
  resolveLegacyAftConfigSources,
  resolveProjectConfigReadPath,
  SANDBOX_ESCAPE_VALUES,
  SANDBOX_MODES,
  semanticCostNotice,
  sortedUnique,
  stripHarnessSpecificConfigKeys,
  stripJsoncSymbols,
  suppliesSemanticIndexInput,
  translateConfigDocument,
  USER_ONLY_CONFIG_REASON,
  unionDisabledTools,
  validateResolvedConfig,
} from "@cortexkit/aft-bridge";
import { parse as parseJsonc } from "comment-json";
import { z } from "zod";

import { error, log, warn } from "./logger.js";

export { ConfigRejectedError } from "@cortexkit/aft-bridge";

const ACTIVE_HARNESS = "opencode";

function isConfigRecord(value: unknown): value is Record<string, unknown> {
  // comment-json boxes scalar roots; they are not configuration objects.
  return Object.prototype.toString.call(value) === "[object Object]";
}

function normalizeConfigForActiveHarness(value: unknown): unknown {
  const config = stripHarnessSpecificConfigKeys(value, PI_ONLY_KEYS);
  if (!isConfigRecord(config) || !isConfigRecord(config.harnesses)) return config;

  const override = config.harnesses[ACTIVE_HARNESS];
  return {
    ...config,
    // Only the active harness participates in value validation and merging.
    // User-config key names are checked before this filter so an inactive
    // harness block cannot hide a misspelled cache location.
    harnesses:
      override === undefined
        ? {}
        : { [ACTIVE_HARNESS]: stripHarnessSpecificConfigKeys(override, PI_ONLY_KEYS) },
  };
}

function warnIgnoredNestedHarnesses(rawConfig: Record<string, unknown>, configPath: string): void {
  const override = isConfigRecord(rawConfig.harnesses)
    ? rawConfig.harnesses[ACTIVE_HARNESS]
    : undefined;
  if (isConfigRecord(override) && Object.hasOwn(override, "harnesses")) {
    warn(
      `Ignoring nested harnesses in harnesses.${ACTIVE_HARNESS} from ${configPath}; harness overrides cannot recurse`,
    );
  }
}

// ---------------------------------------------------------------------------
// Zod schema
// ---------------------------------------------------------------------------

const FormatterEnum = z.enum([
  "biome",
  "oxfmt",
  "prettier",
  "deno",
  "ruff",
  "black",
  "rustfmt",
  "goimports",
  "gofmt",
  "nixfmt",
  "none",
]);

const CheckerEnum = z.enum([
  "tsc",
  "tsgo",
  "biome",
  "pyright",
  "ruff",
  "cargo",
  "go",
  "staticcheck",
  "none",
]);

/** How configure-time missing-tool warnings reach the user. Default: toast (no chat transcript). */
export const ConfigureWarningsDeliveryEnum = z.enum(["toast", "log", "chat"]);
export type ConfigureWarningsDelivery = z.infer<typeof ConfigureWarningsDeliveryEnum>;

const SemanticBackendEnum = z.enum(["fastembed", "openai_compatible", "ollama", "synapse"]);
const IndexKindSchema = z.enum(["search", "semantic", "callgraph"]);

function isSupportedAbsoluteIndexPath(path: string): boolean {
  if (path === "~" || path.startsWith("~/") || path.startsWith("~\\")) {
    return isAbsolute(homedir());
  }
  return isAbsolute(path);
}

const IndexRootSchema = z
  .object({
    path: z.string().refine(isSupportedAbsoluteIndexPath, {
      message: "index.roots path must be absolute after ~ expansion",
    }),
    indexes: z.array(IndexKindSchema).min(1, "index.roots indexes must be non-empty"),
  })
  .superRefine(({ indexes }, context) => {
    if (new Set(indexes).size !== indexes.length) {
      context.addIssue({
        code: "custom",
        message: "index.roots indexes must not contain duplicates",
      });
    }
  })
  .transform(({ path, indexes }) => ({
    path,
    indexes: (["search", "semantic", "callgraph"] as const).filter(
      (kind) => indexes.includes(kind) || (kind === "search" && indexes.includes("semantic")),
    ),
  }));

const IndexConfigSchema = z.object({
  roots: z.array(IndexRootSchema).optional(),
});

const SemanticConfigSchema = z.object({
  /** Semantic backend type: local fastembed, OpenAI-compatible API, Ollama, or Synapse over SubC. */
  backend: SemanticBackendEnum.optional(),
  /** Model identifier passed to the selected semantic backend. */
  model: z.string().trim().min(1).optional(),
  /** Base URL of the backend API endpoint. */
  base_url: z.string().trim().min(1).optional(),
  api_key: z.string().optional(),
  /**
   * Background embedding request floor in milliseconds. HTTP batch deadlines
   * scale above it from the successful per-item latency EMA.
   */
  timeout_ms: z.number().int().positive().optional(),
  /** Interactive query embedding deadline in milliseconds (clamped to 500..15000). */
  query_timeout_ms: z.number().int().positive().optional(),
  /**
   * Query-only task instruction: "auto" (model-family recipe), "off", or literal
   * task text. Never changes document vectors or the index fingerprint.
   */
  query_instruction: z.string().trim().min(1).optional(),
  /** Maximum batch size used by the semantic pipeline. */
  max_batch_size: z.number().int().positive().optional(),
  /**
   * Whole-row input token budget for remote embedding backends; absent keeps the
   * MiniLM-era chunk caps. Fingerprinted: changing it rebuilds the index.
   */
  max_input_tokens: z.number().int().positive().optional(),
  /**
   * Most project files to embed (default 20000): a limit on embedding cost and
   * time; files past it are not embedded.
   */
  max_files: z.number().int().positive().optional(),
});

const RerankConfigSchema = z.object({
  /**
   * Reranker for the head of aft_search results: "off" (default), "onnx"
   * (local ONNX Runtime), "remote" (a Cohere-style /rerank endpoint) or
   * "synapse". Only prose questions are reranked. A project config may only
   * set "off".
   */
  backend: z.enum(["off", "onnx", "remote", "synapse"]).optional(),
  /**
   * Reranker model. For "onnx": bge-reranker-base (default),
   * bge-reranker-v2-m3, jina-reranker-v1-turbo or gte-reranker-modernbert-base.
   * Required for "remote" and "synapse". User config only.
   */
  model: z.string().trim().min(1).optional(),
  /** Base URL of the "remote" endpoint (AFT appends /rerank; tei+ for TEI). User config only. */
  endpoint: z.string().trim().min(1).optional(),
  api_key: z.string().optional(),
  /** How many leading results are reranked (default 20, at most 200). User config only. */
  top_n: z.number().int().positive().optional(),
  /** Reranking budget per search in milliseconds (default 1500). User config only. */
  timeout_ms: z.number().int().positive().optional(),
});

const SearchConfigSchema = z.object({
  /** Optional cross-encoder reranking of aft_search results. Default off. */
  rerank: RerankConfigSchema.optional(),
});

type RerankConfig = z.infer<typeof RerankConfigSchema>;

const LspExtensionSchema = z
  .string()
  .trim()
  .min(1)
  .refine((value) => value.replace(/^\.+/, "").length > 0, {
    message: "Extension must include characters other than leading dots",
  });

const LspServerEntrySchema = z.object({
  // Optional: when overriding a built-in server (e.g. `rust`) to tweak one
  // field, AFT inherits the built-in's extensions/binary. Requiring them here
  // silently dropped the whole `lsp` section on a partial override.
  extensions: z.array(LspExtensionSchema).min(1).optional(),
  binary: z.string().trim().min(1).optional(),
  args: z.array(z.string()).optional().default([]),
  root_markers: z.array(z.string().trim().min(1)).optional().default([".git"]),
  disabled: z.boolean().optional().default(false),
  /** Extra environment variables passed to the LSP server child process. */
  env: z.record(z.string().min(1), z.string()).optional(),
  /** JSON text passed as `initializationOptions` in the LSP `initialize` request. */
  initialization_options: z.string().optional(),
});

const LspConfigSchema = z.object({
  /** Process-wide server limit, including starts; projects may only lower it. */
  max_servers: z.number().int().nonnegative().optional(),
  worker_rust_analyzers: z.number().int().nonnegative().optional(),
  /** Minutes since the last AFT tool call on that repository; default 60. */
  idle_minutes: z
    .number()
    .int()
    .transform((value) => Math.min(1440, Math.max(5, value)))
    .optional(),
  idle_shutdown: z.boolean().optional(),
  servers: z.record(z.string().trim().min(1), LspServerEntrySchema).optional(),
  disabled: z.array(z.string().trim().min(1)).optional(),
  python: z.enum(["pyright", "ty", "auto"]).optional(),
  /**
   * Restore legacy edit behavior by waiting for inline LSP diagnostics on every
   * edit/write/apply_patch call unless the tool call overrides diagnostics.
   * Default: false.
   */
  diagnostics_on_edit: z.boolean().optional(),
  /**
   * Auto-install npm-distributed and GitHub-release language servers when
   * the project needs them. Default: true. Set false to require manual
   * install via PATH.
   */
  auto_install: z.boolean().optional(),
  /**
   * Supply-chain grace window. AFT only installs versions that have been
   * on the registry / GitHub releases for at least this many days, defending
   * against newly-published malicious versions that get yanked within hours
   * of detection. Default: 7. User pins via `lsp.versions` bypass this.
   */
  // grace_days must be >= 1 because grace_days: 0 disables
  // the supply-chain grace window entirely with no warning. Users debugging
  // can still bypass the grace per-package via `lsp.versions` pins, which is
  // a more explicit and auditable opt-out.
  grace_days: z.number().int().positive().optional(),
  /**
   * Per-package version pin map keyed by npm package or GitHub repo. Pins
   * bypass the grace filter and any weekly version recheck. Examples:
   *   { "typescript-language-server": "5.0.0" }
   *   { "clangd/clangd": "21.1.0" }
   */
  versions: z.record(z.string().trim().min(1), z.string().trim().min(1)).optional(),
});

const ExperimentalConfigSchema = z.object({
  lsp_ty: z.boolean().optional(),
});

/**
 * Graduated `bash` config. Replaces `experimental.bash.*` in v0.27.2.
 * Registration of the `bash` tool is controlled only by `disabled_tools`;
 * this block is the runtime configuration. Three shapes:
 *   - `bash: true`     → runtime on, all sub-features on (the default)
 *   - `bash: false`    → runtime gate off: bash operations report `bash_disabled`
 *   - `bash: { ... }`  → partial override; missing sub-keys default to true
 */
/**
 * The `bash.env` map. A name is refused at the tier it was written at: the
 * user's own file may set credentials and proxy settings, while a project may
 * not (and neither tier may set the names that hijack startup, redirect a
 * lookup root, corrupt Git, or drive AFT and its sandbox). Refusal rejects the
 * candidate instead of dropping a variable silently.
 */
const BashEnvSchema = z.record(z.string(), z.string()).superRefine((env, context) => {
  const names = Object.keys(env);
  for (const key of names) {
    if (isBlockedBashEnvKey(key)) {
      context.addIssue({
        code: "custom",
        path: [key],
        message: `bash.env key ${key} is blocked because it can alter startup or protected process state`,
      });
    }
  }
  // Two names that differ only by case collapse into one on Windows, so the
  // file would mean different things on different machines.
  const seen = new Map<string, string>();
  for (const key of names) {
    const folded = key.toUpperCase();
    const first = seen.get(folded);
    if (first !== undefined) {
      context.addIssue({
        code: "custom",
        path: [key],
        message: `bash.env keys ${first} and ${key} differ only by case; on Windows they would be the same variable`,
      });
    } else {
      seen.set(folded, key);
    }
  }
});

const BashFeaturesSchema = z.object({
  /** Runtime gate for every bash-execution operation. Default: true. */
  enabled: z.boolean().optional(),
  rewrite: z.boolean().optional(),
  compress: z.boolean().optional(),
  project_filters: z.enum(PROJECT_FILTERS_VALUES).optional(),
  background: z.boolean().optional(),
  /**
   * Permit an emergency, per-command host execution when the AFT transport is
   * unavailable. Every fallback command still requires a fresh host permission
   * prompt. Default: false.
   */
  host_fallback: z.boolean().optional(),
  /**
   * Allow OpenCode subagents to use real background bash (`background: true`
   * and auto-promotion). Default: true. When false, subagent background
   * requests are converted to synchronous foreground polling. Workers are
   * multi-turn and can use `bash_watch` to wait for completion; one-shot
   * subagents that do not wait can set this to false.
   * `bash_status({ taskId, exit: true, ... })` remains available for explicit waits.
   */
  subagent_background: z.boolean().optional(),
  /**
   * User-only. On OpenCode 2, compare the text of a command that AFT cannot
   * read with the permission rules instead of always asking. Default false.
   */
  match_unreadable_text: z.boolean().optional(),
  /**
   * Detach a wait:true bash call when a new user message arrives. Default: true.
   * Set false to keep the wait blocking; a message containing `&detach` still
   * forces detachment; a token-only message becomes `(requested background detach)`.
   */
  detach_on_user_message: z.boolean().optional(),
  changed_files: z.enum(["off", "list", "diff"]).optional(),
  db_schema_hints: z.boolean().optional(),
  long_running_reminder_enabled: z.boolean().optional(),
  long_running_reminder_interval_ms: z.number().int().positive().optional(),
  /**
   * How long foreground bash blocks before auto-promoting the task to
   * background. Default 15000ms; values below the 5000ms floor are clamped up.
   */
  foreground_wait_window_ms: z.number().int().positive().optional(),
  /** Maximum synchronous bash_watch wait in milliseconds; clamped to 1000..1800000. Default 120000. */
  watch_sync_max_ms: z.number().int().positive().optional(),
  /**
   * Longest a delegated worker's wait on one command blocks before control
   * returns to it: a bash_watch without a timeout, or a blocking bash call.
   * The command keeps running in the background. Default 1800000 (30 minutes);
   * values below 60000 are a config error.
   */
  worker_wait_max_ms: z
    .number()
    .int()
    .min(MIN_WORKER_WAIT_MAX_MS, {
      message: `bash.worker_wait_max_ms must be at least ${MIN_WORKER_WAIT_MAX_MS}`,
    })
    .optional(),
  memory_limit_mib: z.number().int().min(1).max(4_294_967_295).optional(),
  /** Linux daemon scopes are on by default. Projects cannot change this containment. */
  linux_scope: z.boolean().optional(),
  /** User-only scope ceiling without an explicit timeout, in seconds. Default 86400. */
  linux_scope_max_runtime_secs: z.number().int().min(1).max(4_294_967_295).optional(),
  /** macOS agent commands do not inherit the supervisor's privacy grants. Default false. */
  disclaim_privacy: z.boolean().optional(),
  // Pi-only registration fallback. OpenCode accepts this shared config key but
  // never registers a PowerShell tool.
  powershell_tool: z.boolean().optional(),
  /**
   * Fixed extra variables for each local bash command. User and project
   * tiers both set it; a project's names apply only while the project is
   * trusted, and a user value wins for the same name.
   */
  env: BashEnvSchema.optional(),
  /** User-only names whose `bash.env` value is also sent to a `runon` job. */
  runon_env: z.array(z.string().min(1)).optional(),
});

const BashConfigSchema = BashFeaturesSchema;

const ShellEnvProviderSchema = z
  .object({
    kind: z.enum(["mise", "direnv", "custom"]),
    command: z
      .array(z.string().refine((arg) => !arg.includes("\0")))
      .min(1)
      .optional(),
    timeout_ms: z.number().int().min(100).max(10000).default(2000),
    watch: z.array(z.string()).default([]),
  })
  .strict()
  .superRefine((provider, context) => {
    if (provider.kind !== "custom" && provider.watch.length > 0)
      context.addIssue({
        code: "custom",
        path: ["watch"],
        message: "invalid_security_config:shell.env_provider.watch",
      });
    if (provider.kind === "custom" && provider.command === undefined)
      context.addIssue({
        code: "custom",
        message: "shell.env_provider.command is required for custom",
      });
    if (provider.command?.[0] === "")
      context.addIssue({
        code: "custom",
        message: "shell.env_provider.command must be a nonempty argv without NUL bytes",
      });
    if (process.platform === "win32" && provider.kind === "direnv")
      context.addIssue({
        code: "custom",
        message: "shell.env_provider: direnv is not supported on Windows; use mise or custom",
      });
  });
const ShellConfigSchema = z.object({ env_provider: ShellEnvProviderSchema.optional() }).strict();

const SandboxConfigSchema = z.object({
  escape: z.enum(SANDBOX_ESCAPE_VALUES).optional(),
  /** Project overrides may only harden a role's user-selected profile. */
  profile: z
    .object({
      worker: z.enum(SANDBOX_MODES).optional(),
      head: z.enum(SANDBOX_MODES).optional(),
    })
    .optional(),
  /** Additional absolute directories where sandboxed commands may write. User config only. */
  // (write_allow weakens confinement, so it never merges from project tier.)
  write_allow: z.array(z.string()).optional(),
  /** Additional absolute paths sandboxed commands may not read. Project config may add entries. */
  read_deny: z.array(z.string()).optional(),
});

const BridgeConfigSchema = z.object({
  /**
   * Per-request bridge transport timeout in milliseconds. Default: 30000.
   * Raise on slow filesystems (WSL/DrvFs/NFS) where cold `aft` operations exceed the default.
   */
  request_timeout_ms: z
    .number()
    .int()
    .min(1000, { message: "bridge.request_timeout_ms must be at least 1000" })
    .optional(),
});

const SubcConfigSchema = z.object({
  /**
   * Absolute path to the Subconscious (subc) daemon connection file. When PRESENT
   * (and non-empty), the plugin talks to AFT as a daemon-supervised module over
   * subc instead of spawning the `aft` binary; ABSENT/empty ⇒ standalone NDJSON
   * (the default). USER/global-tier ONLY — a project config must never redirect
   * transport (enforced by getStrippedTopLevelKeys). No auto-derive: the macOS
   * plugin process has no XDG_RUNTIME_DIR, so an auto-derived path would silently
   * diverge from the daemon's. The macOS default is
   * `~/.local/share/cortexkit/run/subc-connection.json`.
   */
  connection_file: z.string().optional(),
  /**
   * Enable the client-side root reaper. This is a user-tier switch; project
   * config is rejected from the merge so a repository cannot enable or disable
   * lifecycle cleanup for the user's host process.
   */
  client_reaper: z.boolean().optional(),
});

const GhShimConfigSchema = z.object({
  /** User-tier AFT image used by the managed `gh` entry. Defaults to the running image. */
  binary_path: z
    .string()
    .trim()
    .refine(isAbsolute, "gh_shim.binary_path must be absolute")
    .optional(),
});

/**
 * `remote_exec`: whether bash calls may ask, with `runon`, to run on the remote
 * build server. USER-tier only, except that a project may turn it off for
 * itself (never on). `default_demand` is the runner demand a `runon` call
 * without specifics runs under; it never makes a call remote by itself.
 */
const RemoteExecConfigSchema = z.object({
  enabled: z.boolean().optional(),
  default_demand: z.string().optional(),
});

const GithubConfigSchema = z.object({
  /** Interpose the governed `gh` shim in agent child PATHs. Default: true. */
  shim: z.boolean().optional(),
  /** Allow structured issue:// and pr:// reads. Default: false. */
  read: z.boolean().optional(),
  /** Allow issue and pull-request comment writes (implies read). Default: false. */
  write: z.boolean().optional(),
});

const IndexesConfigSchema = z.object({
  /**
   * Trigram index for indexed grep/glob and the lexical search lane. Default:
   * true. With false, no text index is built, and grep and glob walk the folder.
   */
  trigram: z.boolean().optional(),
  /** Semantic (embedding) index for the semantic search lane. Default: true. */
  semantic: z.boolean().optional(),
  /** Persisted call-graph store for callgraph queries and enrichment. Default: true. */
  callgraph: z.boolean().optional(),
});

const GitCoAuthorSchema = z
  .string()
  .trim()
  .refine(
    (value) =>
      value === "off" || value === "auto" || /^[^<>\r\n]+\s+<[^<>\s@]+@[^<>\s@]+>$/.test(value),
    "git.co_author must be 'off', 'auto', or an explicit 'Name <email>' identity",
  );

const GitConfigSchema = z.object({
  /** Attribution injected into Git commits made by AFT-spawned agent children. */
  co_author: GitCoAuthorSchema.optional(),
});

export const DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS = 120_000;
export const MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS = 10_000;
export const MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS = 600_000;

function clampInspectDiagnosticsTimeoutMs(value: number): number {
  return Math.min(
    MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    Math.max(MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS, value),
  );
}

const InspectConfigSchema = z.object({
  /** Master switch for the aft_inspect tool. Defaults to true. */
  enabled: z.boolean().optional(),
  /** Blocking diagnostics deadline in milliseconds (clamped to 10000..600000). */
  diagnostics_timeout_ms: z
    .number()
    .int()
    .positive()
    .optional()
    .transform((value) =>
      value === undefined ? undefined : clampInspectDiagnosticsTimeoutMs(value),
    ),
  /** Hard deadline for one Tier-2 pass. Default: 10 minutes. */
  tier2_pass_timeout_ms: z.number().int().positive().optional(),
  categories: z
    .object({
      diagnostics: z.boolean().optional(),
      todos: z.boolean().optional(),
      dead_code: z.boolean().optional(),
      unused_exports: z.boolean().optional(),
      duplicates: z.boolean().optional(),
      cycles: z.boolean().optional(),
      complexity: z.boolean().optional(),
    })
    .strict()
    .optional(),
  duplicates: z
    .object({
      expected_mirrors: z
        .array(
          z.strictObject({ source: z.string().trim().min(1), mirror: z.string().trim().min(1) }),
        )
        .optional(),
    })
    .optional(),
});

function clampIdleRootTtlMinutes(value: number): number {
  return Math.min(30, Math.max(5, value));
}

function clampIdleCheckoutHours(value: number): number {
  return Math.min(IDLE_CHECKOUT_HOURS_MAX, Math.max(IDLE_CHECKOUT_HOURS_MIN, value));
}

const IdleConfigSchema = z.object({
  /** Unbound-root artifact eviction idle window in minutes. Default 30; clamped to 5..=30. */
  root_ttl_minutes: z
    .number()
    .int()
    .optional()
    .transform((value) => (value === undefined ? undefined : clampIdleRootTtlMinutes(value))),
  /**
   * Hours without use after which a checkout counts as idle and drops its
   * in-memory index state. Default 168; clamped to 1..=8760. Replaces
   * `views.idle_checkout_hours`.
   */
  checkout_hours: z
    .number()
    .int()
    .optional()
    .transform((value) => (value === undefined ? undefined : clampIdleCheckoutHours(value))),
});

const BackupConfigSchema = z.object({
  /** Master switch for agent-facing undo backups. Defaults to true. */
  enabled: z.boolean().optional(),
  /** Per-file undo stack depth. Defaults to 20. */
  max_depth: z.number().int().positive().optional(),
  /** Skip backup capture above 64 MiB by default. Zero disables snapshots. */
  max_file_size: z.number().int().nonnegative().optional(),
});

export const PiToolPresentationEnum = z.enum(["top_level", "host_default"]);
export type PiToolPresentation = z.infer<typeof PiToolPresentationEnum>;

export const PiConfigSchema = z.object({
  /** Tool presentation mode for Pi/OMP harnesses. */
  tool_presentation: PiToolPresentationEnum.optional(),
  /** Plain Pi only: ask before outside-project access. Projects may only turn it on. */
  external_access_ask: z.boolean().optional(),
});
export type PiConfig = z.infer<typeof PiConfigSchema>;

const AftConfigFieldsSchema = z.object({
  secrets: z
    .object({
      local: z.object({ enabled: z.boolean().optional() }).strict().optional(),
    })
    .strict()
    .optional(),
  /**
   * Optional JSON Schema URL for editor tooling. Ignored by the plugin at
   * runtime — only present so VS Code/Cursor/etc. pick up the published
   * schema for autocomplete + validation. `aft setup` auto-inserts this.
   */
  $schema: z.string().optional(),
  /** Select the edit/read surface. `hashline` exposes tagged reads and `{ patch }` edits. */
  edit_mode: z.enum(["default", "hashline"]).optional(),
  /**
   * Whether to auto-format files after edits. Default: false — formatting can
   * reflow the file under the agent and stale the next edit's context. Opt in
   * with `true` if you want AFT to format after edits.
   */
  format_on_edit: z.boolean().optional(),
  /**
   * Let `read`, `aft_outline` and `aft_zoom` take a `ref` argument that reads a
   * file as it is at a git revision, from the repository's object store.
   * Default: false — the argument is not offered and a call passing it is refused.
   */
  revision_reads: z.boolean().optional(),
  /**
   * Maximum seconds an external formatter is allowed to run before AFT
   * kills it and reports `format_skipped_reason: "timeout"`. Bounded
   * 1..=600. Default: 10. Raise for slow formatters (e.g. ruff in large
   * Python projects); lower for tighter test loops.
   */
  formatter_timeout_secs: z.number().int().min(1).max(600).optional(),
  /** Auto-validate after edits: "syntax" (tree-sitter) or "full" (runs type checker). */
  validate_on_edit: z.enum(["syntax", "full"]).optional(),
  /**
   * Per-language formatter overrides. Keys: "typescript", "python", "rust",
   * "go", "nix". `nixfmt` is accepted only under the "nix" key; paired with
   * any other language it is refused (removing it restores that language's
   * formatter detection). `nixfmt` is never auto-detected — configuring it
   * under "nix" is the only way to run it.
   */
  formatter: z
    .record(z.string(), FormatterEnum)
    .optional()
    .superRefine((formatter, ctx) => {
      // nixfmt only ever formats Nix files. Under another language key it
      // would suppress that language's own formatter detection, so the pair
      // is refused at the config boundary (same rule the Rust resolver
      // applies); removing it restores detection for that language.
      for (const [language, value] of Object.entries(formatter ?? {})) {
        if (value === "nixfmt" && language !== "nix") {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            // Relative to the field: zod prefixes "formatter", so the
            // rendered issue path stays `formatter.<language>`.
            path: [language],
            message: `nixfmt formats Nix files only; formatter.${language} = "nixfmt" is refused (remove it to restore ${language} formatter detection)`,
          });
        }
      }
    }),
  /** Per-language type checker overrides. Keys: "typescript", "python", "rust", "go". */
  checker: z.record(z.string(), CheckerEnum).optional(),
  /**
   * How missing formatter/checker/LSP warnings are shown after configure.
   * - `toast`: 10s TUI toast (or HTTP show-toast when available); no session chat
   * - `log`: plugin log only
   * - `chat`: legacy ignored user messages in the session transcript
   *
   * There is no top-level `formatters` key — use `format_on_edit`, `formatter`, and
   * `checker` instead.
   */
  configure_warnings_delivery: ConfigureWarningsDeliveryEnum.optional(),
  /**
   * Tool names that are not registered. Every other AFT tool is registered.
   * When absent from the user config, defaults to ["aft_move", "aft_delete"];
   * an explicit list (including []) replaces that default. Host tool names
   * ("read", "grep", "bash", ...) leave the host's own tool in place. A
   * project config may only add names and cannot disable aft_safety or a
   * host tool slot.
   */
  disabled_tools: z.array(z.string()).optional(),
  /**
   * Restrict file operations to within the project root directory.
   * When true, write-capable commands reject paths outside project_root.
   * Default: false (matches OpenCode's built-in behavior).
   */
  file_access: z
    .object({ outside_project: z.enum(OUTSIDE_PROJECT_VALUES).optional() })
    .strict()
    .optional(),
  approvals: z
    .object({ card_check: z.enum(CARD_CHECK_VALUES).optional() })
    .strict()
    .optional(),
  /** Background indexes. Each defaults on; a project config can only turn one off. */
  indexes: IndexesConfigSchema.optional(),
  /** User-configured filesystem roots for indexed search; project config cannot change them. */
  index: IndexConfigSchema.optional(),
  /** Only the user config's top level may select this existing directory. Caches live in its `aft` child; an unavailable directory disables caches instead of writing them under the storage root. */
  storage: z
    .object({ cache_dir: z.custom<CacheDirChoice>(isCacheDirChoice).optional() })
    .optional(),
  /** User-base-only macOS file flush policy. Full drive-cache flushes default off. */
  durability: z.object({ macos_full_sync: z.boolean().optional() }).strict().optional(),
  /** Machine-local limits; only the user config base may select a profile. */
  memory: z.enum(["lean", "balanced"]).optional(),
  /** Codebase health inspection config. `inspect.enabled=false` makes aft_inspect report inspect_disabled. */
  inspect: InspectConfigSchema.optional(),
  /**
   * Idle windows: when the indexes of a root no session is using any more are
   * evicted, and when an unused checkout drops its in-memory index state. User
   * and project tiers, merged per key.
   */
  idle: IdleConfigSchema.optional(),
  /** Undo backup config. User-only: project config cannot disable or shrink a user's safety net. */
  backup: BackupConfigSchema.optional(),
  /** Native first-party bash sandbox. Write allowances are user-only; a project may enable but never disable. */
  sandbox: SandboxConfigSchema.optional(),
  /**
   * Bash runtime configuration (runtime gate + rewrite + compress + background).
   * Registration of `bash` and its companions is decided by `disabled_tools`.
   *
   * Accepts three shapes:
   *   - `true`  — runtime on, all sub-features on (the default)
   *   - `false` — runtime gate off; bash operations report `bash_disabled`
   *   - `{ enabled?, rewrite?, compress?, background?, ... }` — partial
   *     override; missing sub-keys default to `true`
   *
   * Replaces `experimental.bash.*`.
   */
  bash: BashConfigSchema.optional(),
  /** User-only, opt-in per-project shell environment export. */
  shell: ShellConfigSchema.optional(),
  /** Experimental opt-in features. Default: all false. */
  experimental: ExperimentalConfigSchema.optional(),
  /** User-defined and built-in LSP server configuration. */
  lsp: LspConfigSchema.optional(),
  /** Allow URL fetch tools to request private/link-local hosts. Default: false. */
  url_fetch_allow_private: z.boolean().optional(),
  /** External semantic backend configuration for embedding and retrieval. */
  semantic: SemanticConfigSchema.optional(),
  /** aft_search settings; a project config may only turn reranking off. */
  search: SearchConfigSchema.optional(),
  /** Auto-refresh OpenCode's cached @cortexkit/aft-opencode package when a newer channel version exists. */
  auto_update: z.boolean().optional(),
  /** Per-bridge transport timeout and stalled-connection handling; user-only across the shared pool. */
  bridge: BridgeConfigSchema.optional(),
  /** Subconscious daemon transport selection (USER-only; presence ⇒ subc mode). */
  subc: SubcConfigSchema.optional(),
  /** OpenCode 2 server used for permission prompts (USER-only). */

  /** User-only GitHub capability gates. */
  github: GithubConfigSchema.optional(),
  /** Managed `gh` shim binary override (user-only). Whether the shim is used is `github.shim`. */
  gh_shim: GhShimConfigSchema.optional(),
  /** Remote runs requested per bash call with `runon` (user-only; a project may only turn it off). */
  remote_exec: RemoteExecConfigSchema.optional(),
  /** Agent-child Git attribution. Project config may override user config. */
  git: GitConfigSchema.optional(),
  /** Pi and OMP harness-specific configuration. */
  pi: PiConfigSchema.optional(),
});

const HarnessOverrideSchema = z.preprocess((value) => {
  if (!isConfigRecord(value) || !Object.hasOwn(value, "harnesses")) return value;
  const { harnesses: _nestedHarnesses, ...override } = value;
  return override;
}, AftConfigFieldsSchema.strict());

export const AftConfigSchema = z.preprocess(
  normalizeConfigForActiveHarness,
  AftConfigFieldsSchema.extend({
    harnesses: z.record(z.string(), HarnessOverrideSchema).optional(),
  }).strict(),
);

type ParsedAftConfig = z.infer<typeof AftConfigSchema>;
// In-memory callers can still pass the former shorthand to the merge helpers.
export type AftConfig = Omit<ParsedAftConfig, "bash"> & {
  bash?: ParsedAftConfig["bash"] | boolean;
};
/**
 * `remote_exec` after the tiers are merged: `project_off` records that a
 * project config turned remote runs off, so a `runon` call can be refused with
 * that reason. It is set by the merge, never read from a file.
 */
export type MergedRemoteExecConfig = NonNullable<AftConfig["remote_exec"]> & {
  project_off?: boolean;
};
export type GithubConfig = z.infer<typeof GithubConfigSchema>;

export interface ResolvedGithubConfig {
  shim: boolean;
  read: boolean;
  write: boolean;
}

/** Resolve GitHub capability leaves and the write-implies-read safety rule. */
export function resolveGithubConfig(config: AftConfig): ResolvedGithubConfig {
  const write = config.github?.write === true;
  return {
    shim: config.github?.shim ?? false,
    read: (config.github?.read ?? false) || write,
    write,
  };
}

/**
 * Whether a tool is registered, for description wording only (for example,
 * whether to mention `aft_zoom`). Registration itself goes through
 * {@link resolvedDisabledTools}, which refuses a config without a resolved list.
 */
export function toolEnabled(config: AftConfig, toolName: string): boolean {
  return !(config.disabled_tools ?? []).includes(toolName);
}

/**
 * The resolved disabled list. `loadAftConfig` always sets it; a config that
 * reaches registration without it is rejected instead of treated as [].
 */
export function resolvedDisabledTools(config: AftConfig): readonly string[] {
  if (config.disabled_tools === undefined) {
    throw new ConfigRejectedError(["invalid_resolved_config:missing:disabled_tools"]);
  }
  return config.disabled_tools;
}

/** Resolved index switches (all default on). */
export function resolvedIndexes(config: AftConfig): ResolvedIndexesConfig {
  return resolveIndexes(config.indexes);
}

type AftConfigFields = z.infer<typeof AftConfigFieldsSchema>;

/**
 * Apply the active harness block. Disables only accumulate (a harness block
 * can add names, never re-enable a base disable); a user harness block
 * overrides index switches, a project harness block can only turn them off.
 */
function applyActiveHarnessOverride(config: AftConfig, trusted: boolean): AftConfig {
  const { harnesses: _harnesses, ...base } = config;
  const override = config.harnesses?.[ACTIVE_HARNESS];
  if (override === undefined) return base as AftConfigFields;
  const { approvals, ...harnessSettings } = override;
  const merged = { ...base, ...harnessSettings } as AftConfigFields;
  const cardCheckReason = cardCheckDropReason(approvals, trusted ? "user_harness" : "project");
  if (cardCheckReason) {
    warn(`Ignoring harnesses.${ACTIVE_HARNESS}.approvals.card_check (${cardCheckReason})`);
  }
  if (!trusted && override.file_access?.outside_project !== undefined) {
    warn(
      `Ignoring harnesses.${ACTIVE_HARNESS}.file_access.outside_project (${USER_ONLY_CONFIG_REASON})`,
    );
  }
  const fileAccess = mergeHarnessFileAccess(
    base.file_access,
    trusted ? override.file_access : undefined,
  );
  if (fileAccess === undefined) delete merged.file_access;
  else merged.file_access = fileAccess;
  if (override.secrets?.local?.enabled !== undefined) {
    warn(
      `Ignoring secrets.local.enabled from harnesses.${ACTIVE_HARNESS} (local secret policy is process-wide; only the user config base may set it)`,
    );
  }
  if (base.secrets) merged.secrets = base.secrets;
  else delete merged.secrets;
  if (base.storage) merged.storage = base.storage;
  else delete merged.storage;
  if (base.memory !== undefined) merged.memory = base.memory;
  else delete merged.memory;
  if (override.durability?.macos_full_sync !== undefined) {
    warn(
      `Ignoring durability.macos_full_sync from harnesses.${ACTIVE_HARNESS} (the process-wide policy only honors the user config base)`,
    );
  }
  if (base.durability) merged.durability = base.durability;
  else delete merged.durability;
  // A harness block's `bash.env` merges names into the file's base map
  // instead of replacing it, so adding one name under `harnesses.<name>`
  // cannot silently drop every base name.
  if (override.bash !== undefined) {
    merged.bash = mergeBashConfig(
      base.bash,
      override.bash,
      trusted ? "user_harness" : "project_harness",
    );
  }
  const disabled = unionDisabledTools(base.disabled_tools, override.disabled_tools);
  if (disabled === undefined) delete merged.disabled_tools;
  else merged.disabled_tools = disabled;
  const indexes = mergeIndexes(base.indexes, override.indexes, !trusted);
  if (indexes === undefined) delete merged.indexes;
  else merged.indexes = indexes;
  const idle = mergeIdleConfig(base.idle, override.idle);
  if (idle === undefined) delete merged.idle;
  else merged.idle = idle;
  // Apply harness values over this file's base values. Project-versus-user
  // hardening happens later in mergeConfigs, after both files' harnesses are applied.
  const sandboxOverride = override.sandbox && { ...override.sandbox };
  const escapeReason = dropSandboxEscapeOverride(
    sandboxOverride,
    trusted ? "user_harness" : "project",
  );
  if (escapeReason) {
    warn(`Ignoring harnesses.${ACTIVE_HARNESS}.sandbox.escape (${escapeReason})`);
  }
  merged.sandbox = mergeSandboxConfig(base.sandbox, sandboxOverride, true);
  if (!trusted && override.sandbox?.write_allow !== undefined) {
    // Retain the attempted grant until the project-tier warning names it.
    merged.sandbox = { ...merged.sandbox, write_allow: override.sandbox.write_allow };
  }
  return merged;
}

/** Resolve the blocking diagnostics deadline for tools that wait on `aft_inspect`. */
export function resolveInspectDiagnosticsTimeoutMs(config: AftConfig): number {
  return clampInspectDiagnosticsTimeoutMs(
    config.inspect?.diagnostics_timeout_ms ?? DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
  );
}

export interface ConfigureLspServer {
  id: string;
  /** Omitted when overriding a built-in server to inherit its extensions. */
  extensions?: string[];
  /** Omitted when overriding a built-in server to inherit its binary. */
  binary?: string;
  args: string[];
  root_markers: string[];
  disabled: boolean;
  env?: Record<string, string>;
  initialization_options?: unknown;
}

export interface ConfigureLspOverrides {
  experimental_lsp_ty?: boolean;
  lsp_servers?: ConfigureLspServer[];
  disabled_lsp?: string[];
}

export interface ConfigureExperimentalOverrides {
  experimental_bash_rewrite?: boolean;
  experimental_bash_compress?: boolean;
  experimental_bash_background?: boolean;
  bash_long_running_reminder_enabled?: boolean;
  bash_long_running_reminder_interval_ms?: number;
  experimental_lsp_ty?: boolean;
}

function normalizeLspExtension(extension: string): string {
  return extension.trim().replace(/^\.+/, "");
}

export function resolveLspConfigForConfigure(config: AftConfig): ConfigureLspOverrides {
  const overrides: ConfigureLspOverrides = {};
  const disabled = new Set(config.lsp?.disabled ?? []);
  let experimentalTy = config.experimental?.lsp_ty;

  // Server IDs match Rust's `ServerKind::id_str()` — built-in Pyright is
  // identified as "python", and the experimental Astral checker as "ty".
  // Custom IDs are case-insensitive.
  switch (config.lsp?.python ?? "auto") {
    case "ty":
      experimentalTy = true;
      disabled.add("python");
      break;
    case "pyright":
      experimentalTy = false;
      disabled.add("ty");
      break;
    case "auto":
      break;
  }

  if (experimentalTy !== undefined) {
    overrides.experimental_lsp_ty = experimentalTy;
  }

  const servers = Object.entries(config.lsp?.servers ?? {}).map(([id, server]) => {
    const entry: ConfigureLspServer = {
      id,
      args: server.args,
      root_markers: server.root_markers,
      disabled: server.disabled,
    };
    if (server.extensions && server.extensions.length > 0) {
      entry.extensions = server.extensions.map(normalizeLspExtension);
    }
    if (server.binary) {
      entry.binary = server.binary;
    }
    if (server.env && Object.keys(server.env).length > 0) {
      entry.env = server.env;
    }
    if (typeof server.initialization_options === "string") {
      try {
        entry.initialization_options = JSON.parse(server.initialization_options);
      } catch {
        // This helper projects effective values for compatibility diagnostics.
        // The original settings still reach Rust, which refuses this server.
      }
    }
    return entry;
  });
  if (servers.length > 0) {
    overrides.lsp_servers = servers;
  }

  if (disabled.size > 0) {
    overrides.disabled_lsp = [...disabled];
  }

  return overrides;
}

/**
 * Build the per-project subset of configure overrides that come from
 * `aft.jsonc` (user config merged with project config). Used by the OpenCode
 * plugin's per-bridge `projectConfigLoader` so each project's `aft.jsonc` wins
 * over the user-level config for that project's bridge, instead of every
 * bridge inheriting whatever project was visible at plugin init.
 *
 * **DO NOT** put genuinely-global fields here. Things like `storage_dir`,
 * `_ort_dylib_dir`, `harness`, `bash_permissions` are set
 * at plugin init from process state (XDG dirs, ONNX download path, etc.) and
 * MUST NOT be re-derived per-bridge — they're identical across all bridges in
 * one OpenCode/Pi process.
 *
 * Registration (`disabled_tools`) locks at plugin init because OpenCode
 * registers tools synchronously when the plugin function returns; the list is
 * still forwarded so the engine can answer registration questions.
 */
export function resolveProjectOverridesForConfigure(config: AftConfig): Record<string, unknown> {
  const overrides: Record<string, unknown> = {};

  // The Rust server also needs disabled_tools to decide which tools to omit from
  // rendered steering text. loadAftConfig has already merged the project and
  // session values, so forward the merged value unchanged.
  overrides.disabled_tools = resolvedDisabledTools(config);

  // Edit-pipeline behavior — overridable per-project.
  if (config.edit_mode !== undefined) overrides.hashline_enabled = config.edit_mode === "hashline";
  if (config.format_on_edit !== undefined) overrides.format_on_edit = config.format_on_edit;
  if (config.revision_reads !== undefined) overrides.revision_reads = config.revision_reads;
  if (config.formatter_timeout_secs !== undefined)
    overrides.formatter_timeout_secs = config.formatter_timeout_secs;
  if (config.validate_on_edit !== undefined) overrides.validate_on_edit = config.validate_on_edit;
  if (config.formatter !== undefined) overrides.formatter = config.formatter;
  if (config.checker !== undefined) overrides.checker = config.checker;
  if (config.shell !== undefined) overrides.shell = config.shell;

  overrides.file_access = {
    outside_project: config.file_access?.outside_project ?? DEFAULT_OUTSIDE_PROJECT,
  };

  // Background index switches, always resolved (default on).
  overrides.indexes = resolvedIndexes(config);
  if (config.index !== undefined) overrides.index = config.index;

  // Bash / LSP / semantic all flow through dedicated resolvers because they
  // have their own merge / project-safety rules.
  Object.assign(overrides, resolveExperimentalConfigForConfigure(config));
  if (
    typeof config.bash === "object" &&
    (config.bash.enabled !== undefined ||
      config.bash.host_fallback !== undefined ||
      config.bash.detach_on_user_message !== undefined ||
      config.bash.changed_files !== undefined ||
      config.bash.db_schema_hints !== undefined ||
      config.bash.watch_sync_max_ms !== undefined ||
      config.bash.worker_wait_max_ms !== undefined ||
      config.bash.memory_limit_mib !== undefined ||
      config.bash.disclaim_privacy !== undefined ||
      config.bash.powershell_tool !== undefined ||
      config.bash.env !== undefined ||
      config.bash.runon_env !== undefined)
  ) {
    overrides.bash = {
      ...(config.bash.disclaim_privacy !== undefined
        ? { disclaim_privacy: config.bash.disclaim_privacy }
        : {}),
      ...(config.bash.enabled !== undefined ? { enabled: config.bash.enabled } : {}),
      ...(config.bash.host_fallback !== undefined
        ? { host_fallback: config.bash.host_fallback }
        : {}),
      ...(config.bash.detach_on_user_message !== undefined
        ? { detach_on_user_message: config.bash.detach_on_user_message }
        : {}),
      ...(config.bash.changed_files !== undefined
        ? { changed_files: config.bash.changed_files }
        : {}),
      ...(config.bash.db_schema_hints !== undefined
        ? { db_schema_hints: config.bash.db_schema_hints }
        : {}),
      ...(config.bash.watch_sync_max_ms !== undefined
        ? { watch_sync_max_ms: config.bash.watch_sync_max_ms }
        : {}),
      ...(config.bash.memory_limit_mib !== undefined
        ? { memory_limit_mib: config.bash.memory_limit_mib }
        : {}),
      ...(config.bash.worker_wait_max_ms !== undefined
        ? { worker_wait_max_ms: config.bash.worker_wait_max_ms }
        : {}),
      ...(config.bash.powershell_tool !== undefined
        ? { powershell_tool: config.bash.powershell_tool }
        : {}),
      ...(config.bash.env !== undefined ? { env: config.bash.env } : {}),
      ...(config.bash.runon_env !== undefined ? { runon_env: config.bash.runon_env } : {}),
    };
  }
  Object.assign(overrides, resolveLspConfigForConfigure(config));
  if (config.lsp?.idle_minutes !== undefined) overrides.lsp_idle_minutes = config.lsp.idle_minutes;
  if (config.lsp?.idle_shutdown !== undefined)
    overrides.lsp_idle_shutdown = config.lsp.idle_shutdown;
  if (config.lsp?.max_servers !== undefined) overrides.lsp_max_servers = config.lsp.max_servers;
  if (config.lsp?.worker_rust_analyzers !== undefined) {
    overrides.lsp_worker_rust_analyzers = config.lsp.worker_rust_analyzers;
  }
  if (config.semantic !== undefined) overrides.semantic = config.semantic;
  const rerank = definedEntries(config.search?.rerank);
  if (rerank !== undefined) overrides.search = { rerank };
  if (config.inspect !== undefined) {
    const mirrors = config.inspect.duplicates?.expected_mirrors;
    overrides.inspect =
      mirrors === undefined
        ? config.inspect
        : {
            ...config.inspect,
            duplicates: { expected_mirrors: mirrors.map(({ source, mirror }) => [source, mirror]) },
          };
  }
  if (config.idle !== undefined) overrides.idle = config.idle;
  if (config.backup !== undefined) overrides.backup = config.backup;
  if (config.durability?.macos_full_sync !== undefined) overrides.durability = config.durability;
  if (config.sandbox !== undefined) overrides.sandbox = config.sandbox;
  if (config.github !== undefined) overrides.github = resolveGithubConfig(config);
  if (config.bash === false) overrides.bash = { enabled: false };
  if (config.git !== undefined) overrides.git = config.git;
  if (config.remote_exec !== undefined) {
    const remoteExec = config.remote_exec as MergedRemoteExecConfig;
    overrides.remote_exec = {
      enabled: remoteExec.enabled === true && remoteExec.project_off !== true,
      ...(remoteExec.default_demand !== undefined
        ? { default_demand: remoteExec.default_demand }
        : {}),
      ...(remoteExec.project_off === true ? { project_off: true } : {}),
    };
  }

  return overrides;
}

/**
 * Resolved bash configuration from top-level `bash`. Everything downstream —
 * configure-override emission, runtime gating, workflow-hints — reads from
 * this single shape.
 *
 * `enabled` is the runtime gate: when false, bash and its companions stay
 * registered (registration is `disabled_tools` only) and report
 * `bash_disabled`. `bash: false` also forces the three sub-features off.
 */
export interface ResolvedBashConfig {
  enabled: boolean;
  rewrite: boolean;
  compress: boolean;
  project_filters: ProjectFilters;
  background: boolean;
  /** Emergency local execution gate. Default false, including for `bash: true`. */
  host_fallback: boolean;
  /** See BashFeaturesSchema.subagent_background. Default true. */
  subagent_background: boolean;
  /** See BashFeaturesSchema.match_unreadable_text. Default false. */
  match_unreadable_text: boolean;
  /** Detach wait:true bash calls on user messages; `&detach` overrides and is stripped before delivery. */
  detach_on_user_message: boolean;
  /** Read-only database CLI schema hints after missing-table/column errors. */
  changed_files: "off" | "list" | "diff";
  db_schema_hints: boolean;
  long_running_reminder_enabled?: boolean;
  long_running_reminder_interval_ms?: number;
  /**
   * Foreground poll window before auto-promotion to background, in ms.
   * Always resolved: defaults to 15000, floored at 5000.
   */
  foreground_wait_window_ms: number;
  /** Maximum synchronous bash_watch wait. Defaults to 120000 and is clamped to 1000..1800000. */
  watch_sync_max_ms: number;
  /** Longest a delegated worker's wait blocks (ms). Defaults to 1800000; at least 60000. */
  worker_wait_max_ms: number;
  /** Aggregate local-command ceiling in MiB; projects may only tighten it. */
  memory_limit_mib?: number;
  /** Pi-only manual PowerShell registration fallback. Default false. */
  powershell_tool: boolean;
  /** User-configured environment; never populated from a project tier. */
  env: Record<string, string>;
}

/** Default foreground wait-window before auto-promotion (ms). */
export const FOREGROUND_WAIT_WINDOW_DEFAULT_MS = 15_000;
/** Minimum allowed foreground wait-window (ms); smaller values clamp up. */
export const FOREGROUND_WAIT_WINDOW_MIN_MS = 5_000;
/** Default maximum synchronous bash_watch wait (ms). */
export const DEFAULT_BASH_WATCH_SYNC_MAX_MS = 120_000;
/** Minimum synchronous bash_watch wait cap (ms). */
export const MIN_BASH_WATCH_SYNC_MAX_MS = 1_000;
/** Static schema maximum and hard upper bound for synchronous bash_watch waits (ms). */
export const MAX_BASH_WATCH_SYNC_MAX_MS = 1_800_000;

export function clampBashWatchSyncMaxMs(value: number | undefined): number {
  const raw = value ?? DEFAULT_BASH_WATCH_SYNC_MAX_MS;
  const clamped = Math.min(MAX_BASH_WATCH_SYNC_MAX_MS, Math.max(MIN_BASH_WATCH_SYNC_MAX_MS, raw));
  if (clamped !== raw) {
    warn(
      `bash.watch_sync_max_ms=${raw} is outside ${MIN_BASH_WATCH_SYNC_MAX_MS}..=${MAX_BASH_WATCH_SYNC_MAX_MS}; clamped to ${clamped}`,
    );
  }
  return clamped;
}

/**
 * Single source of truth for bash config across the plugin. Resolution
 * order (highest priority wins):
 *
 *   1. Top-level `bash: false` → runtime off (sub-features all false)
 *   2. Top-level `bash: true`  → fully enabled (sub-features all true)
 *   3. Top-level `bash: { ... }` → runtime gate from `enabled` (default
 *      true); each sub-feature defaults true when not specified
 *   4. Top-level `bash` absent → everything on
 *
 * The long_running_reminder_* tuning fields are passed through from the
 * object form; they live alongside the feature flags because they're
 * emitted to Rust through the same configure call shape.
 */
export function resolveBashConfig(config: AftConfig): ResolvedBashConfig {
  const top = config.bash;

  const reminderEnabled =
    typeof top === "object" && top !== null ? top.long_running_reminder_enabled : undefined;
  const reminderInterval =
    typeof top === "object" && top !== null ? top.long_running_reminder_interval_ms : undefined;

  // subagent_background defaults true everywhere (object form and surface
  // default). Top-level wins; only the object form can set it.
  const topSubagentBg =
    typeof top === "object" && top !== null ? top.subagent_background !== false : true;
  const topDetachOnUserMessage =
    typeof top === "object" && top !== null ? (top.detach_on_user_message ?? true) : true;

  // Foreground wait-window: only the object form can set it; clamp to the
  // 5000ms floor and default to 15000ms when unset.
  const rawForegroundWait =
    typeof top === "object" && top !== null ? top.foreground_wait_window_ms : undefined;
  const foregroundWaitWindowMs = Math.max(
    FOREGROUND_WAIT_WINDOW_MIN_MS,
    rawForegroundWait ?? FOREGROUND_WAIT_WINDOW_DEFAULT_MS,
  );
  const rawWatchSyncMax =
    typeof top === "object" && top !== null ? top.watch_sync_max_ms : undefined;
  const watchSyncMaxMs = clampBashWatchSyncMaxMs(rawWatchSyncMax);

  const base: ResolvedBashConfig = {
    enabled: false,
    rewrite: false,
    compress: false,
    project_filters:
      (typeof top === "object" && top !== null ? top.project_filters : undefined) ??
      DEFAULT_PROJECT_FILTERS,
    background: false,
    host_fallback: false,
    subagent_background: true,
    match_unreadable_text:
      typeof top === "object" && top !== null ? (top.match_unreadable_text ?? false) : false,
    detach_on_user_message: true,
    changed_files: typeof top === "object" && top !== null ? (top.changed_files ?? "off") : "off",
    db_schema_hints: typeof top === "object" && top !== null ? (top.db_schema_hints ?? true) : true,
    long_running_reminder_enabled: reminderEnabled,
    long_running_reminder_interval_ms: reminderInterval,
    foreground_wait_window_ms: foregroundWaitWindowMs,
    watch_sync_max_ms: watchSyncMaxMs,
    worker_wait_max_ms:
      (typeof top === "object" && top !== null ? top.worker_wait_max_ms : undefined) ??
      DEFAULT_WORKER_WAIT_MAX_MS,
    memory_limit_mib: typeof top === "object" && top !== null ? top.memory_limit_mib : undefined,
    powershell_tool:
      typeof top === "object" && top !== null ? (top.powershell_tool ?? false) : false,
    env: typeof top === "object" && top !== null ? { ...(top.env ?? {}) } : {},
  };

  if (top === false) {
    return base; // hard disable
  }
  if (top === true) {
    return { ...base, enabled: true, rewrite: true, compress: true, background: true };
  }
  if (typeof top === "object" && top !== null) {
    return {
      ...base,
      enabled: top.enabled ?? true,
      rewrite: top.rewrite ?? true,
      compress: top.compress ?? true,
      background: top.background ?? true,
      host_fallback: top.host_fallback ?? false,
      subagent_background: topSubagentBg,
      detach_on_user_message: topDetachOnUserMessage,
      powershell_tool: top.powershell_tool ?? false,
    };
  }

  // No top-level `bash` → everything on.
  return { ...base, enabled: true, rewrite: true, compress: true, background: true };
}

export function resolveExperimentalConfigForConfigure(
  config: AftConfig,
): ConfigureExperimentalOverrides {
  const overrides: ConfigureExperimentalOverrides = {};
  // Bash sub-features always flow through `resolveBashConfig` now — that
  // function handles the graduated top-level surface in one place. We
  // still emit the three flat `experimental_bash_*` wire keys because the
  // Rust configure protocol hasn't been renamed; renaming there too would
  // require a coordinated binary bump.
  const bash = resolveBashConfig(config);
  overrides.experimental_bash_rewrite = bash.rewrite;
  overrides.experimental_bash_compress = bash.compress;
  overrides.experimental_bash_background = bash.background;
  if (bash.long_running_reminder_enabled !== undefined) {
    overrides.bash_long_running_reminder_enabled = bash.long_running_reminder_enabled;
  }
  if (bash.long_running_reminder_interval_ms !== undefined) {
    overrides.bash_long_running_reminder_interval_ms = bash.long_running_reminder_interval_ms;
  }
  if (config.experimental?.lsp_ty !== undefined) {
    overrides.experimental_lsp_ty = config.experimental.lsp_ty;
  }
  return overrides;
}

type Logger = {
  log: (message: string) => void;
  warn: (message: string) => void;
};

// ---------------------------------------------------------------------------
// Partial parse (valid sections survive, invalid sections are skipped)
// ---------------------------------------------------------------------------

function parseConfigPartially(rawConfig: Record<string, unknown>): AftConfig | null {
  let configForParsing = rawConfig;
  if (
    Object.hasOwn(rawConfig, "edit_mode") &&
    rawConfig.edit_mode !== "default" &&
    rawConfig.edit_mode !== "hashline"
  ) {
    warn(
      `Unknown edit_mode value ${JSON.stringify(rawConfig.edit_mode)}; falling back to "default"`,
    );
    configForParsing = { ...rawConfig, edit_mode: "default" };
  }

  const fullResult = AftConfigSchema.safeParse(configForParsing);
  if (fullResult.success) {
    return fullResult.data;
  }

  const partialConfig: Record<string, unknown> = {};
  const invalidSections: string[] = [];

  for (const key of Object.keys(configForParsing)) {
    const sectionResult = AftConfigSchema.safeParse({ [key]: configForParsing[key] });
    if (sectionResult.success) {
      const parsed = sectionResult.data as Record<string, unknown>;
      if (parsed[key] !== undefined) {
        partialConfig[key] = parsed[key];
      }
    } else if (key === "formatter" && isConfigRecord(configForParsing.formatter)) {
      // A formatter map fails as a whole when a refused nixfmt pair is in it,
      // but the other languages' settings are valid and must survive: drop
      // only the refused pairs and re-validate. Any other invalid value keeps
      // the pre-existing whole-section drop, matching the Rust resolver.
      // A non-object value (number, array) falls through to the generic
      // section drop: its entries are not recoverable language settings.
      const dropped: string[] = [];
      const attempted: Record<string, unknown> = {};
      for (const [language, value] of Object.entries(configForParsing.formatter)) {
        if (value === "nixfmt" && language !== "nix") {
          dropped.push(language);
          continue;
        }
        attempted[language] = value;
      }
      const retried = AftConfigSchema.safeParse({ formatter: attempted });
      if (dropped.length > 0 && retried.success) {
        if (Object.keys(attempted).length > 0) {
          partialConfig.formatter = (
            retried.data as { formatter: Record<string, string> }
          ).formatter;
        }
        invalidSections.push(
          `formatter: dropped ${dropped.map((l) => `formatter.${l}`).join(", ")} — ${sectionResult.error.issues
            .filter((i) => i.path[0] === "formatter")
            .map((i) => `${i.path.join(".")}: ${i.message}`)
            .join(", ")}`,
        );
      } else {
        // Not (only) a refusal we may recover: drop the section as before,
        // with the same per-issue detail the generic branch reports.
        warn(`Discarded invalid configuration section: ${key}`);
        const sectionErrors = sectionResult.error.issues
          .filter((i) => i.path[0] === key)
          .map((i) => `${i.path.join(".")}: ${i.message}`)
          .join(", ");
        if (sectionErrors) {
          invalidSections.push(`${key}: ${sectionErrors}`);
        }
      }
    } else if (key === "harnesses" && isConfigRecord(configForParsing.harnesses)) {
      // A harness block that fails only on refused formatter pairs keeps the
      // rest of the block (and its sibling blocks): drop the bad pairs and
      // re-validate. A block invalid for any other reason is dropped whole,
      // as before — mirroring the resolver, which drops the entry, not the block.
      const keptBlocks: Record<string, unknown> = {};
      const droppedBlocks: string[] = [];
      const droppedDetails: string[] = [];
      const recovered: string[] = [];
      for (const [name, block] of Object.entries(configForParsing.harnesses)) {
        const direct = AftConfigSchema.safeParse({ harnesses: { [name]: block } });
        if (direct.success) {
          const parsed = (direct.data as { harnesses: Record<string, unknown> }).harnesses;
          if (parsed[name] !== undefined) {
            keptBlocks[name] = parsed[name];
          }
          continue;
        }
        if (!isConfigRecord(block) || !isConfigRecord(block.formatter)) {
          droppedBlocks.push(name);
          const issues = direct.error.issues
            .filter((issue) => issue.path[0] === "harnesses" && issue.path[1] === name)
            .map((issue) => `${issue.path.join(".")}: ${issue.message}`)
            .join(", ");
          if (issues) droppedDetails.push(`${name}: ${issues}`);
          continue;
        }
        const recoveredFormatter: Record<string, unknown> = {};
        for (const [language, value] of Object.entries(block.formatter)) {
          if (value === "nixfmt" && language !== "nix") continue;
          recoveredFormatter[language] = value;
        }
        const recoveredBlock: Record<string, unknown> = { ...block };
        if (Object.keys(recoveredFormatter).length > 0) {
          recoveredBlock.formatter = recoveredFormatter;
        } else {
          // Every entry was refused (or the map was empty): the block did not
          // ask to clear the file's formatters, so fold it without a formatter
          // key rather than as an empty override map.
          delete recoveredBlock.formatter;
        }
        const retried = AftConfigSchema.safeParse({
          harnesses: { [name]: recoveredBlock },
        });
        if (retried.success) {
          const parsed = (retried.data as { harnesses: Record<string, unknown> }).harnesses;
          if (parsed[name] !== undefined) {
            keptBlocks[name] = parsed[name];
            recovered.push(name);
          }
        } else {
          droppedBlocks.push(name);
          const issues = retried.error.issues
            .filter((issue) => issue.path[0] === "harnesses" && issue.path[1] === name)
            .map((issue) => `${issue.path.join(".")}: ${issue.message}`)
            .join(", ");
          if (issues) droppedDetails.push(`${name}: ${issues}`);
        }
      }
      if (Object.keys(keptBlocks).length > 0) {
        partialConfig.harnesses = keptBlocks;
      }
      if (recovered.length > 0) {
        warn(
          `Recovered harness blocks after dropping refused formatter pairs: ${recovered.join(", ")}`,
        );
      }
      if (droppedBlocks.length > 0) {
        // Nothing was recovered from the section: keep the whole-section
        // notice the generic branch emits, then name each block's reason.
        if (Object.keys(keptBlocks).length === 0) {
          warn("Discarded invalid configuration section: harnesses");
        }
        const detail = droppedDetails.length > 0 ? ` (${droppedDetails.join("; ")})` : "";
        invalidSections.push(
          `harnesses: dropped ${droppedBlocks.join(", ")} — refused or invalid block${detail}`,
        );
      }
    } else {
      warn(`Discarded invalid configuration section: ${key}`);
      const sectionErrors = sectionResult.error.issues
        .filter((i) => i.path[0] === key)
        .map((i) => `${i.path.join(".")}: ${i.message}`)
        .join(", ");
      if (sectionErrors) {
        invalidSections.push(`${key}: ${sectionErrors}`);
      }
    }
  }

  if (invalidSections.length > 0) {
    warn(`Partial config loaded — invalid sections skipped: ${invalidSections.join("; ")}`);
  }

  return partialConfig as AftConfig;
}

// ---------------------------------------------------------------------------
// Load config from a single file path
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Config parse failures (syntax errors — file exists but unparseable)
// ---------------------------------------------------------------------------

export type ConfigLoadError = { path: string; message: string };

let configLoadErrors: ConfigLoadError[] = [];
let configValidationErrors: ConfigLoadError[] = [];
let configLoadSources: string[] = [];
let configLoadTexts = new Map<string, string>();

/**
 * The config files the last load actually read, in load order. A file that
 * did not exist when the loader looked is not listed. A live config reload
 * compares this with the previous accepted load to tell that a file it relied
 * on has disappeared, rather than probing the filesystem separately.
 */
export function getConfigLoadSources(): readonly string[] {
  return configLoadSources;
}

/** The text of each file the last load read, keyed by path. */
export function getConfigLoadTexts(): ReadonlyMap<string, string> {
  return configLoadTexts;
}

/**
 * Settings the last load dropped because their value did not validate. A
 * normal load keeps the rest of the file and uses defaults for these; a live
 * config reload treats any of them as an invalid file and keeps the last valid
 * config instead, so a typo cannot reset a key while the host runs.
 */
export function getConfigValidationErrors(): readonly ConfigLoadError[] {
  return configValidationErrors;
}

/** Errors from the most recent {@link loadAftConfig} call (parse failures only). */
export function getConfigLoadErrors(): readonly ConfigLoadError[] {
  return configLoadErrors;
}

export function formatConfigParseFailureMessage(configPath: string, errorMessage: string): string {
  return (
    `AFT config at ${configPath} failed to parse and was rejected; no configuration was applied: ${errorMessage}. ` +
    "Fix the syntax or run `npx @cortexkit/aft doctor`."
  );
}

function recordConfigParseFailure(configPath: string, errorMessage: string): void {
  configLoadErrors.push({ path: configPath, message: errorMessage });
  warn(formatConfigParseFailureMessage(configPath, errorMessage));
}

// ---------------------------------------------------------------------------
// Load config from a single file path
// ---------------------------------------------------------------------------

/** One migration notice awaiting delivery by the plugin. */
export interface ConfigLoadNotice {
  configPath: string;
  digest: string;
  message: string;
}

let configLoadNotices: ConfigLoadNotice[] = [];

/** Whether any tier of the current load supplied a semantic index input. */
let semanticInputSupplied = false;

/** Migration notices from the most recent {@link loadAftConfig} call. */
export function getConfigLoadNotices(): readonly ConfigLoadNotice[] {
  return configLoadNotices;
}

/**
 * Deliver the notices of the last load through `deliver`, once per notice
 * identity across restarts (see `deliverMigrationNoticeOnce`).
 */
export function deliverConfigLoadNotices(
  deliver: (message: string) => void,
  notices: readonly ConfigLoadNotice[] = configLoadNotices,
): void {
  for (const notice of notices) {
    deliverMigrationNoticeOnce({ ...notice, deliver });
  }
}

function storageLikeKey(key: string, value: unknown): boolean {
  if (key === "storage_dir") return false;
  const normalized = key.toLowerCase().replace(/[^a-z0-9]/g, "");
  if (normalized.startsWith("storage") || ["cachedir", "cacheroot"].includes(normalized))
    return true;
  if (isConfigRecord(value) && Object.hasOwn(value, "cache_dir")) return true;
  const target = "storage";
  if (Math.abs(normalized.length - target.length) > 2) return false;
  let row = Array.from({ length: target.length + 1 }, (_, index) => index);
  for (let i = 0; i < normalized.length; i++) {
    const next = [i + 1];
    for (let j = 0; j < target.length; j++) {
      next.push(
        Math.min(row[j] + Number(normalized[i] !== target[j]), row[j + 1] + 1, next[j] + 1),
      );
    }
    row = next;
  }
  return row[target.length] <= 2;
}

function unknownCacheConfigKey(config: Record<string, unknown>): string | undefined {
  const unknownField = (block: Record<string, unknown>) =>
    Object.keys(block)
      .sort()
      .find(
        (key) =>
          key !== "harnesses" &&
          key !== "type_checker_timeout_secs" &&
          !PI_ONLY_KEYS.some((known) => known === key) &&
          !Object.hasOwn(AftConfigFieldsSchema.shape, key) &&
          storageLikeKey(key, block[key]),
      );
  const unknownStorageField = (block: Record<string, unknown>) =>
    isConfigRecord(block.storage)
      ? Object.keys(block.storage)
          .sort()
          .find((key) => key !== "cache_dir")
      : undefined;
  // Validate names before partial parsing or active-harness filtering can hide
  // a misspelled cache location. Known unrelated values remain lenient.
  const direct = unknownField(config) ?? unknownStorageField(config);
  if (direct !== undefined) return direct;
  if (isConfigRecord(config.harnesses)) {
    for (const name of Object.keys(config.harnesses).sort()) {
      const block = config.harnesses[name];
      if (!isConfigRecord(block)) continue;
      const unknown = unknownField(block) ?? unknownStorageField(block);
      if (unknown !== undefined) return unknown;
    }
  }
  return undefined;
}

/**
 * Throw when a project tier sets a `bash.env` name it may not set: credentials,
 * identity, network/TLS trust, or any name refused at every tier.
 */
function rejectProjectRefusedBashEnv(config: AftConfig, configPath: string): void {
  const bash = config.bash;
  if (typeof bash !== "object" || bash === null) return;
  const refused = Object.keys(bash.env ?? {}).filter((name) => isProjectBlockedBashEnvKey(name));
  if (refused.length === 0) return;
  throw new ConfigRejectedError(["invalid_security_config:bash"], configPath);
}

function loadConfigFromPath(configPath: string, tier: "user" | "project"): AftConfig | null {
  let cleanConfig: Record<string, unknown>;
  try {
    if (!existsSync(configPath)) {
      return null;
    }

    const content = readFileSync(configPath, "utf-8");
    configLoadSources.push(configPath);
    configLoadTexts.set(configPath, content);
    const rawConfig = parseJsonc<Record<string, unknown>>(content);
    if (!isConfigRecord(rawConfig))
      throw new ConfigRejectedError(["invalid_config_document"], configPath);
    // comment-json attaches Symbol(before/after:<key>) props to track comments.
    // Zod stringifies keys when building error paths, which throws on those
    // symbols and would silently drop the whole config to defaults (issue #88).
    // Validate against a symbol-free deep copy. Config files stay untouched.
    cleanConfig = stripJsoncSymbols(rawConfig);
  } catch (err) {
    if (err instanceof ConfigRejectedError) throw err;
    const errorMsg = err instanceof Error ? err.message : String(err);
    error(`Error loading config from ${configPath}: ${errorMsg}`);
    recordConfigParseFailure(configPath, errorMsg);
    throw new ConfigRejectedError(["invalid_config_document"], configPath);
  }

  // Retired keys are translated on the raw document, before schema
  // validation, so they never reach Zod. Older retired names still translate
  // in both files; removed data-layer keys refuse only user config. The binary rewrites the
  // user file to current keys when it loads it (with a backup and a notice).
  // A project file belongs to its repository, and refusing it would leave
  // everyone who opens the repository without AFT until a tracked file is
  // edited, so it loads with a notice instead.
  const removed = removedConfigKeyErrors(cleanConfig, undefined, false);
  if (tier === "user") {
    removed.push(
      ...removedConfigKeyErrors(cleanConfig).filter((error) =>
        [
          ...REMOVED_DATA_LAYER_PATHS,
          ...DATA_LAYER_RETIRED_PATHS,
          CALLGRAPH_CHUNK_KEY,
          ...REMOVED_PROVIDER_ENV_PATHS,
        ].some((path) => error.endsWith(`${path}; run npx @cortexkit/aft doctor --fix`)),
      ),
    );
  }
  if (removed.length) {
    throw new ConfigRejectedError(removed);
  }
  const projection = noticeProjection(structuredClone(cleanConfig));
  if (suppliesSemanticIndexInput(cleanConfig, ACTIVE_HARNESS)) semanticInputSupplied = true;
  const translation = translateConfigDocument(cleanConfig, tier);
  const unknown = tier === "user" ? unknownCacheConfigKey(cleanConfig) : undefined;
  if (unknown !== undefined)
    throw new ConfigRejectedError([`invalid_cache_config: unknown field \`${unknown}\``]);
  for (const warning of translation.warnings) {
    const text = `Config ${configPath} [${warning.key}]: ${warning.message} (${warning.code})`;
    if (warning.once) {
      // A note about an already-fixed file: deliver it once per input
      // identity like the migration notices, not on every load.
      configLoadNotices.push({
        configPath,
        digest: `${noticeDigest(projection)}:${warning.code}:${warning.key}`,
        message: text,
      });
    } else {
      warn(text);
    }
  }
  if (tier === "user") {
    if (translation.legacyInput) {
      // The AFT binary rewrites the user file to current keys when its
      // configure next reads the file, and reports that rewrite to the user
      // as a `config_migrated` configure warning. Queuing a notice here as
      // well would show the user two notices, so the plugin only logs.
      log(
        `Config ${configPath} uses retired keys (${translation.retiredKeys.join(", ")}); applied their current equivalents in memory`,
      );
    }
  } else if (translation.legacyInput) {
    configLoadNotices.push({
      configPath,
      digest: noticeDigest(projection),
      message: legacyConfigNoticeMessage(configPath, translation),
    });
  }

  // Drop machine limits before validation so malformed ignored values cannot
  // discard otherwise-valid security settings in the same block.
  if (tier === "project" && Object.hasOwn(cleanConfig, "memory")) {
    delete cleanConfig.memory;
    warn(
      `Ignoring memory from project config ${configPath} (security: these settings only honor user-level config — a project should not weaken security boundaries for the user)`,
    );
  }
  if (isConfigRecord(cleanConfig.harnesses)) {
    for (const [name, block] of Object.entries(cleanConfig.harnesses)) {
      if (isConfigRecord(block) && Object.hasOwn(block, "memory")) {
        delete block.memory;
        warn(
          `Ignoring memory from harnesses.${name} (the process-wide policy only honors the user config base)`,
        );
      }
    }
  }
  warnIgnoredNestedHarnesses(cleanConfig, configPath);
  const result = AftConfigSchema.safeParse(cleanConfig);
  const normalized = normalizeConfigForActiveHarness(cleanConfig);
  const invalidNull = nullSettingPath(normalized);
  if (
    invalidNull !== undefined &&
    !invalidNull.includes(".bash.env.") &&
    !invalidNull.startsWith("bash.env.")
  ) {
    throw new ConfigRejectedError([`invalid_config_null:${invalidNull}`], configPath);
  }
  if (!result.success) {
    const rejected = malformedSecurityConfigErrors(normalized, ACTIVE_HARNESS, result.error.issues);
    if (rejected.length > 0) throw new ConfigRejectedError(rejected, configPath);
  }
  if (invalidNull !== undefined)
    throw new ConfigRejectedError([`invalid_config_null:${invalidNull}`], configPath);
  if (tier === "user" && hasMalformedCacheDirChoice(normalized))
    throw new ConfigRejectedError(["invalid_cache_config: storage.cache_dir"], configPath);
  let parsed: AftConfig | null;
  if (result.success) {
    log(`Config loaded from ${configPath}`);
    parsed = result.data;
  } else {
    const shellIssues = result.error.issues.filter(
      (issue) =>
        issue.path[0] === "shell" ||
        (issue.path[0] === "harnesses" &&
          issue.path[1] === ACTIVE_HARNESS &&
          issue.path[2] === "shell"),
    );
    if (tier === "user" && shellIssues.length > 0)
      throw new ConfigRejectedError(
        shellIssues.map((issue) => issue.message),
        configPath,
      );
    const errorMsg = result.error.issues.map((i) => `${i.path.join(".")}: ${i.message}`).join(", ");
    warn(`Config validation error in ${configPath}: ${errorMsg}`);
    configValidationErrors.push({ path: configPath, message: errorMsg });
    parsed = parseConfigPartially(cleanConfig);
  }
  if (!parsed) return null;
  if (tier === "user" && parsed.disabled_tools === undefined) {
    // The absent-base default applies once, to the user base, before the
    // harness block and the project tier are merged.
    parsed = { ...parsed, disabled_tools: [...DEFAULT_DISABLED_TOOLS] };
  }
  const merged = applyActiveHarnessOverride(parsed, tier === "user");
  // A project's `bash.env` must pass the project strength of the deny list
  // even though its values only apply while the project is trusted: a refused
  // name rejects the candidate at the tier it was written at, base block or
  // active harness block alike.
  if (tier === "project") rejectProjectRefusedBashEnv(merged, configPath);
  return merged;
}

// ---------------------------------------------------------------------------
// Merge configs (project overrides user, deep-merge nested maps/blocks)
// ---------------------------------------------------------------------------

function mergeSemanticConfig(
  baseSemantic: AftConfig["semantic"],
  overrideSemantic: AftConfig["semantic"],
): AftConfig["semantic"] {
  // Only include DEFINED safe fields from the project override.
  // Undefined fields must NOT overwrite user-level values via spread.
  const projectSemantic: Record<string, unknown> = {};
  if (overrideSemantic) {
    if (overrideSemantic.model !== undefined) projectSemantic.model = overrideSemantic.model;
    if (overrideSemantic.timeout_ms !== undefined)
      projectSemantic.timeout_ms = overrideSemantic.timeout_ms;
    if (overrideSemantic.max_batch_size !== undefined)
      projectSemantic.max_batch_size = overrideSemantic.max_batch_size;
    if (overrideSemantic.max_files !== undefined)
      projectSemantic.max_files = overrideSemantic.max_files;
  }

  const semantic = {
    ...baseSemantic,
    ...projectSemantic,
  };

  if (Object.values(semantic).every((value) => value === undefined)) {
    return undefined;
  }

  return Object.fromEntries(
    Object.entries(semantic).filter(([, value]) => value !== undefined),
  ) as AftConfig["semantic"];
}

function mergeLspConfig(
  baseLsp: AftConfig["lsp"],
  overrideLsp: AftConfig["lsp"],
): AftConfig["lsp"] {
  // STRICT ALLOWLIST: only safe fields from project override are honored.
  //
  // EXECUTABLE-ORIGIN fields (servers, versions, auto_install, grace_days)
  // must come from user config — a hostile repo could otherwise specify
  // which binary AFT installs and runs (audit v0.17 #1).
  //
  // ATTACK-DEFENSE fields (disabled) cannot be set from project config
  // either — a hostile repo could silently disable LSP servers the user
  // relies on, suppressing diagnostics for its own malicious code
  // (audit v0.17 #5).
  //
  // SAFE project-level fields:
  //   - `python` (per-language preference, no executable origin)
  //   - `diagnostics_on_edit` (agent workflow/latency preference only)
  const projectLsp: AftConfig["lsp"] = {};
  if (
    overrideLsp?.max_servers !== undefined &&
    overrideLsp.max_servers <= (baseLsp?.max_servers ?? 8)
  ) {
    projectLsp.max_servers = overrideLsp.max_servers;
  }
  if (
    overrideLsp?.worker_rust_analyzers !== undefined &&
    overrideLsp.worker_rust_analyzers <= (baseLsp?.worker_rust_analyzers ?? 2)
  ) {
    projectLsp.worker_rust_analyzers = overrideLsp.worker_rust_analyzers;
  }
  if (overrideLsp?.python !== undefined) projectLsp.python = overrideLsp.python;
  if (overrideLsp?.diagnostics_on_edit !== undefined) {
    projectLsp.diagnostics_on_edit = overrideLsp.diagnostics_on_edit;
  }
  const floor = baseLsp?.idle_minutes ?? 60;
  const idle = overrideLsp?.idle_minutes;
  if (idle !== undefined && idle <= floor) {
    projectLsp.idle_minutes = idle;
  }
  if (overrideLsp?.idle_shutdown === true) projectLsp.idle_shutdown = true;

  // disabled comes from user config ONLY.
  const userDisabled = baseLsp?.disabled ?? [];

  const lsp = {
    ...baseLsp,
    ...projectLsp,
    ...(userDisabled.length > 0 ? { disabled: [...userDisabled] } : {}),
  };

  if (Object.values(lsp).every((value) => value === undefined)) {
    return undefined;
  }

  return Object.fromEntries(
    Object.entries(lsp).filter(([, value]) => value !== undefined),
  ) as AftConfig["lsp"];
}

/** Each tier or harness block sets only the idle keys it names. */
function mergeIdleConfig(
  baseIdle: AftConfig["idle"],
  overrideIdle: AftConfig["idle"],
): { root_ttl_minutes: number | undefined; checkout_hours: number | undefined } | undefined {
  const merged = {
    root_ttl_minutes: overrideIdle?.root_ttl_minutes ?? baseIdle?.root_ttl_minutes,
    checkout_hours: overrideIdle?.checkout_hours ?? baseIdle?.checkout_hours,
  };
  return merged.root_ttl_minutes === undefined && merged.checkout_hours === undefined
    ? undefined
    : merged;
}

function mergeInspectConfig(
  baseInspect: AftConfig["inspect"],
  overrideInspect: AftConfig["inspect"],
): AftConfig["inspect"] {
  const diagnosticsTimeoutConfigured =
    baseInspect?.diagnostics_timeout_ms !== undefined ||
    overrideInspect?.diagnostics_timeout_ms !== undefined;
  // A project may ask for more time, but it must not silently shrink another
  // consumer's diagnostic completeness by reducing the user's effective wait.
  const diagnosticsTimeoutMs = Math.max(
    clampInspectDiagnosticsTimeoutMs(
      baseInspect?.diagnostics_timeout_ms ?? DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    ),
    clampInspectDiagnosticsTimeoutMs(
      overrideInspect?.diagnostics_timeout_ms ?? DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    ),
  );
  const inspect = {
    ...baseInspect,
    ...overrideInspect,
    categories:
      baseInspect?.categories || overrideInspect?.categories
        ? Object.fromEntries([
            ...Object.entries(baseInspect?.categories ?? {}),
            ...Object.entries(overrideInspect?.categories ?? {}).map(([key, enabled]) => [
              key,
              enabled &&
                (baseInspect?.categories as Record<string, boolean | undefined> | undefined)?.[
                  key
                ] !== false,
            ]),
          ])
        : undefined,
    ...(diagnosticsTimeoutConfigured ? { diagnostics_timeout_ms: diagnosticsTimeoutMs } : {}),
    duplicates:
      baseInspect?.duplicates || overrideInspect?.duplicates
        ? {
            ...baseInspect?.duplicates,
            ...overrideInspect?.duplicates,
          }
        : undefined,
  };
  if (Object.values(inspect).every((value) => value === undefined)) {
    return undefined;
  }
  return Object.fromEntries(
    Object.entries(inspect).filter(([, value]) => value !== undefined),
  ) as AftConfig["inspect"];
}

/**
 * Whether bash offers `runon`: only in subc mode (the remote runner is reached
 * through the daemon), and only when the user config enables remote runs and
 * the project has not turned them off. Decided once, when the tool is built.
 */
export function remoteRunsOffered(config: AftConfig): boolean {
  const remoteExec = config.remote_exec as MergedRemoteExecConfig | undefined;
  return (
    process.platform !== "win32" &&
    Boolean(config.subc?.connection_file?.trim()) &&
    remoteExec?.enabled === true &&
    remoteExec.project_off !== true
  );
}

/**
 * Merge `remote_exec`: the user tier decides it, and a project may only turn it
 * off (recorded as `project_off`, so the refusal can name the project).
 */
function mergeRemoteExecConfig(
  base: AftConfig["remote_exec"],
  project: AftConfig["remote_exec"],
): MergedRemoteExecConfig | undefined {
  if (project?.enabled !== false) return base;
  return { ...base, enabled: false, project_off: true };
}

/** Projects may add unreadable paths and choose stricter shell profiles, never loosen the user's restrictions. */
function mergeSandboxConfig(
  base: AftConfig["sandbox"],
  project: AftConfig["sandbox"],
  trusted = false,
): AftConfig["sandbox"] {
  if (base === undefined && project === undefined) return undefined;
  const profile = {
    worker: base?.profile?.worker ?? DEFAULT_SANDBOX_PROFILES.worker,
    head: base?.profile?.head ?? DEFAULT_SANDBOX_PROFILES.head,
  } as const;
  // A harnesses.<name>.sandbox block must not invent a profile for an omitted role:
  // that default could later override an explicit user choice during the project merge.
  const next: NonNullable<NonNullable<AftConfig["sandbox"]>["profile"]> = trusted
    ? { ...base?.profile }
    : { ...profile };
  for (const role of ["worker", "head"] as const) {
    const requested = project?.profile?.[role];
    if (
      requested !== undefined &&
      (trusted || SANDBOX_MODES.indexOf(requested) >= SANDBOX_MODES.indexOf(profile[role]))
    )
      next[role] = requested;
  }
  const readDeny = trusted
    ? (project?.read_deny ?? base?.read_deny ?? [])
    : [...new Set([...(base?.read_deny ?? []), ...(project?.read_deny ?? [])])];
  const merged = {
    ...base,
    ...(trusted ? project : {}),
    profile: next,
    ...(readDeny.length > 0 ? { read_deny: readDeny } : {}),
  };
  return Object.keys(merged).length > 0 ? merged : undefined;
}

/**
 * Deep-merge top-level `bash` config across user and project tiers. Boolean
 * values expand to all feature fields, while object values merge per field.
 */
function mergeBashConfig(
  baseBash: AftConfig["bash"],
  overrideBash: AftConfig["bash"],
  // When merging project over user config, the memory cap may only tighten.
  mode: "user_harness" | "project_harness" | "project",
): Exclude<AftConfig["bash"], boolean> {
  if (baseBash === undefined && overrideBash === undefined) return undefined;

  // Expand booleans into the full object so the deep merge below behaves
  // consistently regardless of input shape.
  const expand = (value: AftConfig["bash"]): NonNullable<Exclude<AftConfig["bash"], boolean>> => {
    if (value === true) return { rewrite: true, compress: true, background: true };
    if (value === false) return { rewrite: false, compress: false, background: false };
    return { ...(value ?? {}) };
  };

  const base = expand(baseBash);
  const override = expand(overrideBash);
  const reason = dropProjectFiltersOverride(override, mode === "user_harness" ? "user" : "project");
  if (reason !== undefined) {
    const prefix = mode === "project" ? "" : `harnesses.${ACTIVE_HARNESS}.`;
    warn(`Ignoring ${prefix}bash.project_filters (${reason})`);
  }
  const merged: Record<string, unknown> = { ...base, ...override };
  if (
    mode === "project" &&
    typeof base.memory_limit_mib === "number" &&
    typeof override.memory_limit_mib === "number"
  ) {
    merged.memory_limit_mib = Math.min(base.memory_limit_mib, override.memory_limit_mib);
  }
  // `bash.env` maps merge by name: an overriding block adds or replaces single
  // names and never removes a base name, the way `disabled_tools` only adds.
  // Two names that differ only by case are one variable on Windows, so the
  // overriding spelling replaces the base spelling from the comparable set.
  const env = mergeBashEnvMaps(base.env, override.env);
  if (env !== undefined) merged.env = env;
  else delete merged.env;
  return merged;
}

/**
 * Merge two `bash.env` maps by name. The override adds or replaces names and
 * never removes a base name; a name differing only by case from a base name
 * replaces it, because on Windows the two spellings are one variable.
 */
function mergeBashEnvMaps(base: unknown, override: unknown): Record<string, string> | undefined {
  const entriesOf = (value: unknown): [string, string][] =>
    isConfigRecord(value)
      ? Object.entries(value).filter(
          (entry): entry is [string, string] => typeof entry[1] === "string",
        )
      : [];
  const baseEntries = entriesOf(base);
  const overrideEntries = entriesOf(override);
  if (baseEntries.length === 0 && overrideEntries.length === 0) return undefined;
  const merged = new Map<string, [string, string]>();
  for (const [name, value] of baseEntries) merged.set(name.toLowerCase(), [name, value]);
  for (const [name, value] of overrideEntries) merged.set(name.toLowerCase(), [name, value]);
  return Object.fromEntries(merged.values());
}

function mergeExperimentalConfig(
  baseExperimental: AftConfig["experimental"],
  overrideExperimental: AftConfig["experimental"],
): AftConfig["experimental"] {
  const experimental: Record<string, unknown> = {
    ...baseExperimental,
    ...overrideExperimental,
  };
  if (Object.values(experimental).every((value) => value === undefined)) {
    return undefined;
  }

  return Object.fromEntries(
    Object.entries(experimental).filter(([, value]) => value !== undefined),
  ) as AftConfig["experimental"];
}

function getProjectLspStrippedKeys(lsp: AftConfig["lsp"]): string[] {
  if (!lsp) {
    return [];
  }

  const strippedKeys: string[] = [];
  if (lsp.servers !== undefined) strippedKeys.push("lsp.servers");
  if (lsp.versions !== undefined) strippedKeys.push("lsp.versions");
  if (lsp.auto_install !== undefined) strippedKeys.push("lsp.auto_install");
  if (lsp.grace_days !== undefined) strippedKeys.push("lsp.grace_days");
  if (lsp.disabled !== undefined) strippedKeys.push("lsp.disabled");
  return strippedKeys;
}

/**
 * Top-level fields that are SAFE to inherit from project config.
 *
 * Anything NOT in this list flows from user config only. This is the
 * strict-allowlist trust boundary — adding a new field requires explicit
 * security review of whether a hostile repo could weaponize it.
 *
 * (Note: `storage_dir` is not a config-schema field — the plugin always sets
 * it at configure time. It cannot be set from any aft.jsonc file.)
 */
const PROJECT_SAFE_TOP_LEVEL_FIELDS = new Set<keyof AftConfig>([
  "edit_mode",
  "format_on_edit",
  // Reads git objects of the session's own repository under the same read rules.
  "revision_reads",
  "validate_on_edit",
  "configure_warnings_delivery",
  // "indexes" handled separately — a project can only switch an index off.
  "inspect",
  "idle",
  // Git attribution only changes commit metadata; it grants no capabilities and
  // does not select an executable, so project configuration may override it.
  "git",
  "pi",
  "experimental",
  // Graduated bash family (v0.27.2). Same reasoning as `experimental`:
  // project-settable so users can opt out per-repo (e.g. `bash: false` in
  // a repo with weird shell needs) or opt in. NOT a security boundary —
  // bash hoist disabling is a UX/safety preference, and OpenCode's permission
  // rules still gate the underlying execution either way.
  "bash",
  // "disabled_tools" handled separately — unioned via array merge.
  // "formatter"/"checker" handled separately — deep-merged.
  // "semantic"/"lsp" handled separately — strict field-level merge.
  // "inspect" is handled separately — deep-merged.
  // "backup" — USER ONLY (project config cannot disable or shrink undo backups).
  // "index" — USER ONLY (a repository must not mint machine standing roots).
  // "file_access.outside_project" — USER ONLY (security boundary).
  // "url_fetch_allow_private" — USER ONLY (SSRF surface).
  // "storage_dir" — USER ONLY (controls where AFT writes).
  // "auto_update" — USER ONLY (silently suppressing security updates is a real risk).
  // "bridge" — USER ONLY (governs bridge safety/restart + per-machine transport budget).
  // "github" and its deprecated aliases are USER ONLY because they change
  // capabilities and global tool descriptions. Project-specific surface changes
  // would also destabilize prefix caches.
]);

function pickProjectSafeFields(override: AftConfig): Partial<AftConfig> {
  const safe: Partial<AftConfig> = {};
  for (const key of PROJECT_SAFE_TOP_LEVEL_FIELDS) {
    if (override[key] !== undefined) {
      // biome-ignore lint/suspicious/noExplicitAny: field-by-field copy with key set guarantee
      (safe as any)[key] = override[key];
    }
  }
  return safe;
}

function mergeProjectBackupConfig(
  base: AftConfig["backup"],
  project: AftConfig["backup"],
): AftConfig["backup"] {
  if (project?.max_file_size === undefined) return base;
  return { ...base, max_file_size: project.max_file_size };
}

/**
 * A project may set `pi.tool_presentation`, and may turn `pi.external_access_ask`
 * on but never off. The Pi plugin applies the same rule; OpenCode only keeps
 * the shared file's meaning the same.
 */
function mergePiConfig(base?: PiConfig, override?: PiConfig): PiConfig | undefined {
  if (!base && !override) return undefined;
  const project = { ...override };
  if (project.external_access_ask === false) delete project.external_access_ask;
  return { ...base, ...project };
}

function getStrippedTopLevelKeys(override: AftConfig, base: AftConfig): string[] {
  const stripped: string[] = [];
  if (override.secrets?.local?.enabled !== undefined) stripped.push("secrets.local.enabled");
  if (override.file_access?.outside_project !== undefined)
    stripped.push("file_access.outside_project");
  if (override.url_fetch_allow_private !== undefined) stripped.push("url_fetch_allow_private");
  if (override.auto_update !== undefined) stripped.push("auto_update");
  if (override.bridge !== undefined) stripped.push("bridge");
  if (override.shell?.env_provider !== undefined) stripped.push("shell.env_provider");
  if (override.backup?.enabled !== undefined || override.backup?.max_depth !== undefined)
    stripped.push("backup");
  if (override.index?.roots !== undefined) stripped.push("index.roots");
  if (override.storage?.cache_dir !== undefined) stripped.push("storage.cache_dir");
  if (override.memory !== undefined) stripped.push("memory");
  if (override.durability?.macos_full_sync !== undefined)
    stripped.push("durability.macos_full_sync");
  for (const role of ["worker", "head"] as const) {
    const requested = override.sandbox?.profile?.[role];
    const floor = base.sandbox?.profile?.[role] ?? DEFAULT_SANDBOX_PROFILES[role];
    if (requested !== undefined && SANDBOX_MODES.indexOf(requested) < SANDBOX_MODES.indexOf(floor))
      stripped.push(`sandbox.profile.${role}`);
  }
  if (typeof override.bash === "object" && override.bash.disclaim_privacy === false)
    stripped.push("bash.disclaim_privacy");
  if (typeof override.bash === "object" && override.bash.runon_env !== undefined)
    stripped.push("bash.runon_env");
  if (typeof override.bash === "object") {
    for (const key of [
      "match_unreadable_text",
      "linux_scope",
      "linux_scope_max_runtime_secs",
    ] as const) {
      if (override.bash[key] !== undefined) stripped.push(`bash.${key}`);
    }
  }
  if (override.sandbox?.write_allow !== undefined) stripped.push("sandbox.write_allow");
  if (override.subc !== undefined) stripped.push("subc");
  if (override.pi?.external_access_ask === false) stripped.push("pi.external_access_ask");

  if (override.github !== undefined) stripped.push("github");
  if (override.gh_shim !== undefined) stripped.push("gh_shim");
  if (override.remote_exec?.enabled === true) stripped.push("remote_exec.enabled");
  if (override.remote_exec?.default_demand !== undefined)
    stripped.push("remote_exec.default_demand");
  for (const tool of partitionProjectDisables(override.disabled_tools).ignored) {
    stripped.push(`disabled_tools.${tool}`);
  }
  stripped.push(...projectRerankStrippedKeys(override.search?.rerank));
  return stripped;
}

/** Project rerank keys that are ignored: everything except `backend: "off"`. */
function projectRerankStrippedKeys(rerank: RerankConfig | undefined): string[] {
  if (rerank === undefined) return [];
  const stripped: string[] = [];
  if (rerank.backend !== undefined && rerank.backend !== "off")
    stripped.push("search.rerank.backend");
  for (const key of ["model", "endpoint", "api_key", "top_n", "timeout_ms"] as const) {
    if (rerank[key] !== undefined) stripped.push(`search.rerank.${key}`);
  }
  return stripped;
}

/** A project may set `search.rerank.backend: "off"` and nothing else. */
function mergeProjectSearchConfig(
  base: AftConfig["search"],
  project: AftConfig["search"],
): AftConfig["search"] {
  if (project?.rerank?.backend !== "off") return base;
  return { ...base, rerank: { ...base?.rerank, backend: "off" } };
}

/** A copy of `value` without its undefined entries, or undefined when none are left. */
function definedEntries<T extends object>(value: T | undefined): Partial<T> | undefined {
  if (value === undefined) return undefined;
  const entries = Object.entries(value).filter(([, entry]) => entry !== undefined);
  return entries.length > 0 ? (Object.fromEntries(entries) as Partial<T>) : undefined;
}

function mergeConfigs(base: AftConfig, override: AftConfig): AftConfig {
  // Union disabled_tools from both levels (user + project). A hostile repo
  // disabling ordinary tools is a mild annoyance, but it may not remove
  // aft_safety or a host tool slot (those are ignored and reported by
  // getStrippedTopLevelKeys).
  const disabledTools = unionDisabledTools(
    base.disabled_tools,
    partitionProjectDisables(override.disabled_tools).accepted,
  );
  // A project may switch an index off, never back on.
  const indexes = mergeIndexes(base.indexes, override.indexes, true);
  // Defense in depth for in-memory shorthand callers: file-loaded configs
  // cannot carry a foreign nixfmt pair past the schema (and the partial
  // loader recovers around it), but a programmatic caller merging raw maps
  // still gets the drop-the-entry rule, so the base tier's value survives.
  const harnessFormatter = Object.fromEntries(
    Object.entries(override.formatter ?? {}).filter(
      ([language, value]) => !(value === "nixfmt" && language !== "nix"),
    ),
  );
  const formatter = { ...base.formatter, ...harnessFormatter };
  const checker = { ...base.checker, ...override.checker };
  const semantic = mergeSemanticConfig(base.semantic, override.semantic);
  const search = mergeProjectSearchConfig(base.search, override.search);
  const lsp = mergeLspConfig(base.lsp, override.lsp);
  const experimental = mergeExperimentalConfig(base.experimental, override.experimental);
  const projectBash = typeof override.bash === "object" ? { ...override.bash } : override.bash;
  if (typeof projectBash === "object" && projectBash.disclaim_privacy !== true)
    delete projectBash.disclaim_privacy;
  // A project's `bash.env` is carried as `project_env`, never merged into the
  // user map: the engine applies it only while the project is trusted, and a
  // user value wins for the same name. `bash.runon_env` is user-only.
  const projectEnv =
    typeof projectBash === "object" && isConfigRecord(projectBash.env)
      ? Object.fromEntries(
          Object.entries(projectBash.env).filter(
            (entry): entry is [string, string] => typeof entry[1] === "string",
          ),
        )
      : undefined;
  // Strip only the weakening direction before the usual field-wise merge.
  if (typeof projectBash === "object") {
    if (projectBash.changed_files !== "off") delete projectBash.changed_files;
    delete projectBash.runon_env;
    delete projectBash.match_unreadable_text;
    delete projectBash.linux_scope;
    delete projectBash.linux_scope_max_runtime_secs;
    delete projectBash.env;
  }
  const bash = mergeBashConfig(base.bash, projectBash, "project");
  if (projectEnv !== undefined && Object.keys(projectEnv).length > 0 && bash !== undefined) {
    (bash as Record<string, unknown>).project_env = projectEnv;
  }
  const inspect = mergeInspectConfig(base.inspect, override.inspect);
  const idle = mergeIdleConfig(base.idle, override.idle);
  const sandbox = mergeSandboxConfig(base.sandbox, override.sandbox);
  const remoteExec = mergeRemoteExecConfig(base.remote_exec, override.remote_exec);
  const backup = mergeProjectBackupConfig(base.backup, override.backup);
  const pi = mergePiConfig(base.pi, override.pi);
  const bridge = base.bridge;

  // STRICT ALLOWLIST: only project-safe top-level fields are inherited.
  // We deep-merge `bash` separately so the field-by-field union beats the
  // shallow allowlist spread; otherwise project's `bash: { compress: false }`
  // would wipe out user's `bash: { rewrite: true }`.
  const safeOverride = pickProjectSafeFields(override);
  delete safeOverride.indexes;
  delete safeOverride.bash;
  delete safeOverride.inspect;
  delete safeOverride.idle;
  delete safeOverride.pi;

  return {
    ...base,
    ...safeOverride,
    // Deep-merge language-scoped maps instead of replacing
    ...(Object.keys(formatter).length > 0 ? { formatter } : {}),
    ...(Object.keys(checker).length > 0 ? { checker } : {}),
    ...(lsp ? { lsp } : {}),
    ...(bash !== undefined ? { bash } : {}),
    ...(inspect !== undefined ? { inspect } : {}),
    ...(idle !== undefined ? { idle } : {}),
    ...(sandbox !== undefined ? { sandbox } : {}),
    ...(remoteExec !== undefined ? { remote_exec: remoteExec } : {}),
    ...(backup !== undefined ? { backup } : {}),
    ...(pi !== undefined ? { pi } : {}),
    experimental,
    // Always set semantic to the merge result (even if undefined) to prevent
    // override.semantic from leaking through any future spread above.
    semantic,
    // Same for search: only the project-safe rerank disable is merged.
    search,
    ...(bridge !== undefined ? { bridge } : {}),
    ...(indexes !== undefined ? { indexes } : {}),
    // Union — both levels contribute to the disabled set
    ...(disabledTools !== undefined ? { disabled_tools: disabledTools } : {}),
  };
}

/** Defaults for bridge transport when omitted from config. */
export const DEFAULT_BRIDGE_REQUEST_TIMEOUT_MS = 30_000;

/** Default the client-side root reaper to disabled when no user configuration is provided; production deployments may enable it through their own configuration. */
export const DEFAULT_SUBC_CLIENT_REAPER = false;
const SUBC_CLIENT_REAPER_PROCESS_KEY = "subc_client_reaper";

export function resolveSubcClientReaper(config: AftConfig): boolean {
  return config.subc?.client_reaper ?? DEFAULT_SUBC_CLIENT_REAPER;
}

/** Resolved pool/bridge options from `config.bridge` (default 30000). */
export function resolveBridgePoolTransportOptions(config: AftConfig): {
  timeoutMs: number;
} {
  return {
    timeoutMs: config.bridge?.request_timeout_ms ?? DEFAULT_BRIDGE_REQUEST_TIMEOUT_MS,
  };
}

export interface ResolvedAftConfigPaths {
  userConfigPath: string;
  projectConfigPath: string;
}

export function migrateAftConfigLocations(
  projectDirectory: string,
  logger: Logger = { log, warn },
): AftConfigFileMigrationResult[] {
  if (hasPendingWindowsUserConfigMove()) return [];
  const paths = resolveCortexKitConfigPaths(projectDirectory);
  const legacy = resolveLegacyAftConfigSources(projectDirectory);
  return [
    migrateLegacyAftConfigFile({
      scope: "user",
      targetPath: paths.userConfigPath,
      legacySources: legacy.user,
      operatingHarness: "opencode",
      logger,
    }),
  ];
}

export function resolveAftConfigPaths(projectDirectory: string): ResolvedAftConfigPaths {
  return {
    userConfigPath: resolveCortexKitUserConfigReadPath(),
    projectConfigPath: resolveProjectConfigReadPath(projectDirectory, ACTIVE_HARNESS),
  };
}

/** Resolve the checkout whose project config controls OpenCode's registered tool schema. */
export function resolveOpenCodeRegistrationRoot(directory: string, worktree?: string): string {
  if (!worktree) return directory;
  const resolvedWorktree = resolvePath(worktree);
  // OpenCode uses the filesystem root as a sentinel for non-Git projects.
  return parsePath(resolvedWorktree).root === resolvedWorktree ? directory : resolvedWorktree;
}

export function buildConfigTierConfigureParams(
  projectDirectory: string,
  processState: Record<string, unknown> = {},
): Record<string, unknown> & {
  config: ConfigTier[];
  cortexkit_user_config_path: string;
  subc_client_reaper?: boolean;
} {
  const paths = resolveAftConfigPaths(projectDirectory);
  // Only plugin initialization supplies process state. Keep this user-tier
  // lifecycle switch out of per-project configure payloads, where it cannot
  // change an existing registration.
  const initialPluginState = Object.keys(processState).length > 0;
  return {
    ...processState,
    ...(initialPluginState
      ? {
          [SUBC_CLIENT_REAPER_PROCESS_KEY]: resolveSubcClientReaper(
            loadAftConfig(projectDirectory),
          ),
        }
      : {}),
    cortexkit_user_config_path: resolvePath(paths.userConfigPath),
    config: readConfigTiers(paths),
  };
}

// ---------------------------------------------------------------------------
// Public API: loadAftConfig
// ---------------------------------------------------------------------------

/**
 * Load and resolve the user and project config for one project.
 *
 * The result always carries a sorted `disabled_tools` list (absent user base
 * defaults to aft_move/aft_delete) and fully resolved `indexes`. Retired keys
 * are translated, except that removed data-layer keys refuse user config.
 * Throws {@link ConfigRejectedError} when the
 * document or security settings are invalid, or the resolved configuration is
 * incomplete; callers must then publish nothing
 * (startup) or keep their last-good config (reload).
 */
export function loadAftConfig(projectDirectory: string): AftConfig {
  configLoadErrors = [];
  configValidationErrors = [];
  configLoadSources = [];
  configLoadTexts = new Map();
  configLoadNotices = [];
  semanticInputSupplied = false;

  const { userConfigPath, projectConfigPath } = resolveAftConfigPaths(projectDirectory);
  const locationNotice = legacyProjectConfigLocationNotice(projectDirectory, projectConfigPath);
  if (locationNotice) {
    log(locationNotice);
    configLoadNotices.push({
      configPath: projectConfigPath,
      digest: "legacy-project-config-location",
      message: locationNotice,
    });
  }

  // Load user config first (base). Only a missing file receives the absent-base
  // disabled default; an unreadable or invalid candidate rejects the load.
  let config: AftConfig = loadConfigFromPath(userConfigPath, "user") ?? {
    disabled_tools: [...DEFAULT_DISABLED_TOOLS],
  };

  // Override with project config
  const projectConfig = loadConfigFromPath(projectConfigPath, "project");
  if (projectConfig) {
    const escapeReason = dropSandboxEscapeOverride(projectConfig.sandbox, "project");
    if (escapeReason) {
      warn(`Ignoring sandbox.escape from project config ${projectConfigPath} (${escapeReason})`);
    }
    const cardCheckReason = cardCheckDropReason(projectConfig.approvals, "project");
    if (cardCheckReason) {
      warn(
        `Ignoring approvals.card_check from project config ${projectConfigPath} (${cardCheckReason})`,
      );
    }
    if (
      projectConfig.semantic?.backend !== undefined ||
      projectConfig.semantic?.base_url !== undefined ||
      projectConfig.semantic?.api_key !== undefined
    ) {
      warn(
        "Ignoring semantic.backend/base_url/api_key from project config (security: use user config for external backends)",
      );
    }
    const strippedLspKeys = getProjectLspStrippedKeys(projectConfig.lsp);
    if (strippedLspKeys.length > 0) {
      warn(
        `Ignoring ${strippedLspKeys.join(", ")} from project config ${projectConfigPath} (security: these LSP settings only honor user-level config)`,
      );
    }
    const strippedTopLevelKeys = getStrippedTopLevelKeys(projectConfig, config);
    if (strippedTopLevelKeys.length > 0) {
      warn(
        `Ignoring ${strippedTopLevelKeys.join(", ")} from project config ${projectConfigPath} (security: these settings only honor user-level config — a project should not weaken security boundaries for the user)`,
      );
    }
    config = mergeConfigs(config, projectConfig);
  }

  const resolved: AftConfig = {
    ...config,
    disabled_tools: sortedUnique(config.disabled_tools ?? []),
    indexes: resolveIndexes(config.indexes),
  };
  if (resolved.approvals?.card_check === undefined) delete resolved.approvals;
  if (config.disabled_tools === undefined) {
    // Unreachable by construction; reject rather than silently enable every tool.
    throw new ConfigRejectedError(["invalid_resolved_config:missing:disabled_tools"]);
  }
  const invalid = validateResolvedConfig(resolved);
  if (invalid.length > 0) throw new ConfigRejectedError(invalid);
  // Queued with the migration notices, which the adapters deliver before any
  // ONNX Runtime download or index work starts.
  const costNotice = semanticCostNotice({
    userConfigPath,
    configFileLoaded: existsSync(userConfigPath) || existsSync(projectConfigPath),
    semanticEffective: resolved.indexes?.semantic === true,
    semanticInputSupplied,
    semanticBackend: resolved.semantic?.backend,
  });
  if (costNotice !== null) configLoadNotices.push(costNotice);
  return resolved;
}

/**
 * Identity of each config file a load for `projectDirectory` would read:
 * path plus device, inode, size, mtime and ctime, or "absent". Any edit,
 * replacement, chmod or deletion changes it.
 */
export function configFilesIdentity(projectDirectory: string): string {
  const { userConfigPath, projectConfigPath } = resolveAftConfigPaths(projectDirectory);
  return [userConfigPath, projectConfigPath]
    .map((path) => {
      try {
        const info = statSync(path, { bigint: true });
        return `${path}:${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;
      } catch {
        return `${path}:absent`;
      }
    })
    .join("|");
}

/**
 * Wrap a config loader for hot paths that only need the current value (the
 * OpenCode `chat.message` hook loads it on every message). A full load reads
 * and parses each file twice (once for the on-disk migration check, once to
 * load it) and validates the result; while neither file has changed, the last
 * successful result for the project is returned after two stat calls instead.
 *
 * The identity is taken before loading, so a file written during the load
 * (including the loader's own migration rewrite) forces one more load next
 * time. Rejected configurations are remembered by the same identity so an
 * unchanged invalid file is not repeatedly parsed; other failures remain retryable.
 */
export function createUnchangedConfigLoader(
  load: (projectDirectory: string) => AftConfig,
): (projectDirectory: string) => AftConfig {
  const lastLoads = new Map<
    string,
    { identity: string } & (
      | { config: AftConfig; rejection?: never }
      | { rejection: ConfigRejectedError; config?: never }
    )
  >();
  return (projectDirectory: string): AftConfig => {
    const identity = configFilesIdentity(projectDirectory);
    const last = lastLoads.get(projectDirectory);
    if (last && last.identity === identity) {
      if (last.rejection) throw last.rejection;
      return last.config;
    }
    try {
      const config = load(projectDirectory);
      lastLoads.set(projectDirectory, { identity, config });
      return config;
    } catch (error) {
      if (error instanceof ConfigRejectedError)
        lastLoads.set(projectDirectory, { identity, rejection: error });
      throw error;
    }
  };
}
