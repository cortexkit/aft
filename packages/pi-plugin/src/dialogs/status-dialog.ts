/**
 * AFT status dialog for Pi.
 *
 * Mirrors the @cortexkit/opencode-magic-context Pi `/ctx-status` pattern:
 * `ctx.ui.custom<undefined>(...)` opens an overlay backed by a Component
 * that implements its own render + handleInput. Unlike OpenCode's TUI
 * (which uses @opentui/solid with flex primitives), Pi's TUI is
 * line-oriented and monospace — so column alignment via `padEnd` IS the
 * idiomatic approach here, and looks correct because the host renders
 * lines in a fixed-width font.
 *
 * Refresh cadence (REFRESH_INTERVAL_MS) is short enough that status
 * transitions like "loading → ready" surface live in the dialog without
 * the user needing to close and re-open it.
 */

import { compressionSavingsPercent } from "@cortexkit/aft-bridge";
import type { ExtensionAPI, ExtensionCommandContext, Theme } from "@earendil-works/pi-coding-agent";
import { matchesKey, setKittyProtocolActive } from "@earendil-works/pi-tui/dist/keys.js";
import type { Component, TUI } from "@earendil-works/pi-tui/dist/tui.js";
import {
  truncateToWidth,
  visibleWidth,
  wrapTextWithAnsi,
} from "@earendil-works/pi-tui/dist/utils.js";

import packageJson from "../../package.json";
import { detectPiHarness } from "../harness.js";
import {
  type AftStatusSnapshot,
  coerceAftStatus,
  diskPausedIndexLabel,
  formatBytes,
  formatCacheRoleLabel,
  formatSearchIndexLabel,
  formatSemanticIndexLabel,
  formatSemanticRefreshing,
  type StatusCompression,
  type StatusCompressionAggregate,
} from "../shared/status.js";
import { bridgeFor, callBridge, resolveSessionId } from "../tools/_shared.js";
import type { PluginContext } from "../types.js";

const REFRESH_INTERVAL_MS = 1500;
const OVERLAY_WIDTH = 84;

export async function showAftStatusDialog(
  pi: ExtensionAPI,
  extCtx: ExtensionCommandContext,
  pluginCtx: PluginContext,
): Promise<void> {
  const isOmp = detectPiHarness(pi) === "omp";
  let dialog: AftStatusDialogComponent | undefined;
  try {
    await extCtx.ui.custom<undefined>(
      (tui, theme, _keybindings, done) => {
        dialog = new AftStatusDialogComponent({ extCtx, pluginCtx, theme, tui, done });
        return dialog;
      },
      // oh-my-pi (OMP) owns the overlay placement; upstream Pi accepts a centered fixed width.
      isOmp
        ? { overlay: true }
        : { overlay: true, overlayOptions: { anchor: "center", width: OVERLAY_WIDTH } },
    );
  } finally {
    dialog?.dispose();
  }
}

interface DialogProps {
  extCtx: ExtensionCommandContext;
  pluginCtx: PluginContext;
  theme: Theme;
  tui: Pick<TUI, "requestRender"> & { terminal?: Pick<TUI["terminal"], "kittyProtocolActive"> };
  done: (value: undefined) => void;
}

class AftStatusDialogComponent implements Component {
  private readonly props: DialogProps;
  private snapshot: AftStatusSnapshot | null = null;
  private errorMessage: string | null = null;
  private refreshTimer: ReturnType<typeof setInterval> | null = null;
  private closed = false;
  private fetchPending = false;

  constructor(props: DialogProps) {
    this.props = props;
    // Initial fetch synchronously kicks off — render once before the
    // promise resolves so the dialog shows a "connecting" placeholder
    // immediately. When the response lands we call requestRender() to
    // repaint with real data.
    void this.fetchOnce();
    this.refreshTimer = setInterval(() => {
      if (this.closed) return;
      void this.fetchOnce();
    }, REFRESH_INTERVAL_MS);
  }

  private async fetchOnce(): Promise<void> {
    if (this.fetchPending) return;
    this.fetchPending = true;
    try {
      const bridge = bridgeFor(this.props.pluginCtx, this.props.extCtx.cwd);
      // Prefer the in-memory push-frame cache — that's the whole reason
      // the v0.24 status-push pipeline exists. Only fall through to the
      // bridge RPC when the cache is empty or belongs to another session.
      const sessionId = resolveSessionId(this.props.extCtx);
      const cached = bridge.getCachedStatus();
      const cachedSession = (cached as Record<string, unknown> | null)?.session as
        | Record<string, unknown>
        | undefined;
      const cachedSessionId = cachedSession?.id as string | undefined;
      const cacheUsable =
        cached !== null && cachedSessionId !== undefined && cachedSessionId === sessionId;
      const response = cacheUsable
        ? { success: true, ...cached }
        : await callBridge(bridge, "status", {}, this.props.extCtx);
      if (!cacheUsable) {
        bridge.cacheStatusSnapshot(response);
      }
      if (this.closed) return;
      this.snapshot = coerceAftStatus(response as Record<string, unknown>);
      this.errorMessage = null;
      this.props.tui.requestRender();
    } catch (err) {
      if (this.closed) return;
      this.errorMessage = err instanceof Error ? err.message : String(err);
      this.props.tui.requestRender();
    } finally {
      this.fetchPending = false;
    }
  }

  handleInput(data: string): void {
    // Pi's terminal negotiates Kitty mode; the bundled key parser has its own state.
    setKittyProtocolActive(this.props.tui.terminal?.kittyProtocolActive ?? false);
    if (matchesKey(data, "escape") || matchesKey(data, "ctrl+c") || matchesKey(data, "return")) {
      this.close();
    }
  }

  private close(): void {
    if (this.closed) return;
    this.dispose();
    this.props.done(undefined);
  }

  invalidate(): void {
    // stateless render — nothing to invalidate
  }

  render(width: number): string[] {
    // drawBorder reserves 2 border chars + 1 padding each side
    const innerWidth = Math.max(40, width - 4);
    const inner = renderInner(this.snapshot, this.errorMessage, this.props.theme, innerWidth);
    return drawBorder(inner, width, this.props.theme);
  }

  dispose(): void {
    this.closed = true;
    if (this.refreshTimer) {
      clearInterval(this.refreshTimer);
      this.refreshTimer = null;
    }
  }
}

function renderInner(
  s: AftStatusSnapshot | null,
  error: string | null,
  theme: Theme,
  innerWidth: number,
): string[] {
  const lines: string[] = [];

  // Title
  lines.push(
    `${theme.fg("accent", theme.bold("⚡ AFT Status"))}   ${theme.fg(
      "muted",
      `v${s?.version ?? packageJson.version}`,
    )}`,
  );
  lines.push("");

  if (error && !s) {
    lines.push(theme.fg("warning", error));
    lines.push("");
    lines.push(theme.fg("muted", "Press Escape to close"));
    return lines;
  }
  if (!s) {
    lines.push(theme.fg("muted", "Connecting to AFT…"));
    return lines;
  }

  // Header — paths span full width. truncate to inner width if too long
  // so they don't blow out the border. Keep label/value separated by
  // padded label so paths visually align across rows.
  lines.push(rowFull("Project root", s.project_root ?? "(not configured)", theme, innerWidth));
  lines.push(rowFull("Canonical root", s.canonical_root ?? "(not configured)", theme, innerWidth));
  // Worktree/read_only borrow the shared repo index — muted, not warning.
  const cacheTone: ToneColor = s.cache_role === "main" ? "accent" : "muted";
  lines.push(
    rowFull(
      "Cache role",
      theme.fg(cacheTone, formatCacheRoleLabel(s.cache_role)),
      theme,
      innerWidth,
    ),
  );
  lines.push("");

  // Two-column body — Pi's TUI is monospace, so padEnd-based columns
  // render correctly here (unlike the OpenCode TUI which is proportional).
  const colWidth = Math.floor((innerWidth - 2) / 2);
  const left: string[] = [];
  const right: string[] = [];

  // Left: search index
  left.push(theme.fg("muted", "Search index"));
  left.push(
    kv(
      "status",
      colorStatus(s.search_index.status, theme, formatSearchIndexLabel(s.search_index)),
      theme,
    ),
  );
  left.push(kv("files", formatCountShort(s.search_index.files), theme));
  left.push(kv("trigrams", formatCountShort(s.search_index.trigrams), theme));
  left.push(kv("disk", formatBytes(s.disk.trigram_disk_bytes), theme));

  // Right: semantic index
  right.push(theme.fg("muted", "Semantic index"));
  right.push(
    kv(
      "status",
      colorStatus(s.semantic_index.status, theme, formatSemanticIndexLabel(s.semantic_index)),
      theme,
    ),
  );
  const semanticRefreshing = formatSemanticRefreshing(s.semantic_index.refreshing_count);
  if (semanticRefreshing) right.push(theme.fg("muted", `  ${semanticRefreshing}`));
  right.push(kv("entries", formatCountShort(s.semantic_index.entries), theme));
  if (s.semantic_index.backend) right.push(kv("backend", s.semantic_index.backend, theme));
  if (s.semantic_index.model) right.push(kv("model", s.semantic_index.model, theme));
  if (s.semantic_index.dimension != null) {
    right.push(kv("dimension", String(s.semantic_index.dimension), theme));
  }
  right.push(kv("disk", formatBytes(s.disk.semantic_disk_bytes), theme));

  for (const line of renderColumns(left, right, colWidth)) lines.push(line);
  if (s.index_store_pause) {
    for (const line of wrapTextWithAnsi(`⚠ ${s.index_store_pause}`, innerWidth)) {
      lines.push(theme.fg("warning", line));
    }
  }
  lines.push("");

  // Runtime + current session row
  const left2: string[] = [];
  const right2: string[] = [];

  left2.push(theme.fg("muted", "Runtime"));
  left2.push(kv("LSP servers", String(s.lsp_servers), theme));
  left2.push(
    kv(
      "symbol cache",
      `${formatCountShort(s.symbol_cache.local_entries)} local · ${formatCountShort(s.symbol_cache.warm_entries)} warm`,
      theme,
    ),
  );

  right2.push(theme.fg("muted", "Current session"));
  right2.push(kv("tracked files", String(s.session.tracked_files), theme));
  right2.push(kv("checkpoints", s.session.checkpoints?.toString() ?? "—", theme));
  right2.push(kv("all-session", s.checkpoints_total?.toString() ?? "—", theme));

  for (const line of renderColumns(left2, right2, colWidth)) lines.push(line);
  lines.push("");

  // Features
  lines.push(theme.fg("muted", "Features"));
  lines.push(
    `  ${featureBadge("format_on_edit", s.features.format_on_edit, theme)}  ${featureBadge("search_index", s.features.search_index, theme)}  ${featureBadge("semantic_search", s.features.semantic_search, theme)}  ${featureBadge("callgraph_store", s.features.callgraph_store, theme)}`,
  );

  const compressionRows = formatCompressionStatusRows(s.compression);
  if (compressionRows.length > 0) {
    lines.push("");
    lines.push(theme.fg("muted", "Compression"));
    // Each row already contains its own indentation (scope headers are
    // flush-left, stat rows are indented by 2). Don't double-prefix.
    for (const row of compressionRows) lines.push(row);
  }

  // Optional semantic build progress
  if (s.semantic_index.stage) {
    lines.push("");
    lines.push(theme.fg("muted", "Semantic build progress"));
    lines.push(kv("stage", s.semantic_index.stage, theme));
    if (s.semantic_index.files != null) {
      lines.push(kv("files seen", formatCountShort(s.semantic_index.files), theme));
    }
    if (s.semantic_index.entries_done != null || s.semantic_index.entries_total != null) {
      lines.push(
        kv(
          "progress",
          `${formatCountShort(s.semantic_index.entries_done ?? null)} / ${formatCountShort(s.semantic_index.entries_total ?? null)}`,
          theme,
        ),
      );
    }
  }

  // Errors — full width, error color
  if (
    s.semantic_index.error &&
    !diskPausedIndexLabel(s.semantic_index.status, s.semantic_index.reason)
  ) {
    lines.push("");
    lines.push(theme.fg("error", `⚠ ${s.semantic_index.error}`));
  }
  if (error) {
    lines.push("");
    lines.push(theme.fg("warning", `⚠ ${error}`));
  }

  lines.push("");
  lines.push(theme.fg("muted", "Press Escape to close"));
  return lines;
}

export function renderStatusDialogInnerForTest(
  s: AftStatusSnapshot | null,
  error: string | null,
  theme: Theme,
  innerWidth: number,
): string[] {
  return renderInner(s, error, theme, innerWidth);
}

function appendCompressionScope(
  rows: string[],
  label: string,
  aggregate: StatusCompressionAggregate,
): void {
  const pct = compressionSavingsPercent(aggregate.original_tokens, aggregate.compressed_tokens);
  const savings = aggregate.savings_tokens;
  // Tabular layout matching OpenCode's sidebar/dialog: scope header line
  // followed by two stat lines (Tokens Saved + Compression Ratio). Pi's TUI
  // is monospace, so the kv() helper provides column alignment via the
  // outer renderInner pipeline.
  rows.push(label);
  rows.push(`  Tokens Saved        ${savings.toLocaleString("en-US")}`);
  rows.push(`  Compression Ratio   ${pct ?? 0}%`);
}

export function formatCompressionStatusRows(compression: StatusCompression | undefined): string[] {
  if (!compression || compression.project.events <= 0) return [];

  const rows: string[] = [];
  if (compression.session.events > 0) {
    appendCompressionScope(rows, "Session", compression.session);
  }
  appendCompressionScope(rows, "Project", compression.project);
  return rows;
}

type ToneColor = "accent" | "warning" | "error" | "muted" | "success";

function colorStatus(status: string, theme: Theme, label = status): string {
  switch (status) {
    case "ready":
      // some themes have "success", fall back to accent
      try {
        return theme.fg("success", label);
      } catch {
        return theme.fg("accent", label);
      }
    case "loading":
    case "building":
      return theme.fg("warning", label);
    case "failed":
    case "error":
      return theme.fg("error", label);
    case "disabled":
    case "off":
      return theme.fg("muted", label);
    default:
      return label;
  }
}

function featureBadge(name: string, enabled: boolean, theme: Theme): string {
  const indicator = enabled ? theme.fg("accent", "●") : theme.fg("muted", "○");
  const label = enabled ? name : theme.fg("muted", name);
  return `${indicator} ${label}`;
}

function kv(label: string, value: string, theme: Theme): string {
  return `  ${theme.fg("muted", `${label}:`)} ${value}`;
}

function rowFull(label: string, value: string, theme: Theme, innerWidth: number): string {
  const labelText = `${label}: `;
  const remaining = Math.max(10, innerWidth - visibleWidth(labelText));
  const truncated = truncateToWidth(value, remaining, "…");
  return `${theme.fg("muted", labelText)}${truncated}`;
}

/**
 * Pair two arrays of lines into a two-column layout. Each row is the
 * left line padded to `colWidth` (by visible width, ignoring ANSI escape
 * sequences) + a 2-space gutter + the right line. Missing lines on
 * either side render as blanks.
 */
function renderColumns(left: string[], right: string[], colWidth: number): string[] {
  const rows = Math.max(left.length, right.length);
  const out: string[] = [];
  for (let i = 0; i < rows; i++) {
    const l = left[i] ?? "";
    const r = right[i] ?? "";
    const visible = visibleWidth(l);
    const pad = " ".repeat(Math.max(0, colWidth - visible));
    out.push(`${l}${pad}  ${r}`);
  }
  return out;
}

function drawBorder(inner: string[], width: number, theme: Theme): string[] {
  const innerWidth = Math.max(40, width - 4);
  const border = (s: string) => theme.fg("borderMuted", s);

  const top = border(`╭${"─".repeat(innerWidth + 2)}╮`);
  const bottom = border(`╰${"─".repeat(innerWidth + 2)}╯`);
  const side = border("│");

  const out: string[] = [];
  out.push(top);
  for (const raw of inner) {
    const line = truncateToWidth(raw, innerWidth, "…");
    const visible = visibleWidth(line);
    const pad = " ".repeat(Math.max(0, innerWidth - visible));
    out.push(`${side} ${line}${pad} ${side}`);
  }
  out.push(bottom);
  return out;
}

function formatCountShort(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
  if (value >= 1_000) return `${Math.round(value / 1_000)}K`;
  return String(value);
}
