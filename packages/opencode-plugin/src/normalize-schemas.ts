import {
  ESCAPE_SANDBOX_NO_CARD,
  ESCAPE_SANDBOX_UNAVAILABLE,
  prepareCanonicalEditArguments,
  prepareCanonicalPathArguments,
} from "@cortexkit/aft-bridge";
import type { ToolDefinition } from "@opencode-ai/plugin";
import { withArgumentDescriptions } from "./argument-schemas.js";

function bareToolName(toolName: string): string {
  return toolName.startsWith("aft_") ? toolName.slice(4) : toolName;
}

export interface OpenCodeArgumentPreparation {
  hashlineEffective?: boolean;
  sandboxEscapeAvailable?: boolean;
  sandboxEscapeNoCard?: boolean;
}

export function requestsSandboxEscape(toolName: string, args: unknown): boolean {
  return (
    bareToolName(toolName) === "bash" &&
    (args as Record<string, unknown> | null | undefined)?.escape_sandbox !== undefined
  );
}

/** Prepare raw OpenCode arguments against the schema arm registered for this session. */
export function prepareOpenCodeArguments(
  toolName: string,
  rawArguments: unknown,
  preparation: OpenCodeArgumentPreparation = {},
): Record<string, unknown> {
  const bare = bareToolName(toolName);
  if (requestsSandboxEscape(toolName, rawArguments)) {
    if (preparation.sandboxEscapeNoCard) throw new Error(ESCAPE_SANDBOX_NO_CARD);
    if (preparation.sandboxEscapeAvailable === false) throw new Error(ESCAPE_SANDBOX_UNAVAILABLE);
  }
  if (bare === "edit" && preparation.hashlineEffective === true) {
    return rawArguments as Record<string, unknown>;
  }
  if (bare === "edit") {
    return prepareCanonicalEditArguments(toolName, rawArguments);
  }

  // Keep the canonical object intact after compatibility normalization. The host
  // schema and execute handler must observe the same published vocabulary; the
  // bridge payload conversion belongs to each command adapter below that boundary.
  return prepareCanonicalPathArguments(toolName, rawArguments);
}

const DISPLAY_FILE_PATH_TOOLS = new Set(["read", "write", "edit"]);
const PREPARED_EXECUTORS = new WeakSet<ToolDefinition["execute"]>();

/**
 * OpenCode's metadata callback closes over the host argument object, while the
 * plugin's compatibility normalizer intentionally returns a fresh object.
 * Mirror the canonical path onto that host object after normalization so a
 * later metadata update persists the alias that OpenCode's file UIs expect.
 */
function preserveDisplayFilePathAlias(
  toolName: string,
  rawArguments: unknown,
  prepared: Record<string, unknown>,
): void {
  if (!DISPLAY_FILE_PATH_TOOLS.has(toolName)) return;
  if (!rawArguments || typeof rawArguments !== "object" || Array.isArray(rawArguments)) return;

  const raw = rawArguments as Record<string, unknown>;
  if (typeof prepared.path === "string" && !Object.hasOwn(raw, "filePath")) {
    raw.filePath = prepared.path;
  }
}

function prepareToolMap(
  tools: Record<string, ToolDefinition>,
  preparation: OpenCodeArgumentPreparation = {},
): Record<string, ToolDefinition> {
  for (const [toolName, def] of Object.entries(tools)) {
    if (PREPARED_EXECUTORS.has(def.execute)) continue;

    const execute = def.execute;
    const preparedExecute = (async (args, context) => {
      const prepared = prepareOpenCodeArguments(toolName, args, preparation);
      preserveDisplayFilePathAlias(toolName, args, prepared);
      return execute(prepared, context);
    }) as ToolDefinition["execute"];
    PREPARED_EXECUTORS.add(preparedExecute);
    def.execute = preparedExecute;
  }
  return tools;
}

/** Normalize tool definitions and attach raw-argument preparation. */
export function normalizeToolMap(
  tools: Record<string, ToolDefinition>,
  preparation: OpenCodeArgumentPreparation = {},
): Record<string, ToolDefinition> {
  for (const def of Object.values(tools)) withArgumentDescriptions(def);
  return prepareToolMap(tools, preparation);
}

/** Attach argument preparation without changing emitted schema metadata. */
export { prepareToolMap };
