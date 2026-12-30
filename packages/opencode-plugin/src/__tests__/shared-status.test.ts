import { describe, expect, test } from "bun:test";
import {
  daemonMissingRuntimePrefix,
  daemonSemanticStatusWords,
} from "../../../aft-bridge/src/__tests__/test-utils/daemon-status-words.js";
import {
  coerceAftStatus,
  formatCacheRoleLabel,
  formatSemanticIndexLabel,
  formatSemanticIndexStatus,
  formatStatusDialogMessage,
  formatStatusMarkdown,
  semanticIndexStatusKind,
  worktreeCacheRoleNote,
} from "../shared/status.js";
import { formatAftStatusSegment } from "../tui/v2-status.js";

const baseResponse = Object.freeze({
  version: "0.0.0-test",
  project_root: "/tmp/project",
  features: {
    format_on_edit: false,
    validate_on_edit: "off",
    file_access: { outside_project: "ask" },
    search_index: true,
    semantic_search: true,
  },
  search_index: { status: "ready", files: 4, trigrams: 400 },
  semantic_index: {
    status: "ready",
    entries: 128,
    dimension: 384,
  },
  disk: {
    storage_dir: "/tmp/storage",
    trigram_disk_bytes: 1024,
    semantic_disk_bytes: 2048,
  },
  lsp_servers: 2,
  symbol_cache: { local_entries: 3, warm_entries: 6 },
  storage_dir: "/tmp/storage",
  semantic: {
    backend: "openai_compatible",
    model: "text-embedding-3-small",
    api_key: "{env:AFT_SEMANTIC_KEY}",
  },
});

describe("coerceAftStatus", () => {
  test("reports file_access.outside_project and ignores the retired flag", () => {
    for (const outside_project of ["allow", "ask_to_change", "ask", "refuse"] as const) {
      const { features } = coerceAftStatus({ features: { file_access: { outside_project } } });
      expect(features.file_access.outside_project).toBe(outside_project);
    }
    const { features } = coerceAftStatus({ features: { restrict_to_project_root: true } });
    expect(features.file_access.outside_project).toBe("ask_to_change");
    expect(features).not.toHaveProperty("restrict_to_project_root");
  });
  test("preserves known history counts and keeps null or missing counts unknown", () => {
    for (const [input, expected] of [
      [7, 7],
      [0, 0],
      [null, null],
      [undefined, null],
    ] as const) {
      const status = coerceAftStatus({
        ...baseResponse,
        checkpoints_total: input,
        session: { checkpoints: input, tracked_files: input },
      });
      expect(status.checkpoints_total).toBe(expected);
      expect(status.session.checkpoints).toBe(expected);
      expect(status.session.tracked_files).toBe(expected);
    }
    const missing = coerceAftStatus(baseResponse);
    expect(missing.checkpoints_total).toBeNull();
    expect(missing.session.checkpoints).toBeNull();
    expect(missing.session.tracked_files).toBeNull();
  });

  test("renders unknown history and LSP counts in the text dialog", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      lsp_servers: null,
      checkpoints_total: null,
      session: { checkpoints: null },
    });
    const dialog = formatStatusDialogMessage(status);
    expect(dialog).toContain("- LSP servers: —");
    expect(dialog).toContain("- tracked files: —");
    expect(dialog).toContain("- checkpoints: —");
    expect(dialog).toContain("- project checkpoints (all sessions): —");
  });

  test("text status dialog shows a single shared Index store size", () => {
    const dialog = formatStatusDialogMessage(
      coerceAftStatus({ ...baseResponse, disk: { ...baseResponse.disk, data_store_bytes: 4096 } }),
    );
    expect(dialog.match(/^- Index store: 4\.0 KB$/gm)).toHaveLength(1);
    expect(dialog).not.toMatch(/^- (trigram|semantic) index:/m);
  });

  test("status warns once when disk-full writes pause behind a serving index", () => {
    const paused = {
      status: "unavailable",
      reason: "disk_full",
      error:
        "Index storage is paused: the disk is full. AFT keeps serving the last complete index, if one exists, and tries again when more space frees up, or after a wait. The index may not include the newest changes.",
    };
    const status = coerceAftStatus({
      ...baseResponse,
      search_index: { ...paused, status: "ready" },
      semantic_index: paused,
      callgraph_store: paused,
      disk: { data_store_bytes: 4096 },
    });
    for (const text of [formatStatusDialogMessage(status), formatStatusMarkdown(status)]) {
      expect(text.match(/paused \(disk full\)/g)).toHaveLength(2);
      expect(text).toContain(`⚠ ${paused.error}`);
      expect(text.match(/Index storage is paused:/g)).toHaveLength(1);
    }
  });

  test("off inspect categories survive status parsing and never show stale counts", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      cache_role: "main",
      status_bar: null,
      status_bar_values: { disabled_categories: ["dead_code", "todos"] },
    });
    expect(status.status_bar_values?.disabled_categories).toEqual(["dead_code", "todos"]);
    expect(formatStatusDialogMessage(status)).toContain("dead code: ○ off");
    expect(formatStatusDialogMessage(status)).toContain("todos: ○ off");
    expect(formatAftStatusSegment(status)).toBe("AFT E? W? | T○");
  });
  test("adds backend and model when provided", () => {
    const status = coerceAftStatus(baseResponse as unknown as Record<string, unknown>);

    expect(status.semantic_index.backend).toBe("openai_compatible");
    expect(status.semantic_index.model).toBe("text-embedding-3-small");
    expect(status.semantic_index).not.toHaveProperty("api_key");
  });

  test("opencode_status_snapshot_includes_compression_passthrough", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      compression: {
        project: { events: 3, original_tokens: 300, compressed_tokens: 210, savings_tokens: 90 },
        session: { events: 1, original_tokens: 100, compressed_tokens: 70, savings_tokens: 30 },
      },
    } as unknown as Record<string, unknown>);

    expect(status.compression?.project.events).toBe(3);
    expect(status.compression?.session.savings_tokens).toBe(30);
    expect(
      coerceAftStatus({ compression: { project: null, session: null, stale: true } }).compression,
    ).toBeUndefined();
  });

  test("parses status_bar when present", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      cache_role: "main",
      status_bar: {
        errors: 7,
        warnings: 13,
        dead_code: 334,
        unused_exports: 222,
        duplicates: 1167,
        todos: 5,
        tier2_stale: true,
      },
    } as unknown as Record<string, unknown>);

    // Dead code, unused exports and duplicates are computed only by
    // aft_inspect; a snapshot from an older daemon that still carries them
    // does not bring them into the status bar.
    expect(status.status_bar).toEqual({ errors: 7, warnings: 13, todos: 5 });
    expect(formatAftStatusSegment(status)).toBe("AFT E7 W13 | T5");
  });

  test("home-root degradation renders as disabled heavy indexes", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      degraded: true,
      degraded_reasons: ["home_root"],
      features: { ...baseResponse.features, callgraph_store: false },
    } as unknown as Record<string, unknown>);

    expect(formatStatusDialogMessage(status)).toContain(
      "project root is your home directory; heavy indexes are disabled",
    );
    expect(formatStatusMarkdown(status)).toContain(
      "project root is your home directory; heavy indexes are disabled",
    );
    expect(formatStatusDialogMessage(status)).toContain("callgraph_store: disabled");
  });

  test("git off on a Mac without developer tools is headed calmly, with the explanation kept", () => {
    const reason =
      "git features are off: macOS developer tools are not installed. Install them with `xcode-select --install`.";
    const status = coerceAftStatus({
      ...baseResponse,
      degraded: true,
      degraded_reasons: [reason],
    } as unknown as Record<string, unknown>);
    for (const text of [formatStatusDialogMessage(status), formatStatusMarkdown(status)]) {
      expect(text).toContain("Git features off");
      expect(text).not.toContain("Degraded mode");
      expect(text).toContain(reason);
    }
  });

  test("status_bar is undefined when null (Tier-2 not populated)", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      status_bar: null,
    } as unknown as Record<string, unknown>);
    expect(status.status_bar).toBeUndefined();
  });

  test("reads per-category status_bar_values, dropping null categories", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      status_bar: null,
      status_bar_values: {
        errors: 0,
        warnings: null,
        dead_code: null,
        unused_exports: 3,
        duplicates: 2,
        todos: 1,
        tier2_stale: false,
      },
    } as unknown as Record<string, unknown>);
    expect(status.status_bar).toBeUndefined();
    expect(status.status_bar_values).toEqual({
      errors: 0,
      todos: 1,
    });
  });

  test("a busy LSP manager preserves only the previous diagnostic counts", () => {
    const previous = coerceAftStatus({
      ...baseResponse,
      status_bar: { errors: 0, warnings: 4, todos: 6 },
    });
    const busy = {
      diagnostics: "pending",
      diagnostics_reason: "lsp_manager_busy",
      errors: null,
      warnings: null,
      todos: 7,
    };
    const response = { status_bar: null, status_bar_values: busy, lsp_servers: null };
    const next = coerceAftStatus(response, previous);
    const standalone = coerceAftStatus(response);
    expect(standalone.status_bar_values).toEqual({ todos: 7 });
    expect(next).toEqual({
      ...standalone,
      status_bar_values: { errors: 0, warnings: 4, todos: 7 },
    });

    // A second busy sample can have no counts at all. Don't carry the old TODOs.
    const again = coerceAftStatus({ status_bar_values: { ...busy, todos: null } }, next);
    expect(again.status_bar_values).toEqual({ errors: 0, warnings: 4 });
  });

  test("disabled diagnostics and other unknown states break the chain of known counts", () => {
    const previous = coerceAftStatus({ status_bar_values: { errors: 1, warnings: 0 } });
    const busy = { diagnostics: "pending", diagnostics_reason: "lsp_manager_busy", todos: 7 };
    for (const values of [
      { ...busy, disabled_categories: ["diagnostics"] },
      { ...busy, diagnostics_reason: "applicability_unknown" },
      { diagnostics: "no_language_server" },
      { diagnostics: "producer_missing" },
    ]) {
      const next = coerceAftStatus({ status_bar_values: values }, previous);
      expect(next.status_bar_values?.errors).toBeUndefined();
      expect(next.status_bar_values?.warnings).toBeUndefined();
      expect(coerceAftStatus({ status_bar_values: busy }, next).status_bar_values).toEqual({
        todos: 7,
      });
    }
  });

  test("omits unproven health categories instead of coercing them to zero", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      status_bar: { errors: 7 },
    } as unknown as Record<string, unknown>);

    expect(status.status_bar).toEqual({ errors: 7 });
    const dialog = formatStatusDialogMessage(status);
    const markdown = formatStatusMarkdown(status);
    expect(dialog).toContain("- errors: 7");
    expect(dialog).not.toContain("- warnings:");
    expect(markdown).toContain("- **Errors:** 7");
    expect(markdown).not.toContain("- **Warnings:**");
  });
});

describe("formatStatus* output", () => {
  test("formats backend and model without leaking api key", () => {
    const status = coerceAftStatus(baseResponse as unknown as Record<string, unknown>);
    const dialog = formatStatusDialogMessage(status);
    const markdown = formatStatusMarkdown(status);

    expect(dialog).toContain("backend: openai_compatible");
    expect(dialog).toContain("model: text-embedding-3-small");
    expect(markdown).toContain("**Backend:** openai_compatible");
    expect(markdown).toContain("**Model:** text-embedding-3-small");
    expect(dialog).not.toContain("AFT_SEMANTIC_KEY");
    expect(markdown).not.toContain("AFT_SEMANTIC_KEY");
  });

  test("worktree cache role uses shared-index phrasing, not degraded", () => {
    expect(formatCacheRoleLabel("worktree")).toBe(
      "worktree — shared repo index (built by the main checkout)",
    );
    expect(formatCacheRoleLabel("read_only")).toBe(
      "read_only — sharing the repo index family (read-only borrow)",
    );
    expect(formatCacheRoleLabel("main")).toBe("main");
    expect(worktreeCacheRoleNote("worktree")).toBe(
      "shared repo index (built by the main checkout)",
    );
    expect(worktreeCacheRoleNote("main")).toBeNull();
    expect(worktreeCacheRoleNote("read_only")).toBeNull();

    const status = coerceAftStatus({
      ...baseResponse,
      cache_role: "worktree",
    } as unknown as Record<string, unknown>);
    const dialog = formatStatusDialogMessage(status);
    const markdown = formatStatusMarkdown(status);
    expect(dialog).toContain(
      "Cache role: worktree — shared repo index (built by the main checkout)",
    );
    expect(markdown).toContain("shared repo index (built by the main checkout)");
    expect(dialog.toLowerCase()).not.toContain("degraded");
    expect(markdown.toLowerCase()).not.toContain("degraded");
  });
});

/**
 * Both plugin hosts render the daemon's semantic status through one
 * implementation in @cortexkit/aft-bridge; its own tests cover the formatting
 * rules. What this harness has to prove is that the implementation it imports
 * is that one — if this plugin ever grows a private copy again, the copy is
 * what these assertions run against, and a copy that has not kept up fails
 * here.
 */
describe("semantic index status as this harness imports it", () => {
  test("classifies every status word the daemon can emit", () => {
    const unrenderable = daemonSemanticStatusWords().filter(
      (word) => semanticIndexStatusKind(word) === "unrecognized",
    );

    expect(unrenderable).toEqual([]);
  });

  test("a dead index is not rendered as a rebuild", () => {
    const label = formatSemanticIndexStatus(
      "building",
      "fingerprint_change",
      `${daemonMissingRuntimePrefix()} dlopen('libonnxruntime.dylib') failed: image not found`,
    );

    expect(label).not.toBe("Rebuilding (model changed)");
    expect(label).toContain("ONNX Runtime");
  });

  test("a backend outage reads as words rather than a wire token", () => {
    expect(formatSemanticIndexStatus("backend_unavailable", null)).toBe("backend unavailable");
  });

  test("a computer without a usable model shows off with the reason", () => {
    const reason =
      "No model yet. Download it with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB).";
    const status = coerceAftStatus({
      ...baseResponse,
      semantic_index: { status: "off", reason },
    } as unknown as Record<string, unknown>);

    expect(formatStatusDialogMessage(status)).toContain(`- status: off. ${reason}`);
    // The reason marks its command as code, so the row adds no code of its own.
    expect(formatStatusMarkdown(status)).toContain(`- **Status:** off. ${reason}`);
  });

  test("an unreachable backend names its URL and reason instead of loading", () => {
    const status = coerceAftStatus({
      ...baseResponse,
      semantic_index: {
        status: "backend_unavailable",
        reason: "connection refused",
        backend_url: "http://localhost:1234/v1",
      },
    } as unknown as Record<string, unknown>);
    const expected = "backend unavailable (http://localhost:1234/v1): connection refused";

    expect(formatSemanticIndexLabel(status.semantic_index)).toBe(expected);
    expect(formatStatusDialogMessage(status)).toContain(`- status: ${expected}`);
    expect(formatStatusMarkdown(status)).toContain(expected);
    expect(formatStatusMarkdown(status)).not.toContain("loading");
  });
});

describe("operator semantic coordination status", () => {
  const cases = [
    [
      "Waiting for another AFT process that is embedding the same new code; results will follow.",
      undefined,
    ],
    [
      "Can't coordinate embedding with other AFT processes: permission denied. Retrying in 4s.",
      4000,
    ],
    [
      "Can't coordinate embedding with other AFT processes: permission denied. Retrying in 1m 20s.",
      80000,
    ],
    [
      "Can't coordinate embedding with other AFT processes: permission denied. No retry is scheduled.",
      null,
    ],
  ] as const;
  for (const [line, retryInMs] of cases) {
    test(`coerces and renders the exact operator line: ${line}`, () => {
      const error =
        retryInMs === undefined
          ? undefined
          : {
              state: "error",
              kind: "storage",
              reason: "Can't coordinate embedding with other AFT processes",
              detail: "permission denied",
              retryable: retryInMs !== null,
              retry_scheduled: retryInMs !== null,
              retry_in_ms: retryInMs,
            };
      const status = coerceAftStatus({
        project_root: "/project",
        cache_role: "main",
        semantic_index: { status: "ready", pending_reason: line, coordination_error: error },
      });
      expect(status.semantic_index.status).toBe("ready");
      expect(status.semantic_index.pending_reason).toBe(line);
      expect(status.semantic_index.coordination_error).toEqual(error);
      expect(formatSemanticIndexLabel(status.semantic_index)).toBe(`ready — ${line}`);
      expect(formatStatusDialogMessage(status)).toContain(line);
      expect(formatStatusMarkdown(status)).toContain(line);
      expect(formatSemanticIndexStatus(status.semantic_index.status, null, null)).toBe("ready");
    });
  }
});
