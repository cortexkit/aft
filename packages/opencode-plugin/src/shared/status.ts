import {
  DEFAULT_OUTSIDE_PROJECT,
  diskPausedIndexLabel,
  formatSearchIndexLabel,
  formatSemanticIndexStatus,
  indexDiskPauseMessage,
  type OutsideProject,
  type SemanticIndexStatusKind,
  semanticIndexStatusKind,
} from "@cortexkit/aft-bridge";

/**
 * The semantic-index status formatter lives in @cortexkit/aft-bridge because
 * both plugin hosts render it and two copies is how the same defect once
 * shipped twice. Re-exported here so this module stays the one status import
 * for the rest of the plugin.
 */
export {
  diskPausedIndexLabel,
  formatSearchIndexLabel,
  formatSemanticIndexStatus,
  type SemanticIndexStatusKind,
  semanticIndexStatusKind,
};

/**
 * What the sidebar and status dialog show before AFT has started for this
 * project. AFT starts on the first tool call, so until then there is nothing
 * to report beyond that fact.
 */
export const NOT_STARTED_STATUS_TEXT = "Starts on the first tool call.";

/** Inline code, unless the text already marks a command inside it. */
function inlineCode(text: string): string {
  return text.includes("`") ? text : `\`${text}\``;
}

/**
 * The status label for a snapshot's semantic index, including the backend URL
 * and reason when the embedding backend is unavailable. Every surface that
 * shows the semantic status goes through this so none of them can drop the
 * reason and fall back to a bare word.
 */
export function formatSemanticIndexLabel(
  semantic: Pick<
    AftStatusSnapshot["semantic_index"],
    "status" | "stage" | "error" | "reason" | "backend_url" | "pending_reason"
  >,
): string {
  const diskPause = diskPausedIndexLabel(semantic.status, semantic.reason);
  if (diskPause) return diskPause;
  const label = formatSemanticIndexStatus(semantic.status, semantic.stage, semantic.error, {
    reason: semantic.reason,
    backendUrl: semantic.backend_url,
  });
  return semantic.pending_reason ? `${label} — ${semantic.pending_reason}` : label;
}

export interface StatusCompressionAggregate {
  events: number;
  original_tokens: number;
  compressed_tokens: number;
  savings_tokens: number;
}

export interface StatusCompression {
  project: StatusCompressionAggregate;
  session: StatusCompressionAggregate;
}

/**
 * Human health categories from the status snapshot. Each category is optional:
 * a missing value was not proven, so renderers must omit it instead of treating
 * absence as a clean zero.
 */
export interface StatusBar {
  disabled_categories?: string[];
  errors?: number;
  warnings?: number;
  todos?: number;
  /**
   * `no_language_server` means no server is running. `producer_missing`
   * masks both counts when an expected project producer has failed, even if
   * another server supplied counts; diagnostics_gaps identifies the failures.
   */
  diagnostics?: "no_language_server" | "producer_missing";
  diagnostics_gaps?: Array<{ language: string; producer: string; root: string }>;
}

export interface AftStatusSnapshot {
  version: string;
  project_root: string | null;
  canonical_root: string | null;
  cache_role: string;
  /**
   * True when at least one heavy AFT subsystem has been auto-disabled for
   * the current project root. `degraded_reasons` enumerates why (e.g.
   * `["home_root"]`, `["search_too_many_files:20000"]`). The sidebar / TUI
   * dialog surface this so users know `aft_search`, `aft_callgraph` etc.
   * won't return results from this session and can choose to open a
   * project subdirectory instead.
   */
  degraded: boolean;
  /** Machine-readable degraded-mode reasons. Empty when `degraded === false`. */
  degraded_reasons: string[];
  features: {
    format_on_edit: boolean;
    validate_on_edit: string;
    file_access: { outside_project: OutsideProject };
    search_index: boolean;
    semantic_search: boolean;
    callgraph_store: boolean;
  };
  search_index: {
    status: string;
    reason?: string | null;
    files: number | null;
    trigrams: number | null;
  };
  index_store_pause?: string;
  semantic_index: {
    status: string;
    backend?: string | null;
    model?: string | null;
    stage?: string | null;
    files?: number | null;
    entries_done?: number | null;
    entries_total?: number | null;
    refreshing_count: number;
    entries: number | null;
    dimension: number | null;
    error?: string | null;
    /** Engine's reason when `status === "backend_unavailable"`. */
    reason?: string | null;
    /** Configured remote embedding backend URL, when there is one. */
    backend_url?: string | null;
    /** Operator-only coordination line; never an agent tool failure reason. */
    pending_reason?: string | null;
    coordination_error?: {
      state: string;
      kind: string;
      reason: string;
      detail: string;
      retryable: boolean;
      retry_scheduled: boolean;
      retry_in_ms: number | null;
    };
  };
  disk: {
    storage_dir: string | null;
    data_store_bytes?: number | null;
    trigram_disk_bytes: number;
    semantic_disk_bytes: number;
  };
  lsp_servers: number | null;
  runtime: {
    live_watchers: number;
    live_actor_roots: number;
    open_routes: number;
  };
  symbol_cache: {
    local_entries: number;
    warm_entries: number;
  };
  storage_dir: string | null;
  /** Total checkpoints across all sessions sharing this bridge. */
  checkpoints_total: number | null;
  /** Current session's own slice of undo/checkpoint state. */
  session: {
    id: string;
    /** Passive reads do not enumerate the undo directory. */
    tracked_files: number | null;
    checkpoints: number | null;
  };
  /** Compression aggregate passthrough; rendering is added separately. */
  compression?: StatusCompression;
  /** Human health counts. Each unproven category stays absent rather than zero. */
  status_bar?: StatusBar;
  /**
   * Per-category health values from the same snapshot. The bridge sends
   * `status_bar` only once every category has a value; this field carries the
   * categories that do, so a renderer can show them while one producer (for
   * example dead-code without a callgraph) is unavailable. Absent when the
   * bridge predates the field or no category has a value yet.
   */
  status_bar_values?: StatusBar;
  /**
   * Human-readable explanation for a synthetic snapshot (e.g.
   * `cache_role === "not_initialized"`). When the plugin returns a placeholder
   * because no bridge has been spawned yet, this message tells the user what
   * to expect; the TUI dialog renders it instead of an empty grid of zeros.
   * Empty string when the snapshot is real bridge data.
   */
  message: string;
  /**
   * Present only when the plugin is in the config error state: its
   * configuration could not be used, so no bridge runs and every tool call
   * fails with this text. `message` then carries its one-line form.
   */
  config_error?: string;
  /**
   * Explicit bridge startup phase supplied by the plugin when synthesizing a
   * placeholder snapshot. Distinguishes a lazy, not-yet-started project
   * (`"not_started"`) from a bridge that is actually spawning or initializing
   * (`"starting"`), so UI surfaces like the OpenCode 2 footer do not have to
   * guess from `cache_role === "not_initialized"` or message text.
   */
  startup_state?: "not_started" | "starting" | "started";
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}

function readString(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

function readNullableString(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function readBoolean(value: unknown, fallback = false): boolean {
  return typeof value === "boolean" ? value : fallback;
}

function readNumber(value: unknown, fallback = 0): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

function readOptionalNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function readCompressionAggregate(value: unknown): StatusCompressionAggregate {
  const aggregate = asRecord(value);
  return {
    events: readNumber(aggregate.events),
    original_tokens: readNumber(aggregate.original_tokens),
    compressed_tokens: readNumber(aggregate.compressed_tokens),
    savings_tokens: readNumber(aggregate.savings_tokens),
  };
}

function readCompression(value: unknown): StatusCompression | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const compression = asRecord(value);
  // No previously validated totals were available while the database was busy.
  if (compression.project === null && compression.session === null) return undefined;
  return {
    project: readCompressionAggregate(compression.project),
    session: readCompressionAggregate(compression.session),
  };
}

function readStatusBar(value: unknown, previous?: StatusBar): StatusBar | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const bar = asRecord(value);
  const disabled = Array.isArray(bar.disabled_categories)
    ? bar.disabled_categories.filter((key): key is string => typeof key === "string")
    : [];
  const noLanguageServer = bar.diagnostics === "no_language_server";
  const producerMissing = bar.diagnostics === "producer_missing";
  // Only lock contention skips an otherwise valid sample. Other unknown or
  // disabled states must still clear the displayed diagnostics.
  const fallback =
    bar.diagnostics_reason === "lsp_manager_busy" &&
    !noLanguageServer &&
    !producerMissing &&
    !disabled.includes("diagnostics") &&
    !previous?.diagnostics &&
    !previous?.disabled_categories?.includes("diagnostics")
      ? previous
      : undefined;
  const errors = readOptionalNumber(bar.errors) ?? fallback?.errors ?? null;
  const warnings = readOptionalNumber(bar.warnings) ?? fallback?.warnings ?? null;
  const todos = readOptionalNumber(bar.todos);
  const diagnosticsGaps = Array.isArray(bar.diagnostics_gaps)
    ? bar.diagnostics_gaps
        .map(asRecord)
        .filter(
          (gap) =>
            typeof gap.language === "string" &&
            typeof gap.producer === "string" &&
            typeof gap.root === "string",
        )
        .map((gap) => ({
          language: gap.language as string,
          producer: gap.producer as string,
          root: gap.root as string,
        }))
    : [];
  if (
    errors === null &&
    warnings === null &&
    todos === null &&
    !noLanguageServer &&
    !producerMissing &&
    disabled.length === 0
  ) {
    return undefined;
  }
  return {
    ...(disabled.length > 0 ? { disabled_categories: disabled } : {}),
    ...(errors !== null ? { errors } : {}),
    ...(warnings !== null ? { warnings } : {}),
    ...(todos !== null ? { todos } : {}),
    ...(noLanguageServer ? { diagnostics: "no_language_server" as const } : {}),
    ...(producerMissing
      ? { diagnostics: "producer_missing" as const, diagnostics_gaps: diagnosticsGaps }
      : {}),
  };
}

function formatFlag(enabled: boolean): string {
  return enabled ? "enabled" : "disabled";
}

function formatCount(value: number | null): string {
  return value == null ? "—" : value.toLocaleString("en-US");
}

/** Neutral label for cache_role. Worktree/read_only borrow the shared repo index; they are not a failure. */
export function formatCacheRoleLabel(role: string): string {
  if (role === "worktree") {
    return "worktree — shared repo index (built by the main checkout)";
  }
  if (role === "read_only") {
    return "read_only — sharing the repo index family (read-only borrow)";
  }
  return role;
}

/** One-liner for the sidebar. Worktree mode only; other roles stay silent. */
export function worktreeCacheRoleNote(role: string | undefined): string | null {
  if (role === "worktree") {
    return "shared repo index (built by the main checkout)";
  }
  return null;
}

export function formatSemanticRefreshing(refreshingCount: number): string | null {
  if (!Number.isFinite(refreshingCount) || refreshingCount <= 0) return null;
  if (refreshingCount > 20) return "Ready (many files refreshing)";
  return `Ready (${refreshingCount} file(s) refreshing)`;
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unitIndex = 0;

  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex++;
  }

  const decimals = value >= 10 || unitIndex === 0 ? 0 : 1;
  return `${value.toFixed(decimals)} ${units[unitIndex]}`;
}

/** Only a passive reader for the same Location and session may supply `previous`. */
export function coerceAftStatus(
  response: Record<string, unknown>,
  previous?: AftStatusSnapshot | null,
): AftStatusSnapshot {
  const features = asRecord(response.features);
  const outsideProject = asRecord(features.file_access).outside_project;
  const searchIndex = asRecord(response.search_index);
  const semanticIndex = asRecord(response.semantic_index);
  const coordination = asRecord(semanticIndex.coordination_error);
  const semanticConfig = {
    ...asRecord(response.semantic),
    ...asRecord((response as { semantic_config?: unknown }).semantic_config),
  };
  const disk = asRecord(response.disk);
  const symbolCache = asRecord(response.symbol_cache);
  const runtime = asRecord(response.runtime);
  const session = asRecord(response.session);

  return {
    version: readString(response.version, "unknown"),
    project_root: readNullableString(response.project_root),
    canonical_root: readNullableString(response.canonical_root),
    cache_role: readString(response.cache_role, "not_initialized"),
    degraded: readBoolean(response.degraded),
    degraded_reasons: Array.isArray(response.degraded_reasons)
      ? response.degraded_reasons.filter((r): r is string => typeof r === "string")
      : [],
    features: {
      format_on_edit: readBoolean(features.format_on_edit),
      validate_on_edit: readString(features.validate_on_edit, "off"),
      file_access: {
        outside_project:
          outsideProject === "allow" || outsideProject === "refuse"
            ? outsideProject
            : DEFAULT_OUTSIDE_PROJECT,
      },
      search_index: readBoolean(features.search_index ?? features.experimental_search_index),
      semantic_search: readBoolean(
        features.semantic_search ?? features.experimental_semantic_search,
      ),
      callgraph_store: readBoolean(features.callgraph_store),
    },
    search_index: {
      status: readString(searchIndex.status, "unknown"),
      ...(typeof searchIndex.reason === "string" ? { reason: searchIndex.reason } : {}),
      files: readOptionalNumber(searchIndex.files),
      trigrams: readOptionalNumber(searchIndex.trigrams),
    },
    index_store_pause: indexDiskPauseMessage(response),
    semantic_index: {
      status: readString(semanticIndex.status, "unknown"),
      backend: readNullableString(semanticIndex.backend ?? semanticConfig.backend),
      model: readNullableString(semanticIndex.model ?? semanticConfig.model),
      stage: readNullableString(semanticIndex.stage),
      files: readOptionalNumber(semanticIndex.files),
      entries_done: readOptionalNumber(semanticIndex.entries_done),
      entries_total: readOptionalNumber(semanticIndex.entries_total),
      refreshing_count: readNumber(semanticIndex.refreshing_count),
      entries: readOptionalNumber(semanticIndex.entries),
      dimension: readOptionalNumber(semanticIndex.dimension),
      error: readNullableString(semanticIndex.error),
      reason: readNullableString(semanticIndex.reason),
      backend_url: readNullableString(semanticIndex.backend_url),
      ...(typeof semanticIndex.pending_reason === "string" &&
      semanticIndex.pending_reason.length > 0
        ? { pending_reason: semanticIndex.pending_reason }
        : {}),
      ...(Object.keys(coordination).length > 0
        ? {
            coordination_error: {
              state: readString(coordination.state),
              kind: readString(coordination.kind),
              reason: readString(coordination.reason),
              detail: readString(coordination.detail),
              retryable: readBoolean(coordination.retryable),
              retry_scheduled: readBoolean(coordination.retry_scheduled),
              retry_in_ms: readOptionalNumber(coordination.retry_in_ms),
            },
          }
        : {}),
    },
    disk: {
      storage_dir: readNullableString(disk.storage_dir),
      data_store_bytes: readOptionalNumber(disk.data_store_bytes),
      trigram_disk_bytes: readNumber(disk.trigram_disk_bytes),
      semantic_disk_bytes: readNumber(disk.semantic_disk_bytes),
    },
    lsp_servers: readOptionalNumber(response.lsp_servers),
    runtime: {
      live_watchers: readNumber(runtime.live_watchers),
      live_actor_roots: readNumber(runtime.live_actor_roots),
      open_routes: readNumber(runtime.open_routes),
    },
    symbol_cache: {
      local_entries: readNumber(symbolCache.local_entries),
      warm_entries: readNumber(symbolCache.warm_entries),
    },
    storage_dir: readNullableString(response.storage_dir),
    checkpoints_total: readOptionalNumber(response.checkpoints_total),
    session: {
      id: readString(session.id, "__default__"),
      tracked_files: readOptionalNumber(session.tracked_files),
      checkpoints: readOptionalNumber(session.checkpoints),
    },
    compression: readCompression(response.compression),
    status_bar: readStatusBar(response.status_bar),
    status_bar_values: readStatusBar(
      response.status_bar_values,
      previous?.status_bar ?? previous?.status_bar_values,
    ),
    message: readString(response.message, ""),
    ...(typeof response.config_error === "string" && response.config_error.length > 0
      ? { config_error: response.config_error }
      : {}),
    ...(response.startup_state === "not_started" ||
    response.startup_state === "starting" ||
    response.startup_state === "started"
      ? { startup_state: response.startup_state }
      : {}),
  };
}

/**
 * Plain-text status renderer used by the Desktop `sendIgnoredMessage` path,
 * which can only show a plain string. The TUI dialog uses a custom JSX
 * component in `tui/index.tsx` (see `StatusDialog`) so it can render with
 * themed colors, proper flex columns, and right-aligned values instead of
 * monospace padding.
 */
export function formatStatusDialogMessage(status: AftStatusSnapshot): string {
  const lines = [
    `AFT version: ${status.version}`,
    `Project root: ${status.project_root ?? "(not configured)"}`,
    `Canonical root: ${status.canonical_root ?? "(not configured)"}`,
    `Cache role: ${formatCacheRoleLabel(status.cache_role)}`,
  ];
  appendDegradedStatus(lines, status, false);
  lines.push(
    "",
    "Enabled features",
    `- format_on_edit: ${formatFlag(status.features.format_on_edit)}`,
    `- search_index: ${formatFlag(status.features.search_index)}`,
    `- semantic_search: ${formatFlag(status.features.semantic_search)}`,
    `- callgraph_store: ${formatFlag(status.features.callgraph_store)}`,
    "",
    "Search index",
    `- status: ${formatSearchIndexLabel(status.search_index)}`,
    `- files: ${formatCount(status.search_index.files)}`,
    `- trigrams: ${formatCount(status.search_index.trigrams)}`,
    "",
    "Semantic index",
    `- status: ${formatSemanticIndexLabel(status.semantic_index)}`,
  );
  const refreshing = formatSemanticRefreshing(status.semantic_index.refreshing_count);
  if (refreshing) {
    lines.push(`- ${refreshing}`);
  }
  lines.push(`- entries: ${formatCount(status.semantic_index.entries)}`);
  if (status.semantic_index.backend) {
    lines.push(`- backend: ${status.semantic_index.backend}`);
  }
  if (status.semantic_index.model) {
    lines.push(`- model: ${status.semantic_index.model}`);
  }
  if (status.semantic_index.dimension != null) {
    lines.push(`- dimension: ${formatCount(status.semantic_index.dimension)}`);
  }

  if (status.disk.data_store_bytes != null) {
    lines.push("", "Disk usage", `- Index store: ${formatBytes(status.disk.data_store_bytes)}`);
  }
  if (status.index_store_pause) lines.push(`⚠ ${status.index_store_pause}`);
  lines.push(
    "",
    "Runtime",
    `- LSP servers: ${formatCount(status.lsp_servers)}`,
    `- symbol cache: ${formatCount(status.symbol_cache.local_entries)} local / ${formatCount(status.symbol_cache.warm_entries)} warm`,
  );

  if (status.storage_dir ?? status.disk.storage_dir) {
    lines.push(`- storage dir: ${status.storage_dir ?? status.disk.storage_dir}`);
  }

  const sb = status.status_bar ?? status.status_bar_values;
  if (sb) {
    for (const key of sb.disabled_categories ?? [])
      lines.push(`- ${key.replaceAll("_", " ")}: ○ off`);
    const rows = [
      ["errors", sb.errors],
      ["warnings", sb.warnings],
      ["todos", sb.todos],
    ].filter((row): row is [string, number] => typeof row[1] === "number");
    if (rows.length > 0) {
      lines.push("", "Code Health");
      for (const [label, value] of rows) lines.push(`- ${label}: ${formatCount(value)}`);
    }
  }

  lines.push(
    "",
    "Current session",
    `- id: ${status.session.id}`,
    `- tracked files: ${formatCount(status.session.tracked_files)}`,
    `- checkpoints: ${formatCount(status.session.checkpoints)}`,
    `- project checkpoints (all sessions): ${formatCount(status.checkpoints_total)}`,
  );

  if (status.semantic_index.stage) {
    lines.push("", "Semantic stage", status.semantic_index.stage);
  }
  if (status.semantic_index.files != null) {
    lines.push(`- semantic files: ${formatCount(status.semantic_index.files)}`);
  }
  if (status.semantic_index.entries_done != null || status.semantic_index.entries_total != null) {
    lines.push(
      `- semantic progress: ${formatCount(status.semantic_index.entries_done ?? null)} / ${formatCount(status.semantic_index.entries_total ?? null)}`,
    );
  }
  if (
    status.semantic_index.error &&
    !diskPausedIndexLabel(status.semantic_index.status, status.semantic_index.reason)
  ) {
    lines.push("", "Semantic error", status.semantic_index.error);
  }

  return lines.join("\n");
}

/**
 * Opening words of the reason the engine reports when it has turned git off
 * because Apple's developer tools are missing (MISSING_DEVELOPER_TOOLS_REASON
 * in crates/aft/src/developer_tools.rs).
 */
const GIT_OFF_REASON_PREFIX = "git features are off";

/**
 * How a surface should head the degraded state. A Mac without developer tools
 * is the normal state of a fresh machine and everything except git-backed
 * features works, so that case gets a calm warning mark naming what is off
 * instead of a capitalised DEGRADED next to the product name, which read as
 * broken. Any other reason (home directory as project root, too many files)
 * switches off heavy features and keeps the stronger wording.
 */
export function degradedHeaderMarker(reasons: readonly string[]): {
  /** Short header text: "⚠ git features off" or "DEGRADED". */
  text: string;
  /** Section heading for the status dialog. */
  heading: string;
  /** True for the git-only case, drawn as plain warning text rather than a badge. */
  calm: boolean;
} {
  if (reasons.length > 0 && reasons.every((reason) => reason.startsWith(GIT_OFF_REASON_PREFIX))) {
    return { text: "⚠ git features off", heading: "Git features off", calm: true };
  }
  return { text: "DEGRADED", heading: "Degraded mode", calm: false };
}

function appendDegradedStatus(lines: string[], status: AftStatusSnapshot, markdown: boolean): void {
  if (!status.degraded || status.degraded_reasons.length === 0) return;
  const { heading } = degradedHeaderMarker(status.degraded_reasons);
  lines.push("", markdown ? `### ${heading}` : heading);
  for (const reason of status.degraded_reasons) {
    const detail =
      reason === "home_root"
        ? "project root is your home directory; heavy indexes are disabled"
        : reason;
    lines.push(`- ${detail}`);
  }
}

export function formatStatusMarkdown(status: AftStatusSnapshot): string {
  const lines = [
    "## AFT Status",
    "",
    `- **Version:** \`${status.version}\``,
    `- **Project root:** \`${status.project_root ?? "(not configured)"}\``,
    `- **Canonical root:** \`${status.canonical_root ?? "(not configured)"}\``,
    `- **Cache role:** \`${formatCacheRoleLabel(status.cache_role)}\``,
  ];
  appendDegradedStatus(lines, status, true);
  lines.push(
    "",
    "### Enabled features",
    `- \`format_on_edit\`: ${formatFlag(status.features.format_on_edit)}`,
    `- \`search_index\`: ${formatFlag(status.features.search_index)}`,
    `- \`semantic_search\`: ${formatFlag(status.features.semantic_search)}`,
    `- \`callgraph_store\`: ${formatFlag(status.features.callgraph_store)}`,
    "",
    "### Search index",
    `- **Status:** \`${formatSearchIndexLabel(status.search_index)}\``,
    `- **Files:** ${formatCount(status.search_index.files)}`,
    `- **Trigrams:** ${formatCount(status.search_index.trigrams)}`,
    "",
    "### Semantic index",
    `- **Status:** ${inlineCode(formatSemanticIndexLabel(status.semantic_index))}`,
  );
  const refreshing = formatSemanticRefreshing(status.semantic_index.refreshing_count);
  if (refreshing) {
    lines.push(`- **Refresh:** ${refreshing}`);
  }
  lines.push(`- **Entries:** ${formatCount(status.semantic_index.entries)}`);
  if (status.semantic_index.backend) {
    lines.push(`- **Backend:** ${status.semantic_index.backend}`);
  }
  if (status.semantic_index.model) {
    lines.push(`- **Model:** ${status.semantic_index.model}`);
  }

  if (status.semantic_index.dimension != null) {
    lines.push(`- **Dimension:** ${formatCount(status.semantic_index.dimension)}`);
  }
  if (status.semantic_index.stage) {
    lines.push(`- **Stage:** ${status.semantic_index.stage}`);
  }
  if (status.semantic_index.files != null) {
    lines.push(`- **Files:** ${formatCount(status.semantic_index.files)}`);
  }
  if (status.semantic_index.entries_done != null || status.semantic_index.entries_total != null) {
    lines.push(
      `- **Progress:** ${formatCount(status.semantic_index.entries_done ?? null)} / ${formatCount(status.semantic_index.entries_total ?? null)}`,
    );
  }

  if (
    status.semantic_index.error &&
    !diskPausedIndexLabel(status.semantic_index.status, status.semantic_index.reason)
  ) {
    lines.push(`- **Error:** ${status.semantic_index.error}`);
  }

  lines.push(
    "",
    "### Disk usage",
    `- **Trigram index:** ${formatBytes(status.disk.trigram_disk_bytes)}`,
    `- **Semantic index:** ${formatBytes(status.disk.semantic_disk_bytes)}`,
    ...(status.index_store_pause ? [`⚠ ${status.index_store_pause}`] : []),
    "",
    "### Runtime",
    `- **LSP servers:** ${formatCount(status.lsp_servers)}`,
    `- **Symbol cache:** ${formatCount(status.symbol_cache.local_entries)} local / ${formatCount(status.symbol_cache.warm_entries)} warm`,
  );

  if (status.storage_dir ?? status.disk.storage_dir) {
    lines.push(`- **Storage dir:** \`${status.storage_dir ?? status.disk.storage_dir}\``);
  }

  const sb = status.status_bar ?? status.status_bar_values;
  if (sb) {
    for (const key of sb.disabled_categories ?? [])
      lines.push(`- **${key.replaceAll("_", " ")}:** ○ off`);
    const rows = [
      ["Errors", sb.errors],
      ["Warnings", sb.warnings],
      ["TODOs", sb.todos],
    ].filter((row): row is [string, number] => typeof row[1] === "number");
    if (rows.length > 0) {
      lines.push("", "### Code Health");
      for (const [label, value] of rows) lines.push(`- **${label}:** ${formatCount(value)}`);
    }
  }

  lines.push(
    "",
    "### Current session",
    `- **ID:** \`${status.session.id}\``,
    `- **Tracked files:** ${formatCount(status.session.tracked_files)}`,
    `- **Checkpoints:** ${formatCount(status.session.checkpoints)}`,
    `- **Project checkpoints (all sessions):** ${formatCount(status.checkpoints_total)}`,
  );

  return lines.join("\n");
}
