import { type AftStatusSnapshot, degradedHeaderMarker, type StatusBar } from "../shared/status";

function count(value: number | undefined, off = false): string {
  if (off) return "○";
  return value === undefined ? "?" : String(value);
}

/**
 * The errors/warnings part of the footer. With no language server running the
 * counts will never arrive, so the footer says that instead of showing `E? W?`
 * indefinitely.
 */
function diagnosticsPart(bar: StatusBar): string {
  if (bar.disabled_categories?.includes("diagnostics")) return "E○ W○";
  if (bar.diagnostics === "producer_missing") return "E? W?";
  if (
    bar.errors === undefined &&
    bar.warnings === undefined &&
    bar.diagnostics === "no_language_server"
  ) {
    return "no LSP";
  }
  return `E${count(bar.errors)} W${count(bar.warnings)}`;
}

/**
 * The V2 footer segment, or `null` when the segment should be omitted.
 *
 * Before AFT has started (it starts lazily on the first AFT tool call), the
 * plugin returns a synthetic snapshot with `startup_state: "not_started"` and
 * the footer omits the segment entirely rather than claiming "AFT starting…".
 * Before the initial status fetch settles (`status === null`) we also omit it
 * so an idle session does not flash "AFT starting…". Once a bridge spawn is
 * actually under way (`startup_state: "starting"`), the footer shows
 * `"AFT starting…"`. When `startup_state` is absent (older snapshots), a
 * `cache_role === "not_initialized"` snapshot falls back to `"AFT starting…"`.
 * After a real snapshot arrives, it shows every health category that has a
 * value and `?` for any that does not, because a producer that is unavailable
 * (for example no language server) can leave the complete `status_bar` missing
 * for the whole session. Dead code, unused exports and duplicates are not
 * shown: they are computed only by aft_inspect.
 */
export function formatAftStatusSegment(status: AftStatusSnapshot | null): string | null {
  // The config error state never produces a real snapshot; say so instead of
  // "starting", which would suggest the bridge is on its way.
  if (status?.config_error) return "AFT config error";
  if (!status) return null;
  if (status.startup_state === "not_started") return null;
  if (status.startup_state === "starting") return "AFT starting…";
  if (status.startup_state === undefined && status.cache_role === "not_initialized") {
    return "AFT starting…";
  }
  const bar: StatusBar = status.status_bar ?? status.status_bar_values ?? {};
  return `AFT ${diagnosticsPart(bar)} | T${count(bar.todos, bar.disabled_categories?.includes("todos"))}`;
}

export type AftSidebarSummary = {
  title: string;
  version?: string;
  search: string;
  semantic: string;
  health: string;
};
function healthSummary(bar: StatusBar | undefined): string {
  if (!bar) return "health pending";
  return `${diagnosticsPart(bar)} T${count(bar.todos, bar.disabled_categories?.includes("todos"))}`;
}

/**
 * A one-line-per-field digest of the status snapshot.
 *
 * This is no longer what the sidebar draws: the sidebar now renders the shared
 * panel in ./sidebar-view, which labels each section and reuses the status
 * wording ./sidebar.tsx established. The digest is still pinned by
 * test/tui/v2-status.test.ts.
 */
export function summarizeAftSidebar(status: AftStatusSnapshot | null): AftSidebarSummary {
  if (!status || status.cache_role === "not_initialized") {
    return {
      title: "AFT",
      search: "not initialized",
      semantic: "not initialized",
      health: "health pending",
    };
  }

  const semantic = status.semantic_index.stage
    ? `${status.semantic_index.status} (${status.semantic_index.stage})`
    : status.semantic_index.status;
  return {
    title: status.degraded
      ? `AFT · ${degradedHeaderMarker(status.degraded_reasons ?? []).text}`
      : "AFT",
    version: status.version || undefined,
    search: status.search_index.status,
    semantic,
    health: healthSummary(status.status_bar),
  };
}
