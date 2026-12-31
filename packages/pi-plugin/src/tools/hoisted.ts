/**
 * Hoisted tool overrides — replace Pi's built-in read/write/edit/grep with
 * AFT-backed Rust implementations. Registering a tool with the same name as
 * a built-in replaces the built-in entirely.
 *
 * Each tool provides:
 *  - `promptSnippet` / `promptGuidelines`: teach the model our argument shape
 *    in Pi's system prompt (Pi's built-ins use generic one-liners otherwise).
 *  - `renderCall` / `renderResult` for `write` and `edit`: without these,
 *    Pi's ToolExecutionComponent falls back to the *built-in* renderer for
 *    same-named tools, which reads `path` and `edits[]` and can garble output
 *    when a renderer does not match the registered argument shape (issue #15).
 *  - Structured `details: { diff, firstChangedLine }` so the rendered diff
 *    also ends up in the agent's message stream, matching Pi's convention.
 *
 * `read` and `grep` keep the default text-only result rendering because our
 * payload (`path`, `pattern`) already aligns with Pi's built-in arg shape.
 */

import { existsSync } from "node:fs";
import { stat } from "node:fs/promises";
import { homedir } from "node:os";
import { isAbsolute, relative, resolve, sep } from "node:path";
import {
  decodeFileUrl,
  formatEditSummary,
  formatReadFooter as formatSharedReadFooter,
  GREP_DOCUMENTS_DESCRIPTION,
  DOCUMENT_EDIT_DESCRIPTION,
  hashlineTagSourceSentence,
  isFindReplaceOnlyEdit,
  needsTools,
  REVISION_REF_DESCRIPTION,
  REVISION_REF_TOOL_NOTE,
  reachesNetworkShare,
  relativePathEscapesRoot,
  renderDescription,
  revisionReadsOffered,
  revisionRefArg,
  shortenHomePath as shortenPath,
  splitSearchPaths,
  toolErrorFromResponse,
  toolName,
  writeBackupParts,
} from "@cortexkit/aft-bridge";
import type {
  AgentToolResult,
  ExtensionAPI,
  ExtensionContext,
  Theme,
} from "@earendil-works/pi-coding-agent";
import { Spacer } from "@earendil-works/pi-tui/dist/components/spacer.js";
import { Text } from "@earendil-works/pi-tui/dist/components/text.js";
import { type Component, Container } from "@earendil-works/pi-tui/dist/tui.js";
import { type Static, type TObject, Type } from "typebox";
import { resolveBashConfig, resolveGithubConfig, toolEnabled } from "../config.js";
import { hashlinePatchSections } from "../omp-approval.js";
import { OMP_FILESYSTEM_GREP, type OmpFilesystemGrepOptions } from "../omp-internal-urls.js";
import type { PluginContext } from "../types.js";
import {
  bridgeFor,
  callBridge,
  callToolCall,
  callToolCallForSession,
  coerceOptionalInt,
  contentResult,
  optionalInt,
  resolveSessionId,
  textResult,
  withPathAliasPreparation,
} from "./_shared.js";
import { formatDiffForPi } from "./diff-format.js";
import {
  asNumber,
  asRecord,
  asRecords,
  asString,
  collapsibleResult,
  formatUnifiedDiffForPi,
  numberedDiffsExceedCollapseLimit,
  type RenderResultOptionsLike,
  renderCollapsedSummary,
  renderNumberedDiff,
} from "./render-helpers.js";
import {
  GREP_OUTPUT_SCHEMA,
  grepStructuredContent,
  READ_OUTPUT_SCHEMA,
  withStructuredContent,
} from "./structured-results.js";

function isGithubResourcePath(value: string): boolean {
  return value.startsWith("issue://") || value.startsWith("pr://");
}

/**
 * Refusal for a GitHub address while github.write is off in this plugin's
 * config. Raised locally, without contacting AFT: the daemon could hold a
 * different config and would then publish without the confirmation prompt.
 */
function githubWriteDisabledError(): Error {
  return new Error(
    "GitHub comment writes are off. Nothing was posted or written locally. Ask the person to enable GitHub comment writes and reconnect the session.",
  );
}

async function executeGithubCommentEdit(
  ctx: PluginContext,
  extCtx: ExtensionContext,
  bridge: ReturnType<typeof bridgeFor>,
  rawArgs: Record<string, unknown>,
  sessionId: string | undefined,
): Promise<AgentToolResult<FileMutationDetails>> {
  if (!resolveGithubConfig(ctx.config).write) throw githubWriteDisabledError();
  const preview = await callToolCallForSession(bridge, "edit", rawArgs, sessionId, extCtx, {
    preview: true,
  });
  if (preview.success === false) throw toolErrorFromResponse("edit", preview);
  const body = typeof preview.preview_diff === "string" ? preview.preview_diff : preview.text;
  if (!extCtx.hasUI || typeof extCtx.ui?.confirm !== "function") {
    throw new Error("Permission denied: editing a GitHub comment requires an interactive UI.");
  }
  const approved = await extCtx.ui.confirm("Edit GitHub comment?", body, { signal: extCtx.signal });
  if (!approved) throw new Error("Permission denied: GitHub comment was not edited.");
  const response = await callToolCallForSession(bridge, "edit", rawArgs, sessionId, extCtx);
  if (response.success === false) throw toolErrorFromResponse("edit", response);
  return buildMutationResult(response);
}

type ReadAttachment = {
  kind?: unknown;
  mime?: unknown;
  data?: unknown;
  bytes?: unknown;
  width?: unknown;
  height?: unknown;
  resized?: unknown;
};

function readAttachments(response: Record<string, unknown>): ReadAttachment[] {
  return Array.isArray(response.attachments) ? (response.attachments as ReadAttachment[]) : [];
}

function formatAttachmentSize(bytes: unknown): string | undefined {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return undefined;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${Math.ceil(bytes / 1024)} KB`;
  return `${bytes} bytes`;
}

function formatReadAttachmentText(attachment: ReadAttachment): string {
  const mime = typeof attachment.mime === "string" ? attachment.mime : "application/octet-stream";
  const size = formatAttachmentSize(attachment.bytes);
  if (attachment.kind === "image" || mime.startsWith("image/")) {
    const dimensions =
      typeof attachment.width === "number" && typeof attachment.height === "number"
        ? `, ${attachment.width}×${attachment.height}`
        : "";
    const resized = attachment.resized === true ? ", resized" : "";
    return `Read image file [${mime}]${dimensions}${resized}${size ? `, ${size}` : ""}`;
  }
  if (attachment.kind === "pdf" || mime === "application/pdf") {
    return `Read PDF file${size ? ` [${size}]` : ""}`;
  }
  return `Read attachment [${mime}]${size ? ` ${size}` : ""}`;
}

const ISSUE_AND_PR_READ_DESCRIPTION =
  "GitHub issues and pull requests can be read with `issue://NUMBER` and `pr://NUMBER` (or `issue://OWNER/REPO/NUMBER` and `pr://OWNER/REPO/NUMBER`). Use `pr://NUMBER/diff` for the whole diff or `pr://NUMBER/diff/<path>` for an exact changed path (also with OWNER/REPO). Diff pages name the head SHA; use read, not outline or zoom.";

/** Reuse the user-tier github.read description gate across every GitHub-capable tool. */
export function whenGhReadEnabled(enabled: boolean, description: string): string {
  return enabled ? description : "";
}

const READ_DESCRIPTION =
  "Read file contents with line numbers or sorted directory entries. Use startLine/endLine or 1-based offset/limit for either. Directory limit defaults to and is capped at 1000; enumeration stops at 10,000 entries and partial listings carry a shown/total trailer. Backed by AFT's indexed Rust reader — faster than the built-in `read` on large repos. Supported images (PNG, JPEG, GIF, WebP) are returned as tool attachments; range arguments are ignored for them. PDF, Word, Excel, PowerPoint, EPUB and email files are returned as text with line numbers; lines like `── page 4 ──` name the place.";

function readDescription(ghReadEnabled: boolean): string {
  const githubDescription = whenGhReadEnabled(ghReadEnabled, ISSUE_AND_PR_READ_DESCRIPTION);
  return githubDescription ? `${READ_DESCRIPTION} ${githubDescription}` : READ_DESCRIPTION;
}

function visionCapabilityForPiModel(extCtx: { model?: { input?: unknown } }): boolean | undefined {
  return Array.isArray(extCtx.model?.input) ? extCtx.model.input.includes("image") : undefined;
}

function modelSupportsImages(extCtx: { model?: { input?: unknown } }): boolean {
  return visionCapabilityForPiModel(extCtx) === true;
}

const NON_VISION_IMAGE_NOTE =
  "[Current model does not support images. The image will be omitted from this request.]";

/**
 * Local shape for Pi's render context — the real type is exposed by
 * `@earendil-works/pi-coding-agent`'s internals but not publicly exported.
 * We only read `args`, `lastComponent`, and `isError` here; everything else is ignored.
 */
interface RenderContextLike {
  args: unknown;
  lastComponent: Component | undefined;
  isError: boolean;
}

function containsPath(parent: string, child: string): boolean {
  const rel = relative(parent, child);
  return !relativePathEscapesRoot(rel);
}

/**
 * Normalize a raw path argument: decode RFC 8089 `file:` URLs (models spell
 * local targets as file:///path) and expand a leading `~` to the user's home
 * directory. Runs before any filesystem stat or permission check so both see
 * the real target. The file: decode uses the shared byte-wise decoder so
 * Pi's permission check and the Rust resolver (subc_translate.rs
 * decode_file_url) judge the same filesystem path.
 */
function normalizePathInput(path: string): string {
  const decoded = decodeFileUrl(path);
  if (!decoded || !decoded.startsWith("~")) return decoded;
  if (decoded === "~") return homedir();
  if (decoded.startsWith(`~${sep}`) || decoded.startsWith("~/")) {
    return resolve(homedir(), decoded.slice(2));
  }
  return decoded;
}

function absoluteSearchPath(cwd: string, target: string): string {
  const expanded = normalizePathInput(target);
  return isAbsolute(expanded) ? expanded : resolve(cwd, expanded);
}

function searchPathExists(cwd: string, target: string): boolean {
  const absolute = absoluteSearchPath(cwd, target);
  // The engine asks for a network folder before anything looks at it.
  return reachesNetworkShare(absolute, cwd) || existsSync(absolute);
}

/**
 * Under `refuse`, only an engine-confirmed saved grant passes the precheck.
 * Under `ask` and `allow`, the engine handles access on the tool call itself.
 */
export async function assertExternalDirectoryPermission(
  ctx: PluginContext,
  extCtx: ExtensionContext,
  target: string,
  options: {
    restrictToProjectRoot?: boolean;
    operation?: "read" | "write";
    kind?: "file" | "subtree";
  } = {},
): Promise<void> {
  if (!target) return;
  const expanded = normalizePathInput(target);
  const absoluteTarget = isAbsolute(expanded) ? expanded : resolve(extCtx.cwd, expanded);
  if (containsPath(extCtx.cwd, absoluteTarget)) return;

  if (options.restrictToProjectRoot === false) return;

  try {
    const grant = await callBridge(
      bridgeFor(ctx, extCtx.cwd),
      "outside_grant_covers",
      {
        path: absoluteTarget,
        operation: options.operation ?? "write",
        kind: options.kind ?? "file",
      },
      extCtx,
    );
    if (grant.success === true && grant.covered === true) return;
  } catch {
    // An unavailable or older bridge cannot confirm a saved grant.
  }
  throw new Error(
    `Blocked: '${absoluteTarget}' is outside the project. This call cannot ask for access.`,
  );
}

/** Also allow Rust-confirmed session-owned artifacts for reads. */
export async function assertExternalReadPermission(
  ctx: PluginContext,
  extCtx: ExtensionContext,
  target: string,
  restrictToProjectRoot = ctx.config.file_access?.outside_project === "refuse",
): Promise<void> {
  const expanded = normalizePathInput(target);
  const absoluteTarget = isAbsolute(expanded) ? expanded : resolve(extCtx.cwd, expanded);
  if (!restrictToProjectRoot || containsPath(extCtx.cwd, absoluteTarget)) return;
  try {
    const response = await callBridge(
      bridgeFor(ctx, extCtx.cwd),
      "bash_artifact_owned",
      {
        path: absoluteTarget,
      },
      extCtx,
    );
    if (response.success !== false && response.owned === true) return;
  } catch {
    // An unavailable ownership check must not relax the plugin's root restriction.
  }
  await assertExternalDirectoryPermission(ctx, extCtx, absoluteTarget, {
    restrictToProjectRoot,
    operation: "read",
  });
}

// OpenAI-compatible tool calling requires a root JSON Schema object.
// TypeBox unions of object variants serialize to a bare root-level `anyOf`, so
// keep these schemas flat and validate mode-specific required fields at runtime.
// Compatibility normalization runs before host validation, allowing legacy aliases
// to be converted while explicitly provided canonical fields remain authoritative.
/** The optional `ref` property offered while `revision_reads` is on. */
const RevisionRefParam = {
  ref: Type.Optional(Type.String({ description: REVISION_REF_DESCRIPTION })),
};

/**
 * `params` with the `ref` (git revision) property added when this config
 * offers it. Path-alias tools copy their definition when registered, so for
 * them the offer is decided once, at registration; the engine still refuses a
 * `ref` call by name if `revision_reads` is later turned off.
 */
export function withRevisionRefParam<T extends TObject>(
  params: T,
  config: PluginContext["config"],
): T {
  if (!revisionReadsOffered(config)) return params;
  return Type.Object({ ...params.properties, ...RevisionRefParam }) as unknown as T;
}

/** A tool description with the `ref` sentence added when this config offers it. */
export function withRevisionRefNote(
  description: string,
  config: PluginContext["config"],
  extra = "",
): string {
  if (!revisionReadsOffered(config)) return description;
  const note = `${REVISION_REF_TOOL_NOTE}${extra ? ` ${extra}` : ""}`;
  return `${description}\n\n${note}`;
}

const ReadParams = Type.Object({
  path: Type.String({
    description: "Path to the file or directory to read (absolute or relative to project root)",
  }),
  startLine: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "1-based line or directory entry to start reading from",
  ),
  endLine: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "1-based line or directory entry to stop reading at (inclusive)",
  ),
  limit: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "Max lines (default: 2000) or directory entries (default and cap: 1000) to return",
  ),
  offset: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "1-based line or directory entry to start reading from (use with limit). Ignored if startLine is provided",
  ),
  with_hashline_tag: Type.Optional(Type.Boolean()),
});

const WriteParams = Type.Object({
  path: Type.String({
    description: "Path to the file to write (absolute or relative to project root)",
  }),
  content: Type.String({
    description: "Full file contents to write; for issue://N / pr://N, the comment body to post",
  }),
});

const BatchEditParams = Type.Object({
  oldString: Type.Optional(
    Type.String({ description: "Text to find for a batch find/replace edit" }),
  ),
  newString: Type.Optional(
    Type.String({
      description:
        "Replacement text for a batch find/replace edit. Use an empty string to delete the text.",
    }),
  ),
  replaceAll: Type.Optional(
    Type.Boolean({ description: "Replace every occurrence for this batch item" }),
  ),
  occurrence: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "1-based occurrence for this batch item (1 = first match)",
  ),
  startLine: optionalInt(
    1,
    Number.MAX_SAFE_INTEGER,
    "1-based start line for a batch line-range edit",
  ),
  endLine: optionalInt(1, Number.MAX_SAFE_INTEGER, "1-based end line for a batch line-range edit"),
  content: Type.Optional(
    Type.String({
      description: "Replacement text for a batch line-range edit (empty string deletes the lines)",
    }),
  ),
});

const EditParams = Type.Object({
  path: Type.String({
    description: "Path to the file to edit (absolute or relative to project root)",
  }),
  symbol: Type.Optional(
    Type.String({
      description:
        "Named symbol to replace; only meaningful together with `content`. A call carrying one without the other is incomplete.",
    }),
  ),
  content: Type.Optional(
    Type.String({
      description:
        "Replacement content for symbol mode; only meaningful together with `symbol`. A call carrying one without the other is incomplete. For whole-file writes, use the `write` tool.",
    }),
  ),
  appendContent: Type.Optional(
    Type.String({
      description:
        "Append text to the end of the file (creates the file if missing, parent dirs auto-created). Mixing with other edit modes is rejected.",
    }),
  ),
  edits: Type.Optional(
    Type.Array(BatchEditParams, {
      minItems: 1,
      description:
        "Batch edits — non-empty array of { oldString, newString }, { oldString, newString, replaceAll: true }, or { startLine, endLine, content } objects applied atomically.",
    }),
  ),
});

const HASHLINE_EDIT_GRAMMAR = [
  "Apply a hashline patch. Arguments are exactly `{patch}` where `patch` is a non-empty string. Server-owned preview control is outside this schema.",
  DOCUMENT_EDIT_DESCRIPTION,
  "",
  "Quick reference:",
  "- Header: `[path#TAG]`; TAG is exactly four hexadecimal digits from a current tagged read. Read every addressed row and gap boundary; REM and MV require a whole-file tagged read. Re-read after an edit before chaining: an edit-response tag can retain only changed context.",
  "- Same canonical path: multiple sections compose in patch order against pre-request coordinates.",
  "- Addresses: `0` (BOF), `N` (one line), `N.=M` (range; `N..=M`/`N..M` also work), `<N`/`>N` (gap before/after), `N*`/`<N*`/`>N*` (block), and `$`/`$-K` (EOF-relative). A plain `N` PUT replaces; use `<N` or `>N` to insert.",
  "- PUT text: `PUT <address>:` followed by one or more `+` body rows (`+` alone is blank). A final patch newline is allowed. PUT without `:` copies `@name` (or the anonymous register) and takes no body; names use `@` plus ASCII letters, digits, `_`, or `-`.",
  "- CUT: `CUT <address> [@name]`. REM: bare `REM` only, removing the whole file. MV: `MV <destination>` (one path; put a path with spaces in matching quotes), once and after any line operations. `*** Begin Patch`/`*** End Patch` is an optional envelope.",
].join("\n");

/**
 * The hashline `edit` description: the patch grammar plus the rule naming
 * which calls mint tags. That rule names the bash rewrite path and the AFT
 * navigation tools only when this configuration registers them.
 */
function hashlineEditDescription(config: PluginContext["config"]): string {
  const bashRewrites = toolEnabled(config, "bash") && resolveBashConfig(config).rewrite;
  const tagSources = hashlineTagSourceSentence(bashRewrites, (name) => toolEnabled(config, name));
  return `${HASHLINE_EDIT_GRAMMAR}\n- ${tagSources}`;
}

const HashlineEditParams = Type.Object(
  {
    patch: Type.String({
      minLength: 1,
      description:
        "Hashline patch text with one or more [path#TAG] sections and PUT/CUT/REM/MV operations",
    }),
  },
  { additionalProperties: false },
);

function stringList(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === "string")
    : [];
}

const GrepParams = Type.Object({
  pattern: Type.String({ description: "Regex pattern to search for" }),
  path: Type.Optional(
    Type.String({
      description: "Path scope (file or directory; absolute or relative to project root)",
    }),
  ),
  include: Type.Optional(
    Type.String({ description: "Glob filter for included files (e.g. '*.ts,*.tsx')" }),
  ),
  offset: Type.Optional(
    Type.Integer({
      minimum: 0,
      maximum: 100000,
      default: 0,
      description:
        "Rows of shown results to skip; follow the next offset the reply names. In Code Mode, pass `next_offset` as `offset` until it is null. `complete` and `truncated` describe the search, not whether another page exists.",
    }),
  ),
});

type GrepRuntimeParams = Static<typeof GrepParams> & {
  [OMP_FILESYSTEM_GREP]?: OmpFilesystemGrepOptions;
};

export interface ToolSurfaceFlags {
  hoistRead: boolean;
  hoistWrite: boolean;
  hoistEdit: boolean;
  hoistGrep: boolean;
  /** True when `file_access.outside_project` is `refuse`. */
  restrictToProjectRoot: boolean;
}

/** Details surfaced to both renderer and agent message stream. */
interface FileMutationDetails {
  diff?: string;
  firstChangedLine?: number;
  additions: number;
  deletions: number;
  replacements?: number;
  editsApplied?: number;
  diagnostics?: unknown[];
  /**
   * True when Rust returned `diff.truncated = true` — the before/after strings
   * were omitted because the file exceeded the diff size cap, so we have no
   * line-level diff to render. Both the agent-facing text and the TUI renderer
   * surface this explicitly rather than silently showing a summary.
   */
  truncated?: boolean;
  diffPreviewOmitted?: boolean;
  rolledBack?: boolean;
  /**
   * Whether AFT's auto-formatter ran on the post-write content. Mirrors the
   * `data.formatted` field from the Rust write/edit response. When true,
   * the file content on disk is what the formatter produced; when false,
   * `formatSkippedReason` explains why.
   */
  formatted?: boolean;
  /**
   * Reason the formatter was skipped, when `formatted=false`. One of the
   * documented values from `crates/aft-edit/src/format.rs::auto_format`:
   * `"unsupported_language"`, `"no_formatter_configured"`,
   * `"formatter_not_installed"`, `"formatter_excluded_path"`, `"file_changed"`,
   * `"file_deleted"`, `"timeout"`, `"error"`. Pi agents read this to decide whether to retry, fix config,
   * or accept the unformatted result.
   */
  formatSkippedReason?: string;
  /**
   * v0.27.1: Rust returns `no_op: true` when the post-write file content
   * is byte-identical to the pre-write state. This separates "matched but
   * produced no change" from a real `+0/-0` failure mode in the UI.
   * See GitHub #45.
   */
  noOp?: boolean;
  /**
   * One row per file a hashline patch changed, in patch order. Set only for
   * hashline `edit` results, whose call arguments carry no `path`, so the
   * renderer names the files from here and shows each file's diff under its
   * own header.
   */
  files?: MutationFileDetails[];
  complete?: boolean;
  partial?: boolean;
  stop_reason?: string;
  classifications?: Record<string, unknown>[];
  partialSummary?: string;
}

/** One file of a hashline `edit` result (see `buildHashlineMutationResult`). */
interface MutationFileDetails {
  /** The path as the patch named it (project-relative when inside the project). */
  path: string;
  /** For a move, the file the content moved from; `path` is the destination. */
  sourcePath?: string;
  /** Pi line-numbered diff of this file; absent when the file content did not change. */
  diff?: string;
  additions: number;
  deletions: number;
}

function readPathArg(args: unknown): string | undefined {
  return asString(asRecord(args)?.path);
}

function mutationFilePathArg(args: unknown): string | undefined {
  return asString(asRecord(args)?.path);
}

function hasOwn(record: Record<string, unknown>, key: string): boolean {
  return Object.hasOwn(record, key);
}

function validateBatchEdit(edit: unknown, index: number): void {
  if (!edit || typeof edit !== "object" || Array.isArray(edit)) {
    throw new Error(`batch: edit[${index}] must be an object`);
  }

  const record = edit as Record<string, unknown>;
  if (typeof record.oldString === "string") {
    return;
  }

  if (hasOwn(record, "startLine")) {
    if (
      typeof record.startLine !== "number" ||
      !Number.isInteger(record.startLine) ||
      record.startLine < 0
    ) {
      throw new Error(`batch: edit[${index}] 'startLine' must be a positive integer (1-based)`);
    }
    if (record.startLine === 0) {
      throw new Error(`batch: edit[${index}] 'startLine' must be >= 1 (1-based)`);
    }
    if (
      typeof record.endLine !== "number" ||
      !Number.isInteger(record.endLine) ||
      record.endLine < 0
    ) {
      throw new Error(`batch: edit[${index}] 'endLine' must be a positive integer (1-based)`);
    }
    if (record.endLine === 0) {
      throw new Error(`batch: edit[${index}] 'endLine' must be >= 1 (1-based)`);
    }
    return;
  }

  throw new Error(`batch: edit[${index}] must have either 'oldString' or 'startLine'/'endLine'`);
}

function validateBatchEdits(edits: unknown): void {
  if (edits === undefined) return;
  if (!Array.isArray(edits)) {
    throw new Error("batch: missing required param 'edits' (expected array)");
  }
  if (edits.length === 0) {
    throw new Error("batch: 'edits' array must not be empty");
  }
  edits.forEach((edit, index) => {
    validateBatchEdit(edit, index);
  });
}

function renderReadCall(args: unknown, theme: Theme, context: RenderContextLike): Text {
  const text = reuseText(context.lastComponent);
  const filePath = readPathArg(args);
  const pathDisplay = filePath
    ? theme.fg("accent", shortenPath(filePath))
    : theme.fg("toolOutput", "...");
  text.setText(`${theme.fg("toolTitle", theme.bold("read"))} ${pathDisplay}`);
  return text;
}

export function registerHoistedTools(
  pi: ExtensionAPI,
  ctx: PluginContext,
  surface: ToolSurfaceFlags,
): void {
  // AFT takes over the host slot names; there are no prefixed variants.
  const readName = "read";
  const writeName = "write";
  const editName = "edit";
  const grepName = "grep";

  if (surface.hoistRead) {
    pi.registerTool(
      withPathAliasPreparation({
        name: readName,
        label: readName,
        get description() {
          return withRevisionRefNote(
            readDescription(resolveGithubConfig(ctx.config).read),
            ctx.config,
          );
        },
        promptSnippet: "Read files or directories (supports offset/limit for either)",
        promptGuidelines: [`Use ${readName} to examine files instead of cat or sed.`],
        get parameters() {
          return withRevisionRefParam(ReadParams, ctx.config);
        },
        outputSchema: READ_OUTPUT_SCHEMA,
        async execute(
          _toolCallId: string,
          params: Static<typeof ReadParams>,
          _signal,
          _onUpdate,
          extCtx,
        ) {
          const bridge = bridgeFor(ctx, extCtx.cwd);
          const pathArg = readPathArg(params);
          if (typeof pathArg !== "string") {
            throw new Error("read: missing required parameter `path`");
          }
          // Models also write the range in snake case; ignoring it would start
          // the file over without a word.
          const spelled = params as Record<string, unknown>;
          const startLine = coerceOptionalInt(
            params.startLine ?? spelled.start_line,
            "startLine",
            1,
            Number.MAX_SAFE_INTEGER,
          );
          const endLine = coerceOptionalInt(
            params.endLine ?? spelled.end_line,
            "endLine",
            1,
            Number.MAX_SAFE_INTEGER,
          );
          const offset = coerceOptionalInt(params.offset, "offset", 1, Number.MAX_SAFE_INTEGER);
          const limit = coerceOptionalInt(params.limit, "limit", 1, Number.MAX_SAFE_INTEGER);
          // Resolve ~ / relative once and use the same value for the permission
          // check and the bridge. Without this, hoisted read bypassed Pi's
          // external-path prompt/deny layer while write/edit/grep were guarded.
          const filePath = await resolvePathArg(extCtx.cwd, pathArg);
          await assertExternalReadPermission(ctx, extCtx, filePath, surface.restrictToProjectRoot);
          const rawArgs: Record<string, unknown> = { filePath: pathArg };
          if (startLine !== undefined) rawArgs.startLine = startLine;
          if (endLine !== undefined) rawArgs.endLine = endLine;
          if (offset !== undefined) rawArgs.offset = offset;
          if (limit !== undefined) rawArgs.limit = limit;
          // Forward a caller's `ref` even while `revision_reads` is off and the
          // schema does not offer it: the engine then refuses it by name instead
          // of silently reading the working tree.
          const ref = revisionRefArg((params as Record<string, unknown>).ref);
          if (ref !== undefined) rawArgs.ref = ref;
          const visionCapability = visionCapabilityForPiModel(extCtx);
          if (visionCapability !== undefined) rawArgs.vision_capability = visionCapability;
          const wantsTag = params.with_hashline_tag === true;
          // The tagged result needs text from the same capture that minted the
          // tag; ordinary raw_text can come from a separate open.
          rawArgs.raw_text = wantsTag ? "hashline" : true;
          const {
            raw_text: rawText,
            hashline_raw_text: hashlineRawText,
            ...response
          } = await callToolCall(bridge, "read", rawArgs, extCtx);
          if (response.success === false) {
            throw new Error(response.text || response.message || "read failed");
          }
          const agentText = response.text;
          if (response.kind === "document" || response.document_pending === true) {
            return withStructuredContent(textResult(agentText, response), agentText);
          }
          if (wantsTag) {
            const tag = response.hashline_tag;
            if (
              typeof tag !== "string" ||
              tag.length === 0 ||
              typeof hashlineRawText !== "string"
            ) {
              const reason = response.hashline_tag_unavailable_reason;
              throw new Error(
                `read: Hashline tag unavailable${typeof reason === "string" ? `: ${reason}` : " for this read"}`,
              );
            }
            return withStructuredContent(textResult(agentText, response), {
              text: hashlineRawText,
              hashline_tag: tag,
            });
          }
          const attachments = readAttachments(response);
          if (attachments.length > 0) {
            const first = attachments[0];
            const mime = typeof first.mime === "string" ? first.mime : "";
            const note =
              typeof agentText === "string" && agentText.length > 0
                ? agentText
                : formatReadAttachmentText(first);
            if (first.kind === "image" || mime.startsWith("image/")) {
              const image = (text: string) =>
                typeof first.data === "string"
                  ? { type: "image", data: first.data, mimeType: mime, note: text }
                  : text;
              if (typeof first.data === "string" && modelSupportsImages(extCtx)) {
                return withStructuredContent(
                  contentResult(
                    [
                      { type: "text", text: note },
                      { type: "image", data: first.data, mimeType: mime },
                    ],
                    response,
                  ),
                  image(note),
                );
              }
              const text = `${note}\n${NON_VISION_IMAGE_NOTE}`;
              return withStructuredContent(textResult(text, response), image(text));
            }
            if (first.kind === "pdf" || mime === "application/pdf") {
              const text = `${note}\nPDFs aren't supported on the Pi harness yet.`;
              return withStructuredContent(textResult(text, response), text);
            }
            return withStructuredContent(textResult(note, response), note);
          }
          return withStructuredContent(
            textResult(agentText, response),
            typeof rawText === "string" ? rawText : agentText,
          );
        },
        renderCall(args, theme, context) {
          return renderReadCall(args, theme, context);
        },
      }),
    );
  }

  if (surface.hoistWrite) {
    const githubWriteDescription = resolveGithubConfig(ctx.config).write
      ? ' When enabled, `write("issue://N", content)` or `write("pr://N", content)` publishes a new comment.'
      : "";
    pi.registerTool<typeof WriteParams, FileMutationDetails>(
      withPathAliasPreparation({
        name: writeName,
        label: writeName,
        description: renderDescription(
          [
            "Write content to a file, creating it and parent directories automatically. ",
            ...writeBackupParts(),
            " Auto-formats when the project has a formatter configured. Uses `path`.",
            needsTools("edit", [" For partial edits, use the `", toolName("edit"), "` tool."]),
            ` Write very large new files in parts: a single call can exceed the model's output limit and is then aborted with empty arguments.${githubWriteDescription}`,
          ],
          (name) => {
            if (name === "edit") return editName;
            return toolEnabled(ctx.config, "aft_safety") ? "aft_safety" : undefined;
          },
        ),
        promptSnippet: "Create or overwrite files (uses path; auto-formats)",
        promptGuidelines: [`Use ${writeName} only for new files or complete rewrites.`],
        parameters: WriteParams,
        async execute(
          _toolCallId: string,
          params: Static<typeof WriteParams>,
          _signal,
          _onUpdate,
          extCtx,
        ) {
          const filePathArg = mutationFilePathArg(params);
          if (typeof filePathArg !== "string") {
            throw new Error("write: missing required parameter `path`");
          }
          if (isGithubResourcePath(filePathArg)) {
            const bridge = bridgeFor(ctx, extCtx.cwd);
            const rawArgs: Record<string, unknown> = {
              filePath: filePathArg,
              content: params.content,
            };
            if (!resolveGithubConfig(ctx.config).write) {
              throw githubWriteDisabledError();
            }
            if (!extCtx.hasUI || typeof extCtx.ui?.confirm !== "function") {
              throw new Error(
                "Permission denied: publishing a GitHub comment requires an interactive UI.",
              );
            }
            const approved = await extCtx.ui.confirm("Publish GitHub comment?", params.content, {
              signal: extCtx.signal,
            });
            if (!approved) throw new Error("Permission denied: GitHub comment was not published.");
            const response = await callToolCall(bridge, "write", rawArgs, extCtx);
            if (response.success === false) throw toolErrorFromResponse("write", response);
            return buildMutationResult(response);
          }
          // Resolve ~ and relative paths before the permission check. Pass the
          // original path string in the request so the path the agent receives
          // stays exactly as provided.
          const filePath = await resolvePathArg(extCtx.cwd, filePathArg);
          await assertExternalDirectoryPermission(ctx, extCtx, filePath, {
            restrictToProjectRoot: surface.restrictToProjectRoot,
          });
          const bridge = bridgeFor(ctx, extCtx.cwd);
          const rawArgs: Record<string, unknown> = {
            filePath: filePathArg,
            content: params.content,
          };
          const response = await callToolCall(bridge, "write", rawArgs, extCtx);
          if (response.success === false) {
            throw toolErrorFromResponse("write", response);
          }
          return buildMutationResult(response);
        },
        renderCall(args, theme, context) {
          return renderMutationCall("write", mutationFilePathArg(args ?? {}), theme, context);
        },
        renderResult(result, options = { expanded: false, isPartial: false }, theme, context) {
          return renderMutationResult(result, theme, context, options);
        },
      }),
    );
  }

  if (surface.hoistEdit && ctx.hashlineEffective === true) {
    pi.registerTool<typeof HashlineEditParams, FileMutationDetails>({
      name: editName,
      label: editName,
      description: hashlineEditDescription(ctx.config),
      promptSnippet: `Apply a tagged hashline patch through the ${editName} tool`,
      promptGuidelines: [
        "Read a file to obtain its current hashline tag before editing it.",
        "Pass exactly one patch string; paths and tags belong in patch section headers.",
      ],
      parameters: HashlineEditParams,
      async execute(
        _toolCallId: string,
        params: Static<typeof HashlineEditParams>,
        _signal,
        _onUpdate,
        extCtx,
      ) {
        const bridge = bridgeFor(ctx, extCtx.cwd);
        const sessionId = resolveSessionId(extCtx);
        const rawArgs = { patch: params.patch };
        const preflight = await callToolCallForSession(
          bridge,
          "hashline_preflight",
          rawArgs,
          sessionId,
          extCtx,
        );
        if (preflight.success === false) throw toolErrorFromResponse("edit", preflight);
        const targets = [
          ...stringList(preflight.affected_paths),
          ...stringList(preflight.mv_destinations),
        ];
        if (targets.some(isGithubResourcePath)) {
          return executeGithubCommentEdit(ctx, extCtx, bridge, rawArgs, sessionId);
        }
        for (const target of targets) {
          await assertExternalDirectoryPermission(
            ctx,
            extCtx,
            await resolvePathArg(extCtx.cwd, target),
            {
              restrictToProjectRoot: surface.restrictToProjectRoot,
            },
          );
        }
        const response = await callToolCallForSession(bridge, "edit", rawArgs, sessionId, extCtx);
        if (response.success === false) throw toolErrorFromResponse("edit", response);
        return buildHashlineMutationResult(response);
      },
      // Without these Pi renders this tool with its built-in `edit` renderer,
      // which reads `path` and so shows nothing for a `{patch}` call.
      renderCall(args, theme, context) {
        return renderHashlineEditCall(args, theme, context);
      },
      renderResult(result, options = { expanded: false, isPartial: false }, theme, context) {
        return renderMutationResult(result, theme, context, options);
      },
    });
  }

  if (surface.hoistEdit && ctx.hashlineEffective !== true) {
    pi.registerTool<typeof EditParams, FileMutationDetails>(
      withPathAliasPreparation({
        name: editName,
        label: editName,
        description:
          "Edit part of a file via `appendContent`, batch `edits[]`, or symbol plus `content`. `symbol` and `content` are only meaningful together; a call carrying one without the other is incomplete. Every edit is matched against the file as it was before the call, so one edit can't build on another, and edits must not overlap. Put `oldString` and `newString` in an item of `edits[]`. Finds the exact text in `oldString` and replaces it with `newString`; an empty `newString` deletes it. Batch `{ oldString, newString, replaceAll: true }` replaces every match. Provide exactly one mode per call: appendContent, edits[], or symbol plus content (mixing modes is rejected)." +
          ` ${DOCUMENT_EDIT_DESCRIPTION}` +
          (resolveGithubConfig(ctx.config).write
            ? ' GitHub conversation comments can be edited with `edit("issue://N/comments/K", edits=[{oldString, newString}])` or the equivalent `pr://` path.'
            : ""),
        promptSnippet:
          "Partial file edits via appendContent, edits[], or symbol plus content (exactly one mode per call).",
        promptGuidelines: [
          `Prefer ${editName} over ${writeName} when changing part of an existing file.`,
          `Use ${editName} with appendContent when adding text to the end of a file.`,
          "Use edits[] for multiple atomic changes in one file.",
          "Include enough surrounding context in an edits[] find/replace item to make the match unique, or set replaceAll/occurrence explicitly.",
        ],
        parameters: EditParams,
        async execute(
          _toolCallId: string,
          params: Static<typeof EditParams>,
          _signal,
          _onUpdate,
          extCtx,
        ) {
          const argsRecord = params as Record<string, unknown>;
          if (argsRecord.startLine !== undefined || argsRecord.endLine !== undefined) {
            throw new Error(
              "edit: 'startLine'/'endLine' are not top-level parameters. " +
                "For line-range edits, nest them inside the `edits` array: " +
                '`edits: [{ startLine: N, endLine: M, content: "..." }]`. ' +
                "For find/replace, use an item in `edits[]` instead.",
            );
          }

          const filePathArg = mutationFilePathArg(params);
          if (typeof filePathArg !== "string") {
            throw new Error("edit: missing required parameter `path`");
          }
          if (isGithubResourcePath(filePathArg)) {
            const edits = params.edits;
            if (!isFindReplaceOnlyEdit(argsRecord)) {
              throw new Error(
                "edit: GitHub resources support only edits[] find/replace entries with oldString and optional newString",
              );
            }
            return executeGithubCommentEdit(
              ctx,
              extCtx,
              bridgeFor(ctx, extCtx.cwd),
              { path: filePathArg, edits },
              resolveSessionId(extCtx),
            );
          }
          if (params.edits !== undefined) validateBatchEdits(params.edits);
          // Resolve ~ and relative paths before the permission check. Pass the
          // original path string in the request so the path the agent receives
          // stays exactly as provided.
          const filePath = await resolvePathArg(extCtx.cwd, filePathArg);
          await assertExternalDirectoryPermission(ctx, extCtx, filePath, {
            restrictToProjectRoot: surface.restrictToProjectRoot,
          });
          const bridge = bridgeFor(ctx, extCtx.cwd);
          const rawArgs: Record<string, unknown> = { path: filePathArg };
          for (const key of ["appendContent", "edits", "symbol", "content"] as const) {
            if (argsRecord[key] !== undefined) rawArgs[key] = argsRecord[key];
          }

          const response = await callToolCall(bridge, "edit", rawArgs, extCtx);
          if (response.success === false) {
            throw toolErrorFromResponse("edit", response);
          }
          return buildMutationResult(response);
        },
        renderCall(args, theme, context) {
          return renderMutationCall("edit", mutationFilePathArg(args ?? {}), theme, context);
        },
        renderResult(result, options = { expanded: false, isPartial: false }, theme, context) {
          return renderMutationResult(result, theme, context, options);
        },
      }),
    );
  }

  if (surface.hoistGrep) {
    pi.registerTool(
      withPathAliasPreparation({
        name: grepName,
        label: grepName,
        description:
          "Search for a regex pattern across files. Uses AFT's trigram index inside the project root for fast repeated queries, and falls back to ripgrep for paths outside the project root. Lockfiles, generated and minified files, logs and command output, and JSON data files are counted, not printed, unless `path` or `include` names them; the reply lists them with the value to pass. Long lines are shown as a window around the match. A large result starts with matching lines per file and a 40-line first page; pass `offset` to page. When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete." +
          GREP_DOCUMENTS_DESCRIPTION,
        promptSnippet: "Fast regex search across files (trigram-indexed inside the project root)",
        promptGuidelines: [`Prefer ${grepName} over bash-invoked find/rg for in-project searches.`],
        parameters: GrepParams,
        outputSchema: GREP_OUTPUT_SCHEMA,
        async execute(_toolCallId: string, params: GrepRuntimeParams, _signal, _onUpdate, extCtx) {
          const bridge = bridgeFor(ctx, extCtx.cwd);
          const req: Record<string, unknown> = { pattern: params.pattern };
          const omp = params[OMP_FILESYSTEM_GREP];
          const path = omp?.path ?? params.path;
          if (path) {
            const targets = Array.isArray(path)
              ? undefined
              : splitSearchPaths(path, {
                  resolve: (target) => absoluteSearchPath(extCtx.cwd, target),
                  exists: (target) => searchPathExists(extCtx.cwd, target),
                });
            const folders =
              targets?.map((target) => target.folder) ??
              (path as string[]).map((target) => absoluteSearchPath(extCtx.cwd, target));
            for (const folder of folders) {
              await assertExternalReadPermission(
                ctx,
                extCtx,
                folder,
                surface.restrictToProjectRoot,
              );
            }
            req.path =
              targets && targets.length > 1
                ? targets.map((target) => target.path)
                : await Promise.all(
                    [path].flat().map((target) => resolvePathArg(extCtx.cwd, target)),
                  );
          }
          if (omp?.case !== undefined) req.case_sensitive = omp.case;
          if (params.include) req.include = params.include;
          if (params.offset !== undefined) req.offset = params.offset;

          const response = await callToolCall(bridge, "grep", req, extCtx);
          if (response.success === false) {
            throw new Error(response.text || response.message || "grep failed");
          }
          return withStructuredContent(
            textResult((response.text as string | undefined) ?? "", response),
            grepStructuredContent(response),
          );
        },
      }),
    );
  }
}

// ---------------------------------------------------------------------------
// Mutation helpers — write and edit share result shape and rendering.
// ---------------------------------------------------------------------------

/**
 * Shape a bridge mutation response into an `AgentToolResult` Pi can render.
 * Exported for unit tests covering truncation, diagnostics, and batch-edit
 * summaries without spinning up a real bridge.
 */
export function buildMutationResult(
  response: Record<string, unknown>,
): AgentToolResult<FileMutationDetails> {
  const diffObj = response.diff as
    | {
        before?: string;
        after?: string;
        additions?: number;
        deletions?: number;
        truncated?: boolean;
      }
    | undefined;
  const additions = diffObj?.additions ?? 0;
  const deletions = diffObj?.deletions ?? 0;
  const replacements = response.replacements as number | undefined;
  const editsApplied = response.edits_applied as number | undefined;
  const diagnostics = response.lsp_diagnostics as unknown[] | undefined;
  const truncated = diffObj?.truncated === true;
  const rolledBack = response.rolled_back === true;
  // Rust v0.27.1: `no_op: true` when the file content is byte-identical to
  // the pre-write state — either the agent passed `oldString === newString`,
  // a formatter normalized the change away, or the replacement matched the
  // existing content. The match was satisfied (replacements > 0) but no net
  // file change landed. See GitHub #45.
  const noOp = response.no_op === true;
  // Format outcome — Rust writes return `formatted: bool` and, when
  // skipped, `format_skipped_reason: "<reason>"`. Forward both into
  // `details` so Pi agents can act on them (retry with different config,
  // accept the unformatted result, etc). The OpenCode plugin surfaces
  // these the same way; this is the Pi parity fix.
  const formatted = response.formatted as boolean | undefined;
  const formatSkippedReason = response.format_skipped_reason as string | undefined;
  const globFormatSkipReasons = response.format_skip_reasons as unknown;

  // Generate the Pi-style line-numbered diff when Rust gave us before/after
  // and the diff wasn't truncated. Truncated diffs carry `additions`/`deletions`
  // counts but no before/after strings, so we surface that explicitly in both
  // the agent-facing text and the TUI renderer instead of silently collapsing
  // to a summary-only output.
  let diffText: string | undefined;
  let firstChangedLine: number | undefined;
  if (response.document_edit === true) {
    const metadata = response.metadata as { diff?: unknown } | undefined;
    if (typeof metadata?.diff === "string") diffText = metadata.diff;
  } else if (
    diffObj &&
    !truncated &&
    typeof diffObj.before === "string" &&
    typeof diffObj.after === "string"
  ) {
    const piDiff = formatDiffForPi(diffObj.before, diffObj.after);
    diffText = piDiff.diff;
    firstChangedLine = piDiff.firstChangedLine;
  }

  let text = response.text as string | undefined;
  if (typeof text !== "string") {
    // Fallback only for unit tests and legacy cases where response.text is
    // missing. Normally the caller has already provided the summary text.
    text = formatEditSummary(response as Record<string, unknown>);
    if (noOp && !rolledBack && formatSkippedReason !== "file_changed") {
      text +=
        "\n\nNote: no net file change \u2014 the match was found and applied, but the file content is byte-identical to before. Likely causes: oldString and newString are identical, or a formatter normalized the change away.";
    }
    const skipNote = formatSkipReasonNote(formatSkippedReason);
    if (skipNote) text += `\n\n${skipNote}`;
    const globSkipNote = formatGlobSkipReasonsNote(globFormatSkipReasons);
    if (globSkipNote) text += `\n\n${globSkipNote}`;
    if (diagnostics && diagnostics.length > 0) {
      text += `\n\nLSP diagnostics:\n${formatDiagnosticsText(diagnostics)}`;
    }
  }

  return {
    content: [{ type: "text", text }],
    details: {
      diff: diffText,
      firstChangedLine,
      additions,
      deletions,
      replacements,
      editsApplied,
      diagnostics,
      truncated: truncated || undefined,
      rolledBack: rolledBack || undefined,
      formatted,
      formatSkippedReason,
      noOp: noOp || undefined,
    },
  };
}

/**
 * Shape a hashline `edit` reply into an `AgentToolResult`. A hashline reply
 * carries its diff as one unified patch per file in `metadata.files` rather
 * than the top-level `diff: {before, after}` object `buildMutationResult`
 * reads, so this maps those rows into the same `details` fields. The text
 * returned to the model is exactly what `buildMutationResult` produces.
 */
export function buildHashlineMutationResult(
  response: Record<string, unknown>,
): AgentToolResult<FileMutationDetails> {
  const result = buildMutationResult(response);
  // Only unconfirmed display rows carry a mutation state. They remain in the
  // classifications below, not in the file list used to render diffs and counts.
  const rows = asRecords(asRecord(response.metadata)?.files).filter(
    (row) => row.mutation_state === undefined || row.mutation_state === "applied",
  );
  const files = rows.map(hashlineFileDetails);
  const output = asString(response.output);
  const partialSummary = response.partial === true ? output?.split("\n", 1)[0] : undefined;

  const changed = files.filter((file) => file.diff !== undefined);
  // With several files each diff restarts its line numbers, so the combined
  // diff names every file above its part.
  const diff =
    changed.length === 0
      ? undefined
      : files.length === 1
        ? files[0]?.diff
        : files
            .map((file) =>
              file.diff === undefined
                ? mutationFileHeader(file)
                : `${mutationFileHeader(file)}\n${file.diff}`,
            )
            .join("\n");
  const firstChangedLine = rows
    .map((row) => firstChangedLineOfPatch(asString(row.patch) ?? ""))
    .find((line) => line !== undefined);
  return {
    ...result,
    details: {
      ...result.details,
      diff,
      diffPreviewOmitted: response.diff_preview_omitted === true || undefined,
      firstChangedLine,
      additions: files.reduce((sum, file) => sum + file.additions, 0),
      deletions: files.reduce((sum, file) => sum + file.deletions, 0),
      files,
      complete: typeof response.complete === "boolean" ? response.complete : undefined,
      partial: typeof response.partial === "boolean" ? response.partial : undefined,
      stop_reason: asString(response.stop_reason),
      classifications: asRecords(response.classifications),
      partialSummary,
    },
  };
}

/** One `metadata.files` row of a hashline reply, in the renderer's shape. */
function hashlineFileDetails(row: Record<string, unknown>): MutationFileDetails {
  const patch = asString(row.patch) ?? "";
  const diff = formatUnifiedDiffForPi(patch);
  return {
    path: asString(row.relativePath) ?? "",
    sourcePath: asString(row.sourcePath) ?? asString(row.movePath),
    diff: diff.length > 0 ? diff : undefined,
    additions: asNumber(row.additions) ?? 0,
    deletions: asNumber(row.deletions) ?? 0,
  };
}

/**
 * The new-file line number of the first changed line in a unified patch, the
 * same line `formatDiffForPi` reports. Undefined when the patch has no change.
 */
function firstChangedLineOfPatch(patch: string): number | undefined {
  let newLine: number | undefined;
  for (const line of patch.split("\n")) {
    const hunk = /^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(line);
    if (hunk) {
      newLine = Number(hunk[1]);
      continue;
    }
    // File headers (`---`/`+++`) come before the first hunk header.
    if (newLine === undefined) continue;
    if (line.startsWith("+") || line.startsWith("-")) return Math.max(1, newLine);
    if (line.startsWith(" ")) newLine++;
  }
  return undefined;
}

/** The file's display path, or `source → destination` for a move. */
function mutationFileName(file: MutationFileDetails): string {
  return file.sourcePath
    ? `${shortenPath(file.sourcePath)} → ${shortenPath(file.path)}`
    : shortenPath(file.path);
}

/** `path (+a/-d)`: the line above each file's part of a multi-file diff. */
function mutationFileHeader(file: MutationFileDetails): string {
  return `${mutationFileName(file)} (+${file.additions}/-${file.deletions})`;
}

function styledMutationFileHeader(file: MutationFileDetails, theme: Theme): string {
  const counts = theme.fg("muted", ` (+${file.additions}/-${file.deletions})`);
  return `${theme.fg("accent", mutationFileName(file))}${counts}`;
}

/** The first file's name plus how many more files there are, for one-line summaries. */
function mutationFilesLabel(files: MutationFileDetails[] | undefined): string | undefined {
  const first = files?.[0];
  if (!first || !files) return undefined;
  const name = mutationFileName(first);
  return files.length > 1 ? `${name} and ${files.length - 1} more` : name;
}

function formatGlobSkipReasonsNote(reasons: unknown): string | undefined {
  if (!Array.isArray(reasons)) return undefined;
  const actionable = reasons
    .filter((reason): reason is string => typeof reason === "string")
    .filter((reason) =>
      [
        "formatter_not_installed",
        "formatter_excluded_path",
        "file_changed",
        "timeout",
        "error",
      ].includes(reason),
    );
  if (actionable.length === 0) return undefined;
  return `Note: formatter skipped some glob edit result file(s): ${[...new Set(actionable)].sort().join(", ")}. See per-file format_skipped_reason values for details.`;
}

/**
 * Build a one-line agent-facing note for a non-benign format skip reason.
 * Returns undefined for benign reasons (no message worth surfacing) so the
 * caller can skip emitting a section header.
 */
function formatSkipReasonNote(reason: string | undefined): string | undefined {
  switch (reason) {
    case "formatter_not_installed":
      return "Note: formatter binary not installed; file written unformatted.";
    case "timeout":
      return "The formatter timed out. The file was written without formatting. If this keeps happening, ask the person to check the formatter or give it more time.";
    case "formatter_excluded_path":
      return "Note: formatter is configured to ignore this path (e.g. biome.json files.includes, .prettierignore). File written unformatted.";
    case "file_changed":
      return "The file changed before it could be formatted, so the newer version was kept. Read it before editing it again.";
    case "file_deleted":
      return "The file was deleted before it could be formatted, so the edit is gone.";
    case "error":
      return "Note: formatter exited with an unrecognized error; file written unformatted.";
    default:
      // unsupported_language, no_formatter_configured, undefined → silent
      return undefined;
  }
}

function formatDiagnosticsText(diagnostics: unknown[]): string {
  // Diagnostics come back as an array of { line, severity, message, ... }.
  // Keep the format compact and human-readable; fall back to JSON if shape
  // is unexpected.
  try {
    return diagnostics
      .map((d) => {
        if (d && typeof d === "object") {
          const obj = d as Record<string, unknown>;
          const line = obj.line ?? obj.startLine ?? "?";
          const severity = obj.severity ?? "info";
          const msg = obj.message ?? JSON.stringify(obj);
          return `  [${severity}] line ${line}: ${msg}`;
        }
        return `  ${String(d)}`;
      })
      .join("\n");
  } catch {
    return JSON.stringify(diagnostics, null, 2);
  }
}

/**
 * Reuse a compatible `Text` from `lastComponent`, or create a fresh one.
 * The runtime `instanceof` guard prevents a cross-branch re-render from
 * trying to use a `Container` as a `Text` (or vice versa) — today Pi keeps
 * call/result slots separate and each slot's branch is stable per call, so
 * this is defensive hardening rather than a current-bug fix.
 */
function reuseText(last: Component | undefined): Text {
  return last instanceof Text ? last : new Text("", 0, 0);
}

function reuseContainer(last: Component | undefined): Container {
  return last instanceof Container ? last : new Container();
}

export function renderMutationCall(
  toolName: "write" | "edit",
  filePath: string | undefined,
  theme: Theme,
  context: RenderContextLike,
): Text {
  const text = reuseText(context.lastComponent);
  const pathDisplay = filePath
    ? theme.fg("accent", shortenPath(filePath))
    : theme.fg("toolOutput", "...");
  text.setText(`${theme.fg("toolTitle", theme.bold(toolName))} ${pathDisplay}`);
  return text;
}

/**
 * The call row of a hashline `edit`: its arguments are only `{patch}`, so the
 * file comes from the patch's first `[path#TAG]` section header (with its `MV`
 * destination when it moves), followed by how many other files it names.
 */
export function renderHashlineEditCall(
  args: unknown,
  theme: Theme,
  context: RenderContextLike,
): Text {
  const text = reuseText(context.lastComponent);
  const target = hashlinePatchTarget(asString(asRecord(args)?.patch));
  const targetDisplay = target
    ? `${theme.fg("accent", target.name)}${target.more > 0 ? theme.fg("muted", ` and ${target.more} more`) : ""}`
    : theme.fg("toolOutput", "...");
  text.setText(`${theme.fg("toolTitle", theme.bold("edit"))} ${targetDisplay}`);
  return text;
}

function hashlinePatchTarget(
  patch: string | undefined,
): { name: string; more: number } | undefined {
  if (!patch) return undefined;
  // Pi re-renders the call row while the model is still writing the patch, so
  // its last line can be incomplete; read the patch without it in that case.
  const sections =
    hashlinePatchSections(patch) ??
    hashlinePatchSections(patch.slice(0, patch.lastIndexOf("\n") + 1));
  const first = sections?.[0];
  if (!sections || !first) return undefined;
  const destination = first.moves[first.moves.length - 1];
  const name = destination
    ? `${shortenPath(first.path)} → ${shortenPath(destination)}`
    : shortenPath(first.path);
  const others = new Set(sections.flatMap((section) => [section.path, ...section.moves]));
  others.delete(first.path);
  if (destination) others.delete(destination);
  return { name, more: others.size };
}

export function renderMutationResult(
  result: AgentToolResult<FileMutationDetails>,
  theme: Theme,
  context: RenderContextLike,
  options: RenderResultOptionsLike = { expanded: true },
): Component {
  // Errors: red text.
  if (context.isError) {
    const errorText = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("\n")
      .trim();
    const text = reuseText(context.lastComponent);
    text.setText(`\n${theme.fg("error", errorText || "edit failed")}`);
    return text;
  }

  const details = result.details;
  if (details?.rolledBack) {
    const text = reuseText(context.lastComponent);
    text.setText(`\n${theme.fg("warning", formatEditSummary({ rolled_back: true }))}`);
    return text;
  }
  const diff = typeof details?.diff === "string" ? details.diff : undefined;
  const counts = `+${details?.additions ?? 0}/-${details?.deletions ?? 0}`;
  const partialSummary = details?.partialSummary && `${details.partialSummary} (${counts})`;

  // No diff (no-op edit or truncated diff): one-line summary. Truncation is
  // surfaced explicitly in muted text so the user isn't misled into thinking
  // a tiny summary reflects a tiny change. v0.27.1: when Rust signaled
  // `no_op: true`, attach a clear "no net change" suffix instead of a bare
  // `+0/-0` so the user can tell the agent's edit matched but produced no
  // file change (oldString === newString, or formatter reverted the diff).
  // See GitHub #45.
  if (!diff || details?.diffPreviewOmitted) {
    const additions = details?.additions ?? 0;
    const deletions = details?.deletions ?? 0;
    const countDetail =
      typeof details?.editsApplied === "number" && details.editsApplied > 1
        ? `, ${details.editsApplied} edits`
        : typeof details?.replacements === "number" && details.replacements > 1
          ? `, ${details.replacements} replacements`
          : "";
    const summary =
      partialSummary || theme.fg("success", `+${additions}/-${deletions}${countDetail}`);
    let suffix = "";
    if (details?.truncated) {
      suffix = ` ${theme.fg("muted", "(diff truncated)")}`;
    } else if (details?.noOp) {
      suffix = ` ${theme.fg("muted", "(no net change)")}`;
    }
    const notice = details?.diffPreviewOmitted
      ? theme.fg("muted", "Diff preview omitted: exceeds the response budget.")
      : undefined;
    const lines = [`${summary}${suffix}`];
    if (notice) lines.push(notice);
    if (options.expanded) {
      for (const file of details?.files ?? []) {
        if (file.sourcePath) lines.push(styledMutationFileHeader(file, theme));
      }
    }
    const full = reuseText(context.lastComponent);
    full.setText(`\n${lines.join("\n")}`);
    return collapsibleResult({
      summary: notice ? `${summary}${suffix} ${notice}` : `${summary}${suffix}`,
      full,
      expanded: options.expanded,
      context,
    });
  }

  const files = details?.files ?? [];
  const rawPath =
    context.args &&
    typeof context.args === "object" &&
    typeof (context.args as { path?: unknown }).path === "string"
      ? (context.args as { path: string }).path
      : undefined;
  // Hashline calls carry no `path` argument; their result names the files.
  const summaryLabel = rawPath ? shortenPath(rawPath) : mutationFilesLabel(details?.files);
  const summaryPath = summaryLabel ? ` ${summaryLabel}` : "";
  const summary = partialSummary || `edited${summaryPath} (${counts})`;

  // The spacer and numbered rows can prove collapse without styling any body
  // text. Shorter diffs still need the width probe because they can wrap.
  const spacerRows = 1;
  if (
    options.expanded !== true &&
    numberedDiffsExceedCollapseLimit(files.length > 1 ? files : [{ diff }], spacerRows)
  ) {
    return renderCollapsedSummary(summary, context);
  }

  const container = reuseContainer(context.lastComponent);
  container.clear();
  container.addChild(new Spacer(spacerRows));
  if (partialSummary) container.addChild(new Text(partialSummary, 0, 0));
  if (files.length > 1) {
    // A multi-file hashline patch: each file's diff restarts its line
    // numbers, so name every file above its diff.
    for (const file of files) {
      container.addChild(new Text(styledMutationFileHeader(file, theme), 1, 0));
      if (file.diff !== undefined) {
        container.addChild(new Text(renderNumberedDiff(file.diff, theme), 1, 0));
      }
    }
  } else {
    container.addChild(new Text(renderNumberedDiff(diff, theme), 1, 0));
  }
  return collapsibleResult({
    summary,
    full: container,
    expanded: options.expanded,
    context,
  });
}

/** Resolve a path argument to an absolute path if it exists, decoding file:
 * URLs and expanding `~`. */
export async function resolvePathArg(cwd: string, path: string): Promise<string> {
  const expanded = normalizePathInput(path);
  const abs = absoluteSearchPath(cwd, path);
  if (reachesNetworkShare(abs, cwd)) return abs;
  try {
    await stat(abs);
    return abs;
  } catch {
    return expanded;
  }
}

/**
 * Brace-aware split for OpenCode-style include args.
 *
 * Accepts:
 *   - "*.ts,*.tsx"            (comma-separated includes)
 *   - "**\/*.{vue,ts,tsx}"    (single glob with brace alternation)
 *   - "*.ts,**\/*.{vue,tsx}"  (mix of both)
 *
 * A naive split-by-`,` would chop `*.{vue,ts}` into `*.{vue` + `ts}`,
 * which then fails downstream globbing with
 * `unclosed alternate group; missing '}'`.
 */
export function splitIncludeGlobs(include: string): string[] {
  const out: string[] = [];
  let depth = 0;
  let buf = "";
  for (const ch of include) {
    if (ch === "{") {
      depth++;
      buf += ch;
      continue;
    }
    if (ch === "}") {
      if (depth > 0) depth--;
      buf += ch;
      continue;
    }
    if (ch === "," && depth === 0) {
      const trimmed = buf.trim();
      if (trimmed.length > 0) out.push(trimmed);
      buf = "";
      continue;
    }
    buf += ch;
  }
  const tail = buf.trim();
  if (tail.length > 0) out.push(tail);
  return out;
}

/**
 * Build the navigation footer for a `read` response.
 *
 * The pure clamping/range logic lives in aft-bridge. Pi keeps the
 * host-specific parameter hint (`offset/limit`) here so existing agent-facing
 * output stays byte-for-byte identical.
 */
export function formatReadFooter(
  agentSpecifiedRange: boolean,
  data: Record<string, unknown>,
): string {
  return formatSharedReadFooter(agentSpecifiedRange, data, { rangeHint: "offset/limit" });
}
