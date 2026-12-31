import * as fs from "node:fs";
import * as path from "node:path";
import {
  type DescriptionParts,
  GREP_DOCUMENTS_DESCRIPTION,
  needsTools,
  reachesNetworkShare,
  renderDescription,
  splitSearchPaths,
  toolName,
} from "@cortexkit/aft-bridge";
import { type ToolDefinition, type ToolResult, tool } from "@opencode-ai/plugin";
import { z } from "zod";
import { toolEnabled } from "../config.js";
import type { PluginContext } from "../types.js";
import {
  callToolCall,
  expandTilde,
  optionalInt,
  resolvePathFromProjectRoot,
  resolveProjectRoot,
} from "./_shared.js";
import {
  askGlobPermission,
  askGrepPermission,
  assertExternalDirectoryPermission,
  permissionDeniedResponse,
} from "./permissions.js";

type ToolArg = ToolDefinition["args"][string];
type SearchPathKind = "file" | "directory";
type SearchPathTarget = { target: string; kind: SearchPathKind };
type SearchPathArgSplit = { all: string[]; paths: string[]; missing: string[] };

function arg(schema: unknown): ToolArg {
  return schema as ToolArg;
}

function absoluteSearchPath(projectRoot: string, target: string): string {
  return resolvePathFromProjectRoot(projectRoot, expandTilde(target));
}

function searchPathExists(projectRoot: string, target: string): boolean {
  const absolute = absoluteSearchPath(projectRoot, target);
  // The engine asks for a network folder before anything looks at it.
  return reachesNetworkShare(absolute, projectRoot) || fs.existsSync(absolute);
}

function splitSearchPathArg(projectRoot: string, raw: string): SearchPathArgSplit {
  if (searchPathExists(projectRoot, raw) || !/\s/.test(raw)) {
    return { all: [raw], paths: [raw], missing: [] };
  }

  const fragments = raw.trim().split(/\s+/).filter(Boolean);
  if (fragments.length < 2) {
    return { all: [raw], paths: [raw], missing: [] };
  }

  const existing: string[] = [];
  const missing: string[] = [];
  for (const fragment of fragments) {
    if (searchPathExists(projectRoot, fragment)) {
      existing.push(fragment);
    } else {
      missing.push(fragment);
    }
  }

  if (existing.length === 0) {
    return { all: [raw], paths: [raw], missing: [] };
  }

  return { all: fragments, paths: existing, missing };
}

function bridgeSearchPathArg(projectRoot: string, split: SearchPathArgSplit): string {
  return split.paths.map((target) => absoluteSearchPath(projectRoot, target)).join(" ");
}

function formatSkippedSearchPaths(missing: string[]): string | undefined {
  if (missing.length === 0) return undefined;
  const noun = missing.length === 1 ? "path" : "paths";
  return `Skipped ${missing.length} ${noun} not found: ${missing.join(", ")}`;
}

function appendSkippedSearchPaths(text: string, missing: string[]): string {
  const note = formatSkippedSearchPaths(missing);
  if (!note) return text;
  return text.length > 0 ? `${text}\n\n${note}` : note;
}

function searchPathKind(
  projectRoot: string,
  target: string,
  defaultKind: SearchPathKind,
): SearchPathKind {
  const absolute = absoluteSearchPath(projectRoot, target);
  if (reachesNetworkShare(absolute, projectRoot)) return defaultKind;
  try {
    const stat = fs.lstatSync(absolute);
    if (defaultKind === "file") {
      return stat.isDirectory() ? "directory" : "file";
    }
    return stat.isFile() ? "file" : "directory";
  } catch {
    return defaultKind;
  }
}

function searchPathTargets(
  projectRoot: string,
  paths: string[],
  defaultKind: SearchPathKind,
): SearchPathTarget[] {
  return paths.map((target) => {
    const absoluteTarget = absoluteSearchPath(projectRoot, target);
    return {
      target: absoluteTarget,
      kind: searchPathKind(projectRoot, target, defaultKind),
    };
  });
}

/**
 * Brace-aware comma split. Allows users to type either of:
 *
 *   - "*.ts,*.tsx"            (multiple OpenCode-style includes)
 *   - "**\/*.{vue,ts,tsx}"    (a single glob with a brace alternation)
 *   - "*.ts,**\/*.{vue,tsx}"  (mix of both)
 *
 * Without brace awareness the naive `String#split(",")` chops the brace
 * group apart and the resulting `**\/*.{vue` glob fails parsing in
 * ripgrep / globset with `unclosed alternate group; missing '}'`.
 */
export function splitIncludeArg(raw: string): string[] {
  const out: string[] = [];
  let depth = 0;
  let buf = "";
  for (const ch of raw) {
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

export const GREP_DESCRIPTION_PARTS: DescriptionParts = [
  "Search file contents using regular expressions. Returns matching lines with file paths and line numbers",
  needsTools("read", [" (no surrounding context lines — use `", toolName("read"), "` for that)"]),
  ". Always case-sensitive. Lockfiles, generated and minified files, logs and command output, and JSON data files are counted, not printed, unless `path` or `include` names them; the reply lists them with the value to pass. Long lines are shown as a window around the match. A large result starts with matching lines per file and a 40-line first page; pass `offset` to page. When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.",
  GREP_DOCUMENTS_DESCRIPTION,
];

export function searchTools(ctx: PluginContext): Record<string, ToolDefinition> {
  const grepTool: ToolDefinition = {
    description: renderDescription(GREP_DESCRIPTION_PARTS, (name) =>
      toolEnabled(ctx.config, name) ? name : undefined,
    ),
    args: {
      pattern: arg(z.string().describe("Regular expression pattern to search for")),
      include: arg(
        tool.schema
          .string()
          .optional()
          .describe(
            "Comma-separated file globs to include (e.g. '*.ts', '*.{ts,tsx}'). A `!` entry excludes matching paths (`**/*.ts,!**/vendor/**`).",
          ),
      ),
      path: arg(
        z
          .string()
          .optional()
          .describe("Directory to search (absolute or relative to project root)"),
      ),
      offset: arg(
        optionalInt(0, 100000).describe(
          "Rows of shown results to skip; follow the next offset the reply names. In Code Mode, pass `next_offset` as `offset` until it is null. `complete` and `truncated` describe the search, not whether another page exists.",
        ),
      ),
    },
    execute: async (args, context): Promise<ToolResult> => {
      const projectRoot = await resolveProjectRoot(ctx, context);
      const pattern = String(args.pattern);
      const includeArg = args.include ? String(args.include) : undefined;
      const pathArg = args.path ? String(args.path) : undefined;
      const searchPaths = pathArg
        ? splitSearchPaths(pathArg, {
            resolve: (target) => absoluteSearchPath(projectRoot, target),
            exists: (target) => searchPathExists(projectRoot, target),
          })
        : undefined;
      const bridgePaths = searchPaths?.map((target) => target.path);

      // Match OpenCode native ordering: grep permission first (on the raw
      // pattern + path the agent typed), then external_directory check on
      // the resolved search target if it points outside the project.
      const grepDenied = await askGrepPermission(context, pattern, {
        path: bridgePaths?.join(" "),
        include: includeArg,
      });
      if (grepDenied) return permissionDeniedResponse(grepDenied, context);

      if (searchPaths) {
        const folders = searchPaths.map((target) => target.folder);
        for (const target of searchPathTargets(projectRoot, folders, "file")) {
          const externalDenied = await assertExternalDirectoryPermission(
            ctx,
            context,
            target.target,
            {
              kind: target.kind,
              serverValidatedRead: true,
            },
          );
          if (externalDenied) return permissionDeniedResponse(externalDenied, context);
        }
      }

      const rawArgs: Record<string, unknown> = { pattern };
      if (includeArg !== undefined) rawArgs.include = includeArg;
      if (bridgePaths !== undefined) rawArgs.path = bridgePaths;
      if (args.offset !== undefined && args.offset !== null) rawArgs.offset = args.offset;
      const response = await callToolCall(ctx, context, "grep", rawArgs);

      if (response.success === false) {
        throw new Error((response.message as string) || "grep failed");
      }

      const matches = Array.isArray(response.matches) ? response.matches : [];
      return {
        output: typeof response.text === "string" ? response.text : "",
        metadata: {
          matches: matches.length,
          ...(typeof response.total_matches === "number"
            ? { total_matches: response.total_matches }
            : {}),
          ...(typeof response.rendered_matches === "number"
            ? { rendered_matches: response.rendered_matches }
            : {}),
          ...(typeof response.complete === "boolean" ? { complete: response.complete } : {}),
          ...(typeof response.truncated === "boolean" ? { truncated: response.truncated } : {}),
        },
      };
    },
  };

  const globTool: ToolDefinition = {
    description:
      "Find files matching comma-separated glob patterns. A `!` entry excludes matching paths (`**/*.ts,!**/vendor/**`). Returns matching file paths sorted by modification time. When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.",
    args: {
      pattern: arg(
        z.string().describe("Glob pattern to match (e.g. '**/*.ts', 'src/**/*.test.*')"),
      ),
      path: arg(
        z
          .string()
          .optional()
          .describe("Directory to search (absolute or relative to project root)"),
      ),
    },
    execute: async (args, context): Promise<ToolResult> => {
      const projectRoot = await resolveProjectRoot(ctx, context);
      // Handle absolute paths embedded in the pattern (e.g. "/abs/path/src/**/*.ts")
      // Split into path (directory prefix) and pattern (glob suffix)
      let globPattern = expandTilde(String(args.pattern));
      let globPath = args.path ? String(args.path) : undefined;

      if (!globPath && (path.isAbsolute(globPattern) || path.win32.isAbsolute(globPattern))) {
        // Windows separators normalize to slashes; POSIX backslashes may be literal names or glob escapes.
        if (
          process.platform === "win32" ||
          /^[A-Za-z]:[\\/]/.test(globPattern) ||
          globPattern.startsWith("\\\\")
        ) {
          globPattern = globPattern.replaceAll("\\", "/");
        }
        // Find the last directory component before any glob metacharacters.
        // Exact absolute paths need the same split because the bridge matches
        // glob patterns relative to the search path.
        const metaIdx = globPattern.search(/[*?{}[\]]/);
        const lastSlash = globPattern.lastIndexOf("/", metaIdx < 0 ? globPattern.length : metaIdx);
        if (lastSlash >= 0) {
          const prefix = globPattern.slice(0, lastSlash);
          globPath = /^[A-Za-z]:$/.test(prefix) ? `${prefix}/` : prefix || "/";
          globPattern = globPattern.slice(lastSlash + 1);
        }
        if (metaIdx === -1) {
          // Keep an exact file as the scope: its parent may contain artifacts
          // owned by other sessions and cannot inherit the file's permission.
          globPath =
            searchPathKind(projectRoot, expandTilde(String(args.pattern)), "directory") === "file"
              ? expandTilde(String(args.pattern))
              : globPath;
        }
      }

      const pathSplit = globPath ? splitSearchPathArg(projectRoot, globPath) : undefined;
      const bridgePath = pathSplit ? bridgeSearchPathArg(projectRoot, pathSplit) : undefined;

      // Match OpenCode native ordering: glob permission first, then
      // external_directory check on the resolved search root if it's
      // outside the project.
      const globDenied = await askGlobPermission(context, globPattern, { path: bridgePath });
      if (globDenied) return permissionDeniedResponse(globDenied, context);

      if (pathSplit) {
        for (const target of searchPathTargets(projectRoot, pathSplit.paths, "directory")) {
          const externalDenied = await assertExternalDirectoryPermission(
            ctx,
            context,
            target.target,
            {
              kind: target.kind,
              serverValidatedRead: true,
            },
          );
          if (externalDenied) return permissionDeniedResponse(externalDenied, context);
        }
      }

      const rawArgs: Record<string, unknown> = { pattern: globPattern };
      if (bridgePath !== undefined) rawArgs.path = bridgePath;
      const response = await callToolCall(ctx, context, "glob", rawArgs);

      if (response.success === false) {
        throw new Error((response.message as string) || "glob failed");
      }

      if (pathSplit && pathSplit.missing.length > 0) {
        response.complete = false;
      }

      const files = Array.isArray(response.files) ? response.files : [];
      return {
        output: appendSkippedSearchPaths(
          typeof response.text === "string" ? response.text : "",
          pathSplit?.missing ?? [],
        ),
        metadata: {
          count: files.length,
          ...(typeof response.total === "number" ? { total: response.total } : {}),
          ...(typeof response.complete === "boolean" ? { complete: response.complete } : {}),
          ...(typeof response.truncated === "boolean" ? { truncated: response.truncated } : {}),
        },
      };
    },
  };

  return {
    grep: grepTool,
    glob: globTool,
  };
}
