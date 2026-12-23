import { describe, expect, test } from "bun:test";

import { type AftStatusSnapshot, coerceAftStatus } from "../../src/shared/status.js";
import { formatAftStatusSegment, summarizeAftSidebar } from "../../src/tui/v2-status.js";

function snapshot(): AftStatusSnapshot {
  return {
    version: "0.55.1",
    project_root: "/work/project",
    canonical_root: "/work/project",
    cache_role: "main",
    degraded: false,
    degraded_reasons: [],
    features: {
      format_on_edit: true,
      validate_on_edit: "syntax",
      file_access: { outside_project: "refuse" },
      search_index: true,
      semantic_search: true,
      callgraph_store: true,
    },
    search_index: { status: "ready", files: 12, trigrams: 34 },
    semantic_index: {
      status: "loading",
      stage: "embedding",
      refreshing_count: 0,
      entries: 4,
      dimension: 384,
    },
    disk: { storage_dir: "/cache", trigram_disk_bytes: 1, semantic_disk_bytes: 2 },
    lsp_servers: 0,
    runtime: { live_watchers: 1, live_actor_roots: 1, open_routes: 1 },
    symbol_cache: { local_entries: 1, warm_entries: 2 },
    storage_dir: "/cache",
    checkpoints_total: 0,
    session: { id: "ses_1", tracked_files: 0, checkpoints: 0 },
    status_bar: {
      errors: 1,
      warnings: 2,
      todos: 6,
    },
    message: "",
  };
}

describe("V2 TUI status presentation", () => {
  test("renders the fleet-compatible AFT footer segment", () => {
    expect(formatAftStatusSegment(snapshot())).toBe("AFT E1 W2 | T6");
  });

  test("does not turn unproven health categories into clean zeroes", () => {
    const status = snapshot();
    status.status_bar = { warnings: 2 };
    expect(formatAftStatusSegment(status)).toBe("AFT E? W2 | T?");
  });

  test("omits the footer segment when AFT has not started yet and shows counts once started", () => {
    expect(formatAftStatusSegment(null)).toBeNull();
    const notStarted = coerceAftStatus({
      success: true,
      status: "not_initialized",
      cache_role: "not_initialized",
      startup_state: "not_started",
      message: "Starts on the first tool call.",
    });
    expect(notStarted.startup_state).toBe("not_started");
    expect(formatAftStatusSegment(notStarted)).toBeNull();

    // Once the bridge is up, the segment appears with its usual counts.
    expect(formatAftStatusSegment(snapshot())).toBe("AFT E1 W2 | T6");
  });

  test("shows AFT starting… only when a bridge spawn is actually in progress", () => {
    const starting = snapshot();
    starting.cache_role = "not_initialized";
    starting.startup_state = "starting";
    starting.status_bar = undefined;
    expect(formatAftStatusSegment(starting)).toBe("AFT starting…");

    // An explicit `started` state must never be overridden by a missing/legacy cache_role.
    const startedWithoutRole = snapshot();
    startedWithoutRole.cache_role = "not_initialized";
    startedWithoutRole.startup_state = "started";
    expect(formatAftStatusSegment(startedWithoutRole)).toBe("AFT E1 W2 | T6");

    // Legacy snapshots without `startup_state` still fall back to cache_role.
    const preReady = snapshot();
    preReady.cache_role = "not_initialized";
    preReady.status_bar = undefined;
    expect(formatAftStatusSegment(preReady)).toBe("AFT starting…");
  });

  test("shows known categories when one producer is unavailable", () => {
    // The bridge withholds the complete status_bar while any count has no
    // value, but still reports the counts it has.
    const status = snapshot();
    status.status_bar = undefined;
    status.status_bar_values = {
      errors: 0,
      warnings: 1,
      todos: 6,
    };
    expect(formatAftStatusSegment(status)).toBe("AFT E0 W1 | T6");
  });

  test("marks every category pending when a snapshot has no values yet", () => {
    const status = snapshot();
    status.status_bar = undefined;
    expect(formatAftStatusSegment(status)).toBe("AFT E? W? | T?");
  });

  test("names a missing language server instead of leaving E and W pending", () => {
    // The snapshot a 1-file project with no language server produces: the
    // todos count resolved, errors and warnings never will.
    const status = coerceAftStatus({
      version: "0.58.0",
      cache_role: "main",
      status_bar: null,
      status_bar_values: {
        errors: null,
        warnings: null,
        diagnostics: "no_language_server",
        todos: 0,
      },
    });
    expect(formatAftStatusSegment(status)).toBe("AFT no LSP | T0");
  });

  test("summarizes only the status data needed by the V2 sidebar slot", () => {
    expect(summarizeAftSidebar(snapshot())).toEqual({
      title: "AFT",
      version: "0.55.1",
      search: "ready",
      semantic: "loading (embedding)",
      health: "E1 W2 T6",
    });
  });

  test("a Mac without developer tools is titled git features off, not DEGRADED", () => {
    const gitOff = {
      ...snapshot(),
      degraded: true,
      degraded_reasons: ["git features are off: macOS developer tools are not installed."],
    };
    expect(summarizeAftSidebar(gitOff).title).toBe("AFT · ⚠ git features off");
    const homeRoot = { ...snapshot(), degraded: true, degraded_reasons: ["home_root"] };
    expect(summarizeAftSidebar(homeRoot).title).toBe("AFT · DEGRADED");
  });
});
