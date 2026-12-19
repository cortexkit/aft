// Leave time for dispatch and the reply around a 60-second first call-graph build wait.
const CALLGRAPH_TIMEOUT_MS = 75_000;

/**
 * Per-command transport timeout overrides (milliseconds), shared by every
 * harness adapter AND the bridge's own config clamping.
 *
 * Commands not listed fall back to the bridge-wide default (30s). Only extend
 * budgets for operations that legitimately walk the project file tree or wait
 * on external I/O (embedding API, index build). The goal is to absorb slow
 * first-call spikes without masking real hangs.
 *
 * This table lives in aft-bridge (not the plugins) so the semantic-timeout
 * clamp in bridge.ts and the per-call overrides in the plugins can never
 * drift apart again: the clamp must know the REAL transport budget of
 * `semantic_search`, which is this table's value — not the bridge default.
 */
export const LONG_RUNNING_COMMAND_TIMEOUT_MS: Record<string, number> = {
  callers: CALLGRAPH_TIMEOUT_MS,
  callgraph: CALLGRAPH_TIMEOUT_MS,
  call_tree: CALLGRAPH_TIMEOUT_MS,
  trace_to: CALLGRAPH_TIMEOUT_MS,
  trace_to_symbol: CALLGRAPH_TIMEOUT_MS,
  trace_data: CALLGRAPH_TIMEOUT_MS,
  impact: CALLGRAPH_TIMEOUT_MS,
  inspect: 60_000,
  grep: 60_000,
  glob: 60_000,
  search: 60_000,
  semantic_search: 60_000,
  // Parse and traverse every candidate source file; replacement also writes them.
  ast_search: 60_000,
  ast_replace: 60_000,
  // Directory outlines walk the tree; annotated zoom can build a call graph.
  outline: 60_000,
  zoom: 60_000,
  // Organizing imports may wait on a language server and validate the rewrite.
  import: 60_000,
  // Checkpoint, restore and undo can copy or restore many files in one operation.
  safety: 60_000,
};

/** Returns the per-command timeout override, or undefined to use the bridge default. */
export function timeoutForCommand(command: string): number | undefined {
  return LONG_RUNNING_COMMAND_TIMEOUT_MS[command];
}

/**
 * Passive health-check commands that must NEVER count toward bridge hang
 * escalation. The TUI sidebar polls `status` roughly every 1.5s; when the
 * bridge is busy with legitimate work (a Tier-2 dead_code scan, a big grep)
 * every request queues behind it. With the default 30s timeout and a hang
 * threshold of 2, two queued `status` polls time out and SIGKILL the bridge —
 * aborting the user's in-flight request that was waiting on the very same work
 * (issue #117: "the bridge keeps getting killed" during Edit/Read).
 *
 * A passive poll is not evidence of a hung bridge — it's evidence the bridge is
 * busy. These commands therefore (1) always get `keepBridgeOnTimeout` semantics
 * regardless of caller, so a timeout rejects only that poll and never kills, and
 * (2) use a short timeout so the poll falls back to the cached snapshot fast
 * instead of blocking the full 30s twice. State transitions still push fresh
 * snapshots (1s debounce), so a dropped poll costs nothing.
 */
export const PASSIVE_COMMANDS: ReadonlySet<string> = new Set(["status"]);

/** Short transport budget for passive polls — fail fast to cached, never block. */
export const PASSIVE_COMMAND_TIMEOUT_MS = 5_000;

/** True for passive health-check commands that must never escalate to a kill. */
export function isPassiveCommand(command: string): boolean {
  return PASSIVE_COMMANDS.has(command);
}

/**
 * Agent tools that only read project state, so repeating one cannot apply a
 * change twice. When the bridge's hang watchdog kills a silent child, a
 * pending call to one of these is sent again once on the respawned child;
 * every other command (edits, writes, bash, safety, ...) is never repeated
 * automatically, because the dead child may already have applied it.
 *
 * Names are the `tool_call` tool names (or the direct command name for
 * requests sent without `tool_call`).
 */
export const READ_ONLY_RETRY_COMMANDS: ReadonlySet<string> = new Set([
  "read",
  "outline",
  "zoom",
  "grep",
  "glob",
  "search",
  "callgraph",
  "inspect",
]);

/** True when a call to `tool` may be repeated after the bridge restarts. */
export function isReadOnlyRetryCommand(tool: string): boolean {
  return READ_ONLY_RETRY_COMMANDS.has(tool);
}
