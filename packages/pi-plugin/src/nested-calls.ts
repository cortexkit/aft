/**
 * Calls another tool made through Pi's `ctx.executeTool()`, such as the tool
 * calls of a code-mode script. Pi marks them with `parentToolCallId` on the
 * `tool_call` event; a tool's `execute` only receives the call id, so the
 * `tool_call` handler records nested ids here for `execute` to look up.
 */

const nestedToolCallIds = new Set<string>();

interface ToolCallEventLike {
  toolCallId?: unknown;
  parentToolCallId?: unknown;
}

/** Record a call another tool made. Model-issued calls are not recorded. */
export function recordToolCall(event: ToolCallEventLike | undefined): void {
  if (
    typeof event?.toolCallId === "string" &&
    typeof event.parentToolCallId === "string" &&
    event.parentToolCallId.length > 0
  ) {
    nestedToolCallIds.add(event.toolCallId);
  }
}

/** Whether another tool, not the model, issued this call. */
export function isNestedToolCall(toolCallId: string | undefined): boolean {
  return toolCallId !== undefined && nestedToolCallIds.has(toolCallId);
}

/** Drop a finished call's record. */
export function forgetToolCall(toolCallId: unknown): void {
  if (typeof toolCallId === "string") nestedToolCallIds.delete(toolCallId);
}

/** Test-only: clear every record. */
export function __resetNestedToolCallsForTests(): void {
  nestedToolCallIds.clear();
}
