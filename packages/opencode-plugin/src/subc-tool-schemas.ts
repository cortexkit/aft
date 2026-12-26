/**
 * Subc manifest tool schemas: bare manifest names → JSON Schema from agent tools.
 * Shared by scripts/build-tool-schemas.ts and subc-tool-schemas-fresh.test.ts.
 */

import {
  BASH_RETURN_PATHS_DESCRIPTION,
  BASH_RUNON_DESCRIPTION,
  BASH_WRITE_DESCRIPTION_PARTS,
  type BridgePool,
  bashDescriptionName,
  bashDescriptionParts,
  bashWatchDescriptionParts,
  type DescriptionParts,
  INSPECT_DESCRIPTION_PARTS,
  renderDescription,
  type WatchCallerRole,
} from "@cortexkit/aft-bridge";
import type { ToolDefinition } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";
import { resolveBashConfig } from "./config.js";
import { AST_REPLACE_DESCRIPTION_PARTS, astTools } from "./tools/ast.js";
import {
  BASH_KILL_DESCRIPTION_PARTS,
  BASH_LOCAL_SECRET_DESCRIPTION,
  BASH_STATUS_DESCRIPTION_PARTS,
  createBashKillTool,
  createBashStatusTool,
  createBashTool,
} from "./tools/bash.js";
import { createBashWatchTool, WATCH_PATTERN_MODES_SENTENCE } from "./tools/bash_watch.js";
import { createBashWriteTool } from "./tools/bash_write.js";
import { conflictTools } from "./tools/conflicts.js";
import {
  createReadTool,
  deleteDescriptionParts,
  editDescriptionParts,
  hoistedTools,
  patchDescriptionParts,
  writeDescriptionParts,
} from "./tools/hoisted.js";
import { inspectTools } from "./tools/inspect.js";
import { callgraphDescriptionParts, navigationTools } from "./tools/navigation.js";
import { openCodeOutlineParts, readingTools } from "./tools/reading.js";
import { safetyTools } from "./tools/safety.js";
import { GREP_DESCRIPTION_PARTS, searchTools } from "./tools/search.js";
import { semanticTools } from "./tools/semantic.js";
import type { PluginContext } from "./types.js";

const z = tool.schema;

/**
 * Base catalog wording for `bash_status`. Unlike the worker preset, the base
 * catalog does not assume a `bash_watch` tool will be offered.
 */
const BASH_STATUS_CATALOG_DESCRIPTION =
  "Snapshot of a background or PTY bash task's current state and output; a remote job ID works too. Returns immediately and never waits; the task keeps running, and a completion reminder arrives when it exits.";

const BARE_TOOL_ORDER = [
  "bash",
  "powershell",
  "read",
  "write",
  "edit",
  "patch",
  "grep",
  "glob",
  "search",
  "outline",
  "zoom",
  "inspect",
  "callgraph",
  "conflicts",
  "ast_search",
  "ast_replace",
  "delete",
  "move",
  "safety",
  "bash_status",
  "bash_kill",
  "bash_write",
] as const;

export type SubcBareToolName = (typeof BARE_TOOL_ORDER)[number];

/**
 * Context used to render the subc tool manifest.
 *
 * This manifest is generated once and compiled into the binary, so unlike the
 * per-directory plugin surface it is ONE contract for every project a subc
 * consumer may bind. Config-gated arguments therefore have to be declared here
 * whenever the runtime honours them in any project, or a consumer working in a
 * project that does enable the feature could never see it. `sandbox.profile.head` is
 * exactly that case: it is project-settable one-way hardening, and the subc
 * bash path reads a passed `sandbox` argument regardless of this manifest.
 * Remote execution is different: the default artifacts omit it, and a
 * separately generated bash override is selected only for an enabled session.
 * Revision reads (`ref` on read/outline/zoom) work the same way: the default
 * artifacts omit `ref`, and `subc_tool_revision_schemas.json` holds the three
 * schemas a session with `revision_reads` on is served instead.
 */
export function makeSubcSchemaStubCtx(revisionReads = false, localSecrets = false): PluginContext {
  return {
    pool: {
      getBridge: () =>
        ({
          send: async () => ({ success: true }),
        }) as unknown as ReturnType<BridgePool["getBridge"]>,
    } as unknown as BridgePool,
    client: { lsp: {}, find: {} } as PluginContext["client"],
    config: {
      disabled_tools: [],
      sandbox: { profile: { head: "strict" } },
      ...(revisionReads ? { revision_reads: true } : {}),
      ...(localSecrets ? { secrets: { local: { enabled: true } } } : {}),
    } as PluginContext["config"],
    storageDir: "/tmp/aft-subc-schema",
  };
}

/**
 * JSON Schema extension key marking a property that AFT's own plugins set and
 * a model never should. This marker is the single record of which properties
 * are consumer-only: the Rust manifest (`crates/aft/src/subc/manifest.rs`)
 * strips every marked property before it serves the catalog to subc
 * consumers, and the runtime still honours the value when a plugin sends it.
 */
export const CONSUMER_ONLY_MARKER = "x-aft-consumer-only";

function consumerOnly(property: Record<string, unknown>): Record<string, unknown> {
  return { ...property, [CONSUMER_ONLY_MARKER]: true };
}

function canonicalFileDescription(def: ToolDefinition): ToolDefinition {
  // Only OpenCode V1 records file headers under filePath. The catalog serves
  // canonical path arguments, so its examples must use the same spelling.
  return { ...def, description: def.description.replaceAll("filePath", "path") };
}

/**
 * The catalog schema of read, write or edit: the OpenCode tool's arguments with
 * `filePath` renamed to the canonical `path`, in the same position. The
 * OpenCode tools advertise `filePath` only because OpenCode's UI renders file
 * headers from it; module catalog consumers have no such constraint, and the
 * module still accepts `filePath` from callers that learned the old schema.
 */
function canonicalFileSchema(def: ToolDefinition): Record<string, unknown> {
  const schema = argsToJsonSchema(canonicalFileDescription(def));
  const properties = schema.properties as Record<string, unknown>;
  if (!Object.hasOwn(properties, "filePath") || Object.hasOwn(properties, "path")) {
    throw new Error("a canonical file tool must advertise filePath and not path");
  }
  schema.properties = Object.fromEntries(
    Object.entries(properties).map(([name, value]) => [name === "filePath" ? "path" : name, value]),
  );
  if (Array.isArray(schema.required)) {
    schema.required = schema.required.map((name) => (name === "filePath" ? "path" : name));
  }
  return schema;
}

function argsToJsonSchema(def: ToolDefinition): Record<string, unknown> {
  const wrapped = z.object(def.args);
  const jsonSchema = z.toJSONSchema(wrapped, { io: "input" }) as Record<string, unknown>;
  if (typeof def.description === "string" && def.description.length > 0) {
    return { ...jsonSchema, description: def.description };
  }
  return jsonSchema;
}

function catalogBashParts(
  ctx: PluginContext,
  remoteRuns: boolean,
  role: WatchCallerRole,
): DescriptionParts {
  const { compress, background } = resolveBashConfig(ctx.config);
  return bashDescriptionParts(
    { compress, background, role, remoteRuns, catalogAwaitedWork: role === "worker" },
    ctx.config.secrets?.local?.enabled ? BASH_LOCAL_SECRET_DESCRIPTION : undefined,
  );
}

const flatNames = (name: string) =>
  ["search", "outline", "zoom", "inspect", "callgraph", "safety"].includes(name)
    ? `aft_${name}`
    : name;

function describe(
  schema: Record<string, unknown>,
  parts: DescriptionParts = [String(schema.description)],
  nameOf = flatNames,
): Record<string, unknown> {
  return { ...schema, description: renderDescription(parts, nameOf), description_parts: parts };
}

/**
 * Build the bare-name → JSON Schema map for subc build_manifest.
 */
export function buildSubcToolSchemas(
  remoteRuns = false,
  revisionReads = false,
  localSecrets = false,
): Record<SubcBareToolName, Record<string, unknown>> {
  const ctx = makeSubcSchemaStubCtx(revisionReads, localSecrets);
  // The runner catalog is shared across hosts. Only tool schemas registered
  // for an OpenCode session follow that session's platform.
  const bash = createBashTool(ctx, undefined, "runner");
  const read = createReadTool(ctx);
  const hoisted = hoistedTools(ctx);
  const {
    write,
    edit,
    apply_patch: applyPatch,
    aft_delete: deleteTool,
    aft_move: moveTool,
  } = hoisted;
  if (!write || !edit || !applyPatch || !deleteTool || !moveTool) {
    throw new Error("hoistedTools must expose write, edit, apply_patch, aft_delete, and aft_move");
  }
  const grepTools = searchTools(ctx);
  const grepTool = grepTools.grep;
  const globTool = grepTools.glob;
  if (!grepTool || !globTool) {
    throw new Error("searchTools must expose grep and glob");
  }
  const search = semanticTools(ctx).aft_search;
  const reading = readingTools(ctx);
  const outline = reading.aft_outline;
  const zoom = reading.aft_zoom;
  const inspect = inspectTools(ctx).aft_inspect;
  const callgraph = navigationTools(ctx).aft_callgraph;
  const conflicts = conflictTools(ctx).aft_conflicts;
  const ast = astTools(ctx);
  const astSearch = ast.ast_grep_search ?? ast.aft_ast_search;
  const astReplace = ast.ast_grep_replace ?? ast.aft_ast_replace;
  const safety = safetyTools(ctx).aft_safety;
  if (
    !search ||
    !outline ||
    !zoom ||
    !inspect ||
    !callgraph ||
    !conflicts ||
    !astSearch ||
    !astReplace ||
    !safety
  ) {
    throw new Error("all subc manifest tools must expose an agent tool schema");
  }

  const bashSchema = describe(
    argsToJsonSchema(bash),
    catalogBashParts(ctx, remoteRuns, "primary"),
    bashDescriptionName,
  );
  const bashProperties = (bashSchema.properties ??= {}) as Record<string, unknown>;
  bashProperties.foreground_orchestrate = consumerOnly({
    type: "boolean",
    description: "Consumer-set flag enabling server-side foreground orchestration.",
  });
  bashProperties.block_to_completion = consumerOnly({
    type: "boolean",
    description:
      "Consumer-set flag forcing foreground bash to wait until terminal instead of promoting.",
  });
  bashProperties.shell = consumerOnly({
    type: "string",
    enum: ["powershell"],
    description: "Consumer-set shell selector for Pi's PowerShell tool.",
  });
  // The powershell entry is always generated; whether it is advertised is
  // decided per host when the Rust manifest is served (only where pwsh runs).
  // It never carries `runon`: the remote runner runs bash, not PowerShell.
  const powershellProperties: Record<string, unknown> = { ...bashProperties };
  delete powershellProperties.escape_sandbox;
  delete powershellProperties.sudo;
  const powershellSchema = {
    ...bashSchema,
    properties: {
      ...powershellProperties,
      description: {
        ...(powershellProperties.description as Record<string, unknown>),
        description:
          "Short 5-10 word human-readable summary shown in OpenCode UI metadata instead of raw shell syntax.",
      },
    },
    required: (bashSchema.required as string[]).filter((name) => name !== "description"),
    description:
      "Execute PowerShell commands through AFT's bash task family with UTF-8 output and conservative per-command approval.",
  };
  if (remoteRuns) {
    bashProperties.runon = {
      type: "string",
      description: BASH_RUNON_DESCRIPTION,
    };
    bashProperties.return_paths = {
      type: "array",
      items: { type: "string" },
      maxItems: 64,
      description: BASH_RETURN_PATHS_DESCRIPTION,
    };
  }

  return {
    bash: bashSchema,
    powershell: describe(powershellSchema),
    read: describe(canonicalFileSchema(read)),
    write: describe(canonicalFileSchema(write), writeDescriptionParts(ctx)),
    edit: describe(canonicalFileSchema(edit), editDescriptionParts(ctx)),
    patch: describe(argsToJsonSchema(applyPatch), patchDescriptionParts(ctx)),
    grep: describe(argsToJsonSchema(grepTool), GREP_DESCRIPTION_PARTS),
    glob: describe(argsToJsonSchema(globTool)),
    search: describe(argsToJsonSchema(search)),
    outline: describe(argsToJsonSchema(outline), openCodeOutlineParts(ctx, true)),
    zoom: describe(argsToJsonSchema(zoom)),
    inspect: describe(argsToJsonSchema(inspect), INSPECT_DESCRIPTION_PARTS),
    callgraph: describe(argsToJsonSchema(callgraph), callgraphDescriptionParts(true)),
    conflicts: describe(argsToJsonSchema(conflicts)),
    ast_search: describe(argsToJsonSchema(astSearch)),
    ast_replace: describe(argsToJsonSchema(astReplace), AST_REPLACE_DESCRIPTION_PARTS),
    delete: describe(argsToJsonSchema(deleteTool), deleteDescriptionParts(ctx)),
    move: describe(argsToJsonSchema(moveTool)),
    safety: describe(argsToJsonSchema(safety)),
    // Companions for the task ids `bash` hands back: its reply text tells the
    // model to call them, so a consumer that builds its surface from the catalog
    // must be offered them. Arguments match the OpenCode tools exactly.
    bash_status: describe({
      ...argsToJsonSchema(createBashStatusTool(ctx)),
      description: BASH_STATUS_CATALOG_DESCRIPTION,
    }),
    bash_kill: describe(argsToJsonSchema(createBashKillTool(ctx)), BASH_KILL_DESCRIPTION_PARTS),
    bash_write: describe(argsToJsonSchema(createBashWriteTool(ctx)), BASH_WRITE_DESCRIPTION_PARTS),
  };
}

/**
 * Deterministic JSON bytes: top-level keys sorted, 2-space indent, trailing newline.
 */
export function serializeSubcToolSchemas(schemas: Record<string, Record<string, unknown>>): string {
  const sorted: Record<string, Record<string, unknown>> = {};
  for (const key of BARE_TOOL_ORDER) {
    if (schemas[key] !== undefined) {
      sorted[key] = schemas[key];
    }
  }
  for (const key of Object.keys(schemas).sort()) {
    if (sorted[key] === undefined) {
      sorted[key] = schemas[key];
    }
  }
  return `${JSON.stringify(sorted, null, 2)}\n`;
}

export function buildSubcToolSchemasJson(): string {
  return serializeSubcToolSchemas(buildSubcToolSchemas());
}

export const SUBC_BARE_TOOL_NAMES: readonly SubcBareToolName[] = BARE_TOOL_ORDER;

/**
 * Tool schemas the module catalog's `worker` preset serves in place of the
 * base ones, plus the tools only that preset serves. The `reader` preset only
 * narrows the tool list, so it needs no entries here, and the `head` preset is
 * the base artifact unchanged except for a runner head (a head whose catalog
 * request names its model), which is also served `head.bash_watch`.
 *
 * The runner's `bash_watch` uses the OpenCode arguments without asynchronous
 * watch support. Remote-run advice appears only when remote runs are enabled. `bash` tells
 * workers how to wait when commands move to the background, and `bash_status`
 * points at `bash_watch`, which uses its worker description.
 */
export function buildSubcToolPresets(
  remoteRuns = false,
  localSecrets = false,
): Record<string, Record<string, Record<string, unknown>>> {
  const ctx = makeSubcSchemaStubCtx(false, localSecrets);
  const base = buildSubcToolSchemas(remoteRuns, false, localSecrets);
  const headWatch = bashWatchDescriptionParts("primary", false);
  const workerWatch = bashWatchDescriptionParts("worker");
  return {
    head: {
      bash_watch: describe(
        headBashWatchSchema(
          argsToJsonSchema(createBashWatchTool(ctx)),
          renderDescription(headWatch, flatNames),
        ),
        headWatch,
      ),
    },
    worker: {
      bash: describe(base.bash, catalogBashParts(ctx, remoteRuns, "worker"), bashDescriptionName),
      powershell: base.powershell,
      bash_status: describe(
        argsToJsonSchema(createBashStatusTool(ctx)),
        BASH_STATUS_DESCRIPTION_PARTS,
      ),
      bash_watch: describe(
        workerBashWatchSchema(
          argsToJsonSchema(createBashWatchTool(ctx)),
          renderDescription(workerWatch, flatNames),
        ),
        workerWatch,
      ),
    },
  };
}

/**
 * The worker preset's `bash_watch`: the OpenCode tool's arguments with the
 * worker description. The module serves this tool itself and always waits
 * synchronously, because a catalog consumer has no channel that would deliver
 * an async watch's notification; the async-only arguments say so.
 */
function workerBashWatchSchema(
  schema: Record<string, unknown>,
  description: string,
): Record<string, unknown> {
  const clone = structuredClone(schema);
  const properties = clone.properties as Record<string, Record<string, unknown>>;
  properties.timeoutMs = {
    ...properties.timeoutMs,
    description:
      "Optional, in milliseconds. Leave it out unless you want the watch to return sooner.",
  };
  properties.background = {
    ...properties.background,
    description:
      "Accepted for compatibility. This watch always waits: a delegated session gets no async notification, so background: true waits up to the worker wait limit like a watch without a timeout.",
  };
  properties.once = {
    ...properties.once,
    description: "Accepted for compatibility; only an async watch reads it.",
  };
  properties.deliver = {
    ...properties.deliver,
    description:
      "Rejected: this watch always waits synchronously; deliver requires background:true with an async notification channel.",
  };
  return { ...clone, description };
}

/**
 * A runner head's `bash_watch`: the OpenCode tool's schema and head wording
 * without its async watches. The module always waits synchronously (see
 * `workerBashWatchSchema`), so the async-only arguments are left out, and so
 * is the `pattern` sentence that contrasts the sync and async modes.
 */
function headBashWatchSchema(
  schema: Record<string, unknown>,
  description: string,
): Record<string, unknown> {
  const clone = structuredClone(schema);
  const properties = clone.properties as Record<string, Record<string, unknown>>;
  for (const asyncOnly of ["background", "deliver", "once"]) {
    if (!Object.hasOwn(properties, asyncOnly)) {
      throw new Error(`bash_watch no longer has the async-only argument ${asyncOnly}`);
    }
    delete properties[asyncOnly];
  }
  properties.timeoutMs = {
    ...properties.timeoutMs,
    description:
      "Optional duration in milliseconds for a synchronous watch. Omit it for the normal short wait. If the watch returns while the task is still running, do remaining independent work or wait for the completion notice.",
  };
  const pattern = properties.pattern;
  if (
    typeof pattern?.description !== "string" ||
    !pattern.description.includes(WATCH_PATTERN_MODES_SENTENCE)
  ) {
    throw new Error("bash_watch's pattern description no longer names its watch modes");
  }
  properties.pattern = {
    ...pattern,
    description: pattern.description.replace(WATCH_PATTERN_MODES_SENTENCE, ""),
  };
  return { ...clone, description };
}

/** Deterministic JSON bytes for the preset artifact, keys sorted at every preset level. */
export function buildSubcToolPresetsJson(): string {
  const presets = buildSubcToolPresets();
  const sorted: Record<string, Record<string, Record<string, unknown>>> = {};
  for (const preset of Object.keys(presets).sort()) {
    const tools: Record<string, Record<string, unknown>> = {};
    for (const name of Object.keys(presets[preset]).sort()) tools[name] = presets[preset][name];
    sorted[preset] = tools;
  }
  return `${JSON.stringify(sorted, null, 2)}\n`;
}

/** Enabled-only bash overrides; default schemas never advertise remote execution. */
export function buildSubcRemoteToolSchemasJson(): string {
  return `${JSON.stringify(
    {
      head: { bash: buildSubcToolSchemas(true).bash },
      worker: { bash: buildSubcToolPresets(true).worker.bash },
    },
    null,
    2,
  )}\n`;
}

/** Enabled-only bash schemas, including the combination with remote runs. */
export function buildSubcLocalSecretToolSchemasJson(): string {
  const variants = (remoteRuns: boolean) => ({
    head: { bash: buildSubcToolSchemas(remoteRuns, false, true).bash },
    worker: { bash: buildSubcToolPresets(remoteRuns, true).worker.bash },
  });
  return `${JSON.stringify({ local: variants(false), remote: variants(true) }, null, 2)}\n`;
}

/** The tools that take `ref` while `revision_reads` is on. */
export const SUBC_REVISION_TOOL_NAMES = ["read", "outline", "zoom"] as const;

/**
 * Enabled-only overrides for revision reads: the read, outline and zoom
 * schemas with `ref`. No preset rewords these tools, so one map serves every
 * preset; default schemas never advertise the argument.
 */
export function buildSubcRevisionToolSchemasJson(): string {
  const schemas = buildSubcToolSchemas(false, true);
  const overrides: Record<string, Record<string, unknown>> = {};
  for (const name of SUBC_REVISION_TOOL_NAMES) overrides[name] = schemas[name];
  return `${JSON.stringify(overrides, null, 2)}\n`;
}
