/**
 * Pi's `tool_call` and `tool_result` hooks for nested calls and background
 * notices.
 */

import { appendToolResultBgCompletions, setActiveSessionId } from "./bg-notifications.js";
import { forgetToolCall, recordToolCall } from "./nested-calls.js";
import { resolveSessionId } from "./tools/_shared.js";
import type { PluginContext } from "./types.js";

type ContentBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; mimeType: string };

export interface ToolCallEventLike {
  toolCallId?: unknown;
  parentToolCallId?: unknown;
}

export interface ToolResultEventLike extends ToolCallEventLike {
  content: ContentBlock[];
  details: unknown;
  isError: boolean;
  /** Present on Pi versions with code mode when the tool declared `outputSchema`. */
  structuredContent?: unknown;
}

type SessionContext = Parameters<typeof resolveSessionId>[0] & { cwd: string };

/** Record calls another tool made, so a tool's `execute` can tell them apart. */
export function handleToolCall(event: ToolCallEventLike | undefined): undefined {
  recordToolCall(event);
  return undefined;
}

function isNestedResult(event: ToolCallEventLike): boolean {
  return typeof event.parentToolCallId === "string" && event.parentToolCallId.length > 0;
}

/**
 * Append pending background-task notices to a model-issued tool result.
 *
 * A nested call's result goes to the script that made it, not to the model,
 * so notices wait for the next top-level result. Replacing a nested result's
 * content would also drop its `structuredContent`; a top-level result keeps
 * it by returning it with the new content.
 */
export async function handleToolResult(
  ctx: PluginContext,
  event: ToolResultEventLike,
  extCtx: SessionContext,
): Promise<
  | {
      content: ContentBlock[];
      details: unknown;
      isError: boolean;
      structuredContent?: unknown;
    }
  | undefined
> {
  forgetToolCall(event.toolCallId);
  const sessionID = resolveSessionId(extCtx);
  setActiveSessionId(sessionID);
  if (isNestedResult(event)) return undefined;
  const bgContent = await appendToolResultBgCompletions(
    { ctx, directory: extCtx.cwd, sessionID },
    event.content,
  );
  // Start from the bg-completion-augmented content if present, else original.
  const content = bgContent ?? event.content;
  // Nothing to add → leave the tool result untouched.
  if (content === event.content) return undefined;
  return {
    content,
    details: event.details,
    isError: event.isError,
    ...(event.structuredContent !== undefined
      ? { structuredContent: event.structuredContent }
      : {}),
  };
}
