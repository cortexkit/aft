import type { ToolDefinition } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";
import type { PluginContext } from "../types.js";
import {
  callToolCall,
  expandTilde,
  isEmptyParam,
  resolvePathFromProjectRoot,
  resolveProjectRoot,
} from "./_shared.js";
import { assertExternalDirectoryPermission, permissionDeniedResponse } from "./permissions.js";

const z = tool.schema;

/**
 * Tool definition for the git conflict discovery and parsing tool.
 */
export function conflictTools(ctx: PluginContext): Record<string, ToolDefinition> {
  return {
    aft_conflicts: {
      description:
        "Show all git merge conflicts across the repository — returns line-numbered conflict regions with context for every conflicted file in a single call. Conflicts are discovered from the git repository's top level. By default it inspects the session's project repository; pass `path` to inspect a different repository or git worktree (e.g. where a rebase/merge is running).",
      args: {
        path: z
          .string()
          .describe(
            "Use an absolute path or one relative to this session's project folder (the default). A repository or worktree root shows all its conflicts, while a file or folder narrows the results to that path; if the project folder is inside the selected repository or worktree, results stay within it.",
          )
          .optional(),
      },
      execute: async (args, context): Promise<string> => {
        const rawArgs: Record<string, unknown> = {};
        if (!isEmptyParam(args?.path)) {
          // `path` points at a repo/worktree to inspect — gate it through the
          // external-directory permission like the other path-taking tools, so
          // inspecting a repo outside the project root still prompts. Resolve
          // tilde/relative the same way Rust will before the check.
          const expanded = expandTilde(String(args.path));
          const projectRoot = await resolveProjectRoot(ctx, context);
          const resolved = resolvePathFromProjectRoot(projectRoot, expanded);
          const denied = await assertExternalDirectoryPermission(ctx, context, resolved, {
            operation: "read",
            kind: "directory",
          });
          if (denied) return permissionDeniedResponse(denied, context);
          // Send the SAME resolved path the permission check approved (closes the
          // check-vs-use gap and gives Rust an absolute path it won't re-resolve
          // against a possibly-different cwd).
          rawArgs.path = resolved;
        }
        const response = await callToolCall(ctx, context, "conflicts", rawArgs);
        if (response.success === false) {
          throw new Error((response.message as string) || "git_conflicts failed");
        }
        return response.text;
      },
    },
  };
}
