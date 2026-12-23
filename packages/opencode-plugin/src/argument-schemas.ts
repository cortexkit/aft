import type { ToolDefinition } from "@opencode-ai/plugin";

/** Makes the descriptions of a tool's arguments reach OpenCode's model request. */
export function withArgumentDescriptions<T extends Pick<ToolDefinition, "args">>(
  definition: T,
): T {
  return definition;
}
