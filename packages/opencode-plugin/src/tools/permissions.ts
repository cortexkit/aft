import * as fs from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { execFile, reachesNetworkShare, relativePathEscapesRoot } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";

import { hostRuleEffect, v1HostPermissionRules } from "../permissions/bash-policy.js";
import { PermissionStepAbort } from "../permissions/v2.js";
import { sendIgnoredMessage } from "../shared/ignored-message.js";
import type { PluginContext } from "../types.js";
import { callBridge, expandTilde, projectRootFor, type ToolRuntime } from "./_shared.js";

const UNSUPPORTED_ASK_HOST =
  "AFT requires OpenCode 1.15.5 or newer for permission asks; please upgrade OpenCode";

// OpenCode's own wording (MIT, THIRD-PARTY-NOTICES.txt), used to recognize its errors.
const RULE_DENIAL_MESSAGE_PREFIX =
  "The user has specified a rule which prevents you from using this specific tool call. Here are some of the relevant rules ";
const USER_REJECTION_MESSAGE_PREFIX =
  "The user rejected permission to use this specific tool call.";
const USER_FEEDBACK_MESSAGE_PREFIX = `${USER_REJECTION_MESSAGE_PREFIX} with the following feedback:`;

export type PermissionAskFailureKind = "rule_denied" | "user_rejected" | "feedback";

export type PermissionAskFailure = {
  kind: PermissionAskFailureKind;
  message: string;
};

function stringProperty(value: unknown, key: string): string | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const property = (value as Record<string, unknown>)[key];
  return typeof property === "string" ? property : undefined;
}

function permissionErrorMessage(error: unknown, fallbackMessage: string): string {
  if (error instanceof Error && error.message) return error.message;
  const message = stringProperty(error, "message");
  return message || fallbackMessage;
}

/**
 * OpenCode's tagged permission errors have stable `_tag` values even when their
 * display wording changes. The constructor names cover hosts that expose the
 * class without the Effect tag; message prefixes are only a compatibility
 * fallback for older wrappers that erased both forms of type information.
 */
function permissionKindForTypeName(name: string | undefined): PermissionAskFailureKind | undefined {
  if (name === "PermissionDeniedError" || name === "DeniedError") return "rule_denied";
  if (name === "PermissionRejectedError" || name === "RejectedError") return "user_rejected";
  if (name === "PermissionCorrectedError" || name === "CorrectedError") return "feedback";
  return undefined;
}

export function classifyPermissionError(
  error: unknown,
  fallbackMessage = "Permission denied.",
): PermissionAskFailure {
  const nested =
    typeof error === "object" && error !== null && "error" in error ? error.error : undefined;
  if (stringProperty(nested, "_tag") === "Permission.BlockedError") {
    return { kind: "rule_denied", message: permissionErrorMessage(error, fallbackMessage) };
  }
  const tag = stringProperty(error, "_tag");
  const errorConstructor =
    typeof error === "object" && error !== null
      ? (error as { constructor?: unknown }).constructor
      : undefined;
  const constructorName =
    typeof errorConstructor === "function" && typeof errorConstructor.name === "string"
      ? errorConstructor.name
      : undefined;
  const classKind = permissionKindForTypeName(tag) ?? permissionKindForTypeName(constructorName);

  if (classKind) {
    return { kind: classKind, message: permissionErrorMessage(error, fallbackMessage) };
  }

  const message = permissionErrorMessage(error, fallbackMessage);
  if (message.startsWith(RULE_DENIAL_MESSAGE_PREFIX)) {
    return { kind: "rule_denied", message };
  }
  if (message.startsWith(USER_FEEDBACK_MESSAGE_PREFIX)) {
    return { kind: "feedback", message };
  }
  if (message.startsWith(USER_REJECTION_MESSAGE_PREFIX)) {
    return { kind: "user_rejected", message };
  }
  return { kind: "feedback", message };
}

export function permissionRuleDenial(permission: string, root?: string): string {
  return (
    `permission_denied: ${permission}${root ? ` for ${root}` : ""} is denied by this session's ` +
    "permission rules (not a user choice)"
  );
}

/**
 * Throttle for the user-facing outside-project refusal panel.
 * An agent that probes several external paths shouldn't spawn a panel per path;
 * we surface the notice at most once per session per 5 minutes. Keyed by
 * sessionID. Module-level is acceptable here: this is best-effort UI-noise
 * suppression, not correctness — a duplicate plugin load worst-cases to one
 * extra panel, never a missed block (the block + agent denial are independent
 * of this map).
 */
const RESTRICT_NOTICE_THROTTLE_MS = 5 * 60 * 1000;
const restrictNoticeLastSentAt = new Map<string, number>();
const aftSearchExternalDecisionCache = new Map<
  string,
  AftSearchExternalPermissionDenial | undefined
>();
const aftSearchExternalPendingAsks = new Map<
  string,
  Promise<AftSearchExternalPermissionDenial | undefined>
>();
const POSIX_SYSTEM_TEMP_ROOTS = ["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"];
const MACOS_SYSTEM_TEMP_ROOTS = ["/var/folders", "/private/var/folders"];

/** Discard notices and decisions when the host removes a session. */
export function clearSessionPermissions(sessionID: string): void {
  restrictNoticeLastSentAt.delete(sessionID);
  const prefix = `${sessionID}\0`;
  for (const key of aftSearchExternalDecisionCache.keys()) {
    if (key.startsWith(prefix)) aftSearchExternalDecisionCache.delete(key);
  }
  for (const key of aftSearchExternalPendingAsks.keys()) {
    if (key.startsWith(prefix)) aftSearchExternalPendingAsks.delete(key);
  }
}

export type AftSearchExternalPermissionDenial = PermissionAskFailure & {
  permission: "aft_search_external";
  root: string;
};

function restrictNoticeWording(target: string): string {
  return (
    `AFT blocked access to a path outside the project:\n${target}\n` +
    "To let AFT ask for access, set `file_access.outside_project` to `ask` in your user settings. " +
    "OpenCode's permission rules still apply."
  );
}

/**
 * Fire the throttled restriction notice to the user (ignored panel, no agent
 * turn). Best-effort: never throws into the caller's tool path.
 */
function notifyRestrictBlocked(ctx: PluginContext, context: ToolContext, target: string): void {
  const sessionID = context.sessionID;
  if (!sessionID) return;
  const now = Date.now();
  const last = restrictNoticeLastSentAt.get(sessionID);
  if (last !== undefined && now - last < RESTRICT_NOTICE_THROTTLE_MS) return;
  restrictNoticeLastSentAt.set(sessionID, now);
  void sendIgnoredMessage(ctx.client, sessionID, restrictNoticeWording(target)).catch(() => {
    // UI-only notice; a delivery failure must not affect the block itself.
  });
}

function restrictDenialMessage(target: string): string {
  return `Blocked: '${target}' is outside the project. This call cannot ask for access.`;
}

/**
 * Waits for the answer to a `ctx.ask(...)`. A denial rejects with the host's
 * `DeniedError`, `RejectedError` or `CorrectedError`.
 *
 * OpenCode 1.14.0 to 1.15.4 return an Effect here instead of a Promise.
 * Awaiting one doesn't run it: nobody is asked, no rule is checked, and the
 * call would pass as allowed. So anything that isn't a Promise is refused.
 */
export async function runAsk(answer: Promise<void>): Promise<void> {
  if (typeof (answer as { then?: unknown } | undefined)?.then !== "function") {
    throw new Error(UNSUPPORTED_ASK_HOST);
  }
  await answer;
}

export function resolveAbsolutePath(context: ToolContext, target: string): string {
  const expanded = expandTilde(target);
  return path.isAbsolute(expanded) ? expanded : path.resolve(projectRootFor(context), expanded);
}

export function permissionPath(context: ToolContext, target: string): string {
  const projectRoot = path.resolve(projectRootFor(context));
  const absolutePath = path.resolve(resolveAbsolutePath(context, target));
  if (projectRoot === path.parse(projectRoot).root) return absolutePath;

  const relativePath = path.relative(projectRoot, absolutePath);
  if (
    relativePath !== "" &&
    relativePath !== ".." &&
    !relativePath.startsWith(`..${path.sep}`) &&
    !path.isAbsolute(relativePath)
  ) {
    return relativePath;
  }

  return relativePath === "" ? "." : absolutePath;
}

export function resolveRelativePattern(context: ToolContext, target: string): string {
  return permissionPath(context, target);
}

export function resolveRelativePatternFromAbsolute(
  context: ToolContext,
  absolutePath: string,
): string {
  return permissionPath(context, absolutePath);
}

export function resolveRelativePatterns(context: ToolContext, targets: string[]): string[] {
  const seen = new Set<string>();
  const patterns: string[] = [];

  for (const target of targets) {
    if (!target) continue;
    const pattern = resolveRelativePattern(context, target);
    if (seen.has(pattern)) continue;
    seen.add(pattern);
    patterns.push(pattern);
  }

  return patterns;
}

export function workspacePattern(_context: ToolContext): string {
  return ".";
}

/** Other OC2 source tools opt into read rules without changing their OC1 policy. */
export async function assertV2ReadPermission(
  context: ToolContext,
  targetPath: string,
): Promise<string | undefined> {
  if ((context as ToolRuntime).hostVersion !== 2) return undefined;
  return assertReadPermission(context, targetPath);
}

/** Use the read tool's permission path and denial message on both supported hosts. */
export async function assertReadPermission(
  context: ToolContext,
  targetPath: string,
): Promise<string | undefined> {
  try {
    await runAsk(
      context.ask({
        permission: "read",
        patterns: [permissionPath(context, targetPath)],
        always: ["*"],
        metadata: {},
      }),
    );
    return undefined;
  } catch (error) {
    if (error instanceof PermissionStepAbort) throw error;
    const failure = classifyPermissionError(error);
    return failure.kind === "rule_denied" ? permissionRuleDenial("read") : failure.message;
  }
}

export async function askEditPermission(
  context: ToolContext,
  patterns: string[],
  metadata: Record<string, unknown> = {},
): Promise<string | undefined> {
  if (typeof context.ask !== "function") return UNSUPPORTED_ASK_HOST;
  try {
    await runAsk(
      context.ask({
        permission: "edit",
        patterns: patterns.length > 0 ? patterns : [workspacePattern(context)],
        always: ["*"],
        metadata,
      }),
    );
    return undefined;
  } catch (error) {
    const failure = classifyPermissionError(error, "Permission denied.");
    return failure.kind === "rule_denied"
      ? `${permissionRuleDenial("edit")}: ${failure.message}`
      : failure.message;
  }
}

/**
 * Check if `child` is inside `parent`. Mirrors `AppFileSystem.contains` in
 * opencode core (uses `path.relative` and rejects parent-directory segments).
 */
function containsPath(parent: string, child: string): boolean {
  if (!parent) return false;
  const rel = path.relative(parent, child);
  return !relativePathEscapesRoot(rel);
}

function systemTempRoots(): string[] {
  const roots = [tmpdir()];
  if (process.platform !== "win32") roots.push(...POSIX_SYSTEM_TEMP_ROOTS);
  if (process.platform === "darwin") roots.push(...MACOS_SYSTEM_TEMP_ROOTS);
  return roots;
}

function isSystemTempPath(target: string): boolean {
  const normalizedTarget = normalizePath(target);
  return systemTempRoots().some((root) => containsPath(normalizePath(root), normalizedTarget));
}

/**
 * Whether the Rust task registry recognizes a read-only capability for this
 * session's exact bash output file or recorded sandbox scratch file/directory.
 * Fresh task paths cannot be covered by a host's earlier external-directory
 * approval, so eligible reads skip that host prompt.
 *
 * The plugin must not infer ownership from a path's shape. `bash_artifact_owned`
 * checks the session's task records and canonical containment; Rust readers
 * still enforce policy floors and opened-handle safety. An older binary, closed
 * bridge, or malformed reply counts as not owned, preserving the prompt.
 */
async function isSessionOwnedBashArtifact(
  ctx: PluginContext,
  context: ToolContext,
  target: string,
): Promise<boolean> {
  try {
    const response = await callBridge(ctx, context, "bash_artifact_owned", { path: target });
    return response.success !== false && response.owned === true;
  } catch {
    return false;
  }
}

/**
 * Convert POSIX-style drive paths to Windows drive paths.
 *
 * Mirrors `AppFileSystem.windowsPath` in opencode core — these forms can
 * leak into our input from Git Bash, Cygwin, and WSL conversions:
 *
 *   `/c/Users/...`         → `C:/Users/...`
 *   `/cygdrive/c/...`      → `C:/...`
 *   `/mnt/c/...`           → `C:/...`
 *
 * No-op on non-Windows.
 */
function windowsPath(p: string): string {
  if (process.platform !== "win32") return p;
  return p
    .replace(/^\/([a-zA-Z]):(?:[\\/]|$)/, (_, drive) => `${drive.toUpperCase()}:/`)
    .replace(/^\/([a-zA-Z])(?:\/|$)/, (_, drive) => `${drive.toUpperCase()}:/`)
    .replace(/^\/cygdrive\/([a-zA-Z])(?:\/|$)/, (_, drive) => `${drive.toUpperCase()}:/`)
    .replace(/^\/mnt\/([a-zA-Z])(?:\/|$)/, (_, drive) => `${drive.toUpperCase()}:/`);
}

/**
 * Resolve symlinks before containsPath() comparisons on every platform.
 *
 * Existing targets are canonicalized directly. For not-yet-created write
 * targets, walk upward until an existing parent can be realpath'd, then rejoin
 * the missing tail; this catches writes through a symlinked parent directory.
 * Windows drive/path normalization is applied before realpath so drive-form
 * variants still compare consistently. This helper is total: permission checks
 * must degrade to a lexical absolute path instead of throwing.
 *
 * A path that reaches a network folder other than the one of `ownFolder` stays
 * as written: resolving it would sign in there before the engine has asked.
 */
function normalizePath(p: string, ownFolder?: string): string {
  if (reachesNetworkShare(p, ownFolder)) return p;
  const resolved = path.resolve(windowsPath(p));
  try {
    return fs.realpathSync.native(resolved);
  } catch {
    return normalizeNearestExistingParent(resolved);
  }
}

function normalizeNearestExistingParent(resolved: string): string {
  const missingTail: string[] = [];
  let current = resolved;

  while (true) {
    try {
      const realParent = fs.realpathSync.native(current);
      return missingTail.length === 0
        ? realParent
        : path.join(realParent, ...missingTail.reverse());
    } catch {
      const parent = path.dirname(current);
      if (parent === current) return resolved;
      missingTail.push(path.basename(current));
      current = parent;
    }
  }
}

/**
 * Normalize a path pattern (which may end in `*`) for the same reasons
 * normalizePath() exists, but without trying to realpath a pattern that
 * doesn't correspond to a real entry.
 *
 * Mirrors `AppFileSystem.normalizePathPattern` in opencode core.
 *
 *   `*`                 → `*`
 *   `~/projects/*`      → `~/projects/*`  (`~` is expanded by opencode's matcher)
 *   `C:\some\dir\*`     → `C:\some\dir\*` (drive case canonicalized via realpath of the dir part)
 *
 * Non-Windows callers build patterns from an already-canonical parent path.
 */
function normalizePathPattern(p: string): string {
  if (process.platform !== "win32") return p;
  if (p === "*" || p === "**") return p;
  const match = p.match(/^(.*)[\\/](\*{1,2})$/);
  if (!match) return normalizePath(p);
  const dir = /^[A-Za-z]:$/.test(match[1]) ? `${match[1]}\\` : match[1];
  return path.join(normalizePath(dir), match[2]);
}

export const _permissionsInternalsForTest = {
  classifyPermissionError,
  containsPath,
  gitRootProbeCount: (): number => gitRootProbeCount,
  isSystemTempPath,
  normalizePathPattern,
};

async function outsideHostRule(
  ctx: PluginContext,
  context: ToolContext,
  permission: "external_directory" | "aft_search_external",
  resource: string,
) {
  const runtime = context as ToolRuntime;
  const rules =
    runtime.hostVersion === 2
      ? await runtime.hostPermissionRules?.()
      : await v1HostPermissionRules(ctx.client, context);
  return hostRuleEffect(rules, permission, resource);
}

function outsideDirectoryPattern(root: string): string {
  const pattern = path.join(root, "*");
  if (process.platform !== "win32") return pattern.replaceAll("\\", "/");
  return reachesNetworkShare(root) ? pattern : normalizePathPattern(pattern);
}

/**
 * Enforce `file_access.outside_project: refuse` even before the engine sees
 * a live config reload. The engine can confirm a saved grant without asking.
 * Under `ask` the engine decides which paths
 * need a prompt; under `allow` it does not ask, so check OpenCode's rules here.
 * Canonicalize first so an in-project symlink cannot hide an outside target.
 *
 * Returns `undefined` on allow (or when target is inside project), or a
 * denial message string on deny so callers can wrap with
 * `permissionDeniedResponse(...)`.
 *
 * Always call this BEFORE the regular `askEditPermission` so any required
 * external-directory prompt appears before the edit/read prompt.
 */
export async function assertExternalDirectoryPermission(
  ctx: PluginContext,
  context: ToolContext,
  target: string,
  options?: {
    kind?: "file" | "directory";
    operation?: "read" | "write";
    serverValidatedRead?: boolean;
  },
): Promise<string | undefined> {
  if (!target) return undefined;

  const resolved = resolveAbsolutePath(context, target);
  // Canonicalize the hard restriction as well as the engine's later check.
  const root = projectRootFor(context);
  const absoluteTarget = normalizePath(resolved, root);

  const directory = root ? normalizePath(root, root) : root;
  const rawWorktree = (context as { worktree?: string }).worktree;
  const worktree =
    rawWorktree && rawWorktree !== "/" ? normalizePath(rawWorktree, rawWorktree) : rawWorktree;

  const outsideProject = ctx.config.file_access?.outside_project;

  if (directory && containsPath(directory, absoluteTarget)) return undefined;
  // Non-git projects set worktree to "/" which matches ANY absolute path.
  // Match opencode's behavior: skip the worktree check in that case so we
  // still ask for external paths. Under the project restriction a worktree
  // path outside the project root is outside AFT's root too, so it is denied
  // below rather than let through.
  if (
    outsideProject !== "refuse" &&
    worktree &&
    worktree !== "/" &&
    worktree !== directory &&
    containsPath(worktree, absoluteTarget)
  ) {
    return undefined;
  }

  if (outsideProject === "refuse") {
    // Neither an engine's general allow decision nor a matching host rule
    // can stand in for a saved grant while a config reload is in flight.
    if (
      options?.serverValidatedRead === true &&
      (await isSessionOwnedBashArtifact(ctx, context, absoluteTarget))
    ) {
      return undefined;
    }
    try {
      const grant = await callBridge(ctx, context, "outside_grant_covers", {
        path: resolved,
        operation: options?.operation ?? (options?.serverValidatedRead ? "read" : "write"),
        kind: options?.kind === "directory" ? "subtree" : "file",
      });
      if (grant.success === true && grant.covered === true) return undefined;
    } catch {
      // An unavailable or older bridge cannot confirm a saved grant.
    }
    notifyRestrictBlocked(ctx, context, absoluteTarget);
    return restrictDenialMessage(absoluteTarget);
  }

  if (outsideProject !== "allow") return undefined;

  const permission = "external_directory";
  const isDirectory = options?.kind === "directory";
  const resource = isDirectory ? outsideDirectoryPattern(absoluteTarget) : absoluteTarget;
  const parentDir = isDirectory ? absoluteTarget : path.dirname(absoluteTarget);
  const rule = await outsideHostRule(ctx, context, permission, resource);
  if (rule === "deny") return permissionRuleDenial(permission, parentDir);
  if (rule === null || rule === "allow") return undefined;
  // If the host did not expose its rules, let it make its usual decision.
  if (typeof context.ask !== "function") return UNSUPPORTED_ASK_HOST;
  try {
    await runAsk(
      context.ask({
        permission,
        patterns: [resource],
        always: [resource],
        metadata: { filepath: absoluteTarget, parentDir },
      }),
    );
    return undefined;
  } catch (error) {
    if ((context as ToolRuntime).hostVersion === 2) throw error;
    const failure = classifyPermissionError(error, "Permission denied (external directory).");
    return failure.kind === "rule_denied"
      ? permissionRuleDenial(permission, parentDir)
      : failure.message;
  }
}

/** Spawned `git rev-parse` probes; tests use it to pin when the probe is needed. */
let gitRootProbeCount = 0;

/**
 * Whether `dir` is the top level of a git working tree, judged from its `.git`
 * entry without spawning git: a repository directory (HEAD, objects and refs
 * present, which is what git itself requires) or a linked worktree's
 * `gitdir:` file. Environment overrides that move the repository elsewhere
 * make the answer unknowable here, so they report false.
 */
function isGitToplevel(dir: string): boolean {
  if (process.env.GIT_DIR || process.env.GIT_WORK_TREE) return false;
  const dotGit = path.join(dir, ".git");
  try {
    const info = fs.statSync(dotGit);
    if (info.isDirectory()) {
      return (
        fs.statSync(path.join(dotGit, "HEAD")).isFile() &&
        fs.statSync(path.join(dotGit, "objects")).isDirectory() &&
        fs.statSync(path.join(dotGit, "refs")).isDirectory()
      );
    }
    if (info.isFile()) {
      const fd = fs.openSync(dotGit, "r");
      try {
        const head = Buffer.alloc(8);
        const read = fs.readSync(fd, head, 0, head.length, 0);
        return head.subarray(0, read).toString("utf8") === "gitdir: ";
      } finally {
        fs.closeSync(fd);
      }
    }
  } catch {
    // Missing or unreadable: not a known top level.
  }
  return false;
}

/**
 * A target inside a git top level `root` has its own git root at or below
 * `root`: git's upward discovery stops at the first valid repository, and
 * `root` is one. If discovery fails instead, the fallback root is the target
 * itself, also inside `root`. Either way the containment check below passes,
 * so the `git rev-parse` spawn can be skipped.
 */
function targetStaysInsideGitToplevel(root: string | undefined, canonicalTarget: string): boolean {
  return Boolean(
    root && root !== "/" && containsPath(root, canonicalTarget) && isGitToplevel(root),
  );
}

const GIT_ROOT_CACHE_LIMIT = 512;
const gitRootCache = new Map<string, { stamp: string; result: Promise<string | undefined> }>();

function hasGitDiscoveryOverride(): boolean {
  return (
    process.env.GIT_DIR !== undefined ||
    process.env.GIT_WORK_TREE !== undefined ||
    process.env.GIT_CEILING_DIRECTORIES !== undefined ||
    process.env.GIT_DISCOVERY_ACROSS_FILESYSTEM !== undefined
  );
}

async function dotGitStamp(directory: string): Promise<string | undefined> {
  try {
    const { dev, ino, mode, size, mtimeMs, ctimeMs } = await fs.promises.stat(
      path.join(directory, ".git"),
    );
    return `${dev}:${ino}:${mode}:${size}:${mtimeMs}:${ctimeMs}`;
  } catch (error) {
    // An unreadable entry is not evidence of an absent repository.
    return (error as NodeJS.ErrnoException).code === "ENOENT" ? "" : undefined;
  }
}

async function gitDiscoveryStamp(cwd: string): Promise<string | undefined> {
  // A nested repository can appear at any ancestor of cwd, not just at cwd.
  // Track the .git entries, not configuration changes inside an unchanged entry.
  const stamps: Promise<string | undefined>[] = [];
  for (let dir = cwd; ; dir = path.dirname(dir)) {
    stamps.push(dotGitStamp(dir));
    if (dir === path.dirname(dir)) break;
  }
  const entries = await Promise.all(stamps);
  return entries.includes(undefined) ? undefined : entries.join("|");
}

async function probeGitRoot(cwd: string): Promise<{ root?: string } | undefined> {
  gitRootProbeCount += 1;
  try {
    return await new Promise((resolve) => {
      execFile(
        "git",
        ["rev-parse", "--show-toplevel"],
        { cwd, encoding: "utf8" },
        (error, stdout, stderr) => {
          if (!error) {
            const root = stdout.trim();
            resolve({ root: root ? normalizePath(root, cwd) : undefined });
          } else if (
            error.code === 128 &&
            stderr.startsWith("fatal: not a git repository (or any ")
          ) {
            // An ordinary "not a git repository" answer can be cached; any other error,
            // including a failed spawn or git refusing the directory, cannot.
            resolve({});
          } else {
            resolve(undefined);
          }
        },
      );
    });
  } catch {
    return undefined;
  }
}

async function gitRootForSearchTarget(canonicalTarget: string): Promise<string | undefined> {
  let cwd = canonicalTarget;
  let hasDirectory = false;
  try {
    const target = await fs.promises.stat(cwd);
    if (target.isFile()) {
      cwd = path.dirname(cwd);
      hasDirectory = true;
    } else {
      hasDirectory = target.isDirectory();
    }
  } catch {
    // A missing cwd can have the same .git stamp as a directory; don't reuse that answer.
  }

  const stamp =
    hasDirectory && !hasGitDiscoveryOverride() ? await gitDiscoveryStamp(cwd) : undefined;
  if (stamp === undefined) return (await probeGitRoot(cwd))?.root;

  const cached = gitRootCache.get(cwd);
  if (cached?.stamp === stamp) return cached.result;
  if (cached) gitRootCache.delete(cwd);

  const result: Promise<string | undefined> = probeGitRoot(cwd).then(async (probe) => {
    // Don't keep an answer if the repository layout changed while Git was running.
    if (
      (!probe || (await gitDiscoveryStamp(cwd)) !== stamp) &&
      gitRootCache.get(cwd)?.result === result
    ) {
      gitRootCache.delete(cwd);
    }
    return probe?.root;
  });
  if (gitRootCache.size >= GIT_ROOT_CACHE_LIMIT) {
    const oldest = gitRootCache.keys().next().value;
    if (oldest !== undefined) gitRootCache.delete(oldest);
  }
  gitRootCache.set(cwd, { stamp, result });
  return result;
}

/**
 * Ask OpenCode for permission to expose indexed content from a different git root.
 * This deliberately uses a tool-specific permission id rather than
 * `external_directory`: a user may allow ordinary path reads while still wanting
 * a separate audit point for search results produced from borrowed indexes.
 *
 * A denial keeps its classification and root so aft_search can safely fall back
 * to the current project's index only for session-rule denials. The result is
 * cached with the same session/root key as the old denial string, so a rule
 * decision cannot change halfway through a session.
 */
export async function assertAftSearchExternalPermission(
  ctx: PluginContext,
  context: ToolContext,
  target: string,
): Promise<AftSearchExternalPermissionDenial | undefined> {
  if (!target) return undefined;

  const resolved = resolveAbsolutePath(context, target);
  const root = projectRootFor(context);
  const absoluteTarget = normalizePath(resolved, root);

  const directory = root ? normalizePath(root, root) : root;
  const rawWorktree = (context as { worktree?: string }).worktree;
  const worktree =
    rawWorktree && rawWorktree !== "/" ? normalizePath(rawWorktree, rawWorktree) : rawWorktree;

  // The common case (a path inside the project's own repository) needs no
  // git process: decide containment from the `.git` entry first.
  const onNetwork = reachesNetworkShare(resolved, root);
  const canonicalTarget = onNetwork ? resolved : normalizeNearestExistingParent(resolved);
  if (
    targetStaysInsideGitToplevel(directory, canonicalTarget) ||
    targetStaysInsideGitToplevel(worktree, canonicalTarget)
  ) {
    return undefined;
  }

  // A validated directory-cache hit supplies the decision key without starting Git.
  const externalRoot =
    (onNetwork ? undefined : await gitRootForSearchTarget(canonicalTarget)) ?? canonicalTarget;

  if (directory && containsPath(directory, externalRoot)) return undefined;
  if (
    worktree &&
    worktree !== "/" &&
    worktree !== directory &&
    containsPath(worktree, externalRoot)
  ) {
    return undefined;
  }

  const outsideProject = ctx.config.file_access?.outside_project;
  if (outsideProject === "refuse") {
    notifyRestrictBlocked(ctx, context, externalRoot);
    return {
      kind: "feedback",
      message: restrictDenialMessage(externalRoot),
      permission: "aft_search_external",
      root: externalRoot,
    };
  }

  const rawGlob = outsideDirectoryPattern(externalRoot);
  if (outsideProject === "allow") {
    const permission = "aft_search_external";
    const rule = await outsideHostRule(ctx, context, permission, rawGlob);
    if (rule === "deny") {
      return {
        kind: "rule_denied",
        message: permissionRuleDenial(permission, externalRoot),
        permission,
        root: externalRoot,
      };
    }
    if (rule === null || rule === "allow") return undefined;
  }

  if (typeof context.ask !== "function") {
    return {
      kind: "feedback",
      message: UNSUPPORTED_ASK_HOST,
      permission: "aft_search_external",
      root: externalRoot,
    };
  }

  const sessionKey = (context as { sessionID?: string }).sessionID ?? "unknown-session";
  const cacheKey = `${sessionKey}\0${externalRoot}`;
  // V2 delegates every allow and deny to the host so its permission hooks run.
  const cacheDecisions = (context as ToolRuntime).hostVersion !== 2;
  if (cacheDecisions && aftSearchExternalDecisionCache.has(cacheKey)) {
    return aftSearchExternalDecisionCache.get(cacheKey);
  }
  const pending = cacheDecisions ? aftSearchExternalPendingAsks.get(cacheKey) : undefined;
  if (pending) return pending;

  const askPromise = Promise.resolve().then(async () => {
    try {
      await runAsk(
        context.ask({
          permission: "aft_search_external",
          patterns: [rawGlob],
          always: [rawGlob],
          metadata: {
            filepath: absoluteTarget,
            root: externalRoot,
          },
        }),
      );
      if (cacheDecisions && aftSearchExternalPendingAsks.get(cacheKey) === askPromise)
        aftSearchExternalDecisionCache.set(cacheKey, undefined);
      return undefined;
    } catch (error) {
      const failure = classifyPermissionError(error, "Permission denied (aft_search_external).");
      const denial: AftSearchExternalPermissionDenial = {
        kind: failure.kind,
        message:
          failure.kind === "rule_denied"
            ? permissionRuleDenial("aft_search_external", externalRoot)
            : failure.message,
        permission: "aft_search_external",
        root: externalRoot,
      };
      if (cacheDecisions && aftSearchExternalPendingAsks.get(cacheKey) === askPromise)
        aftSearchExternalDecisionCache.set(cacheKey, denial);
      return denial;
    } finally {
      if (cacheDecisions && aftSearchExternalPendingAsks.get(cacheKey) === askPromise)
        aftSearchExternalPendingAsks.delete(cacheKey);
    }
  });
  if (cacheDecisions) aftSearchExternalPendingAsks.set(cacheKey, askPromise);
  return askPromise;
}

type SearchPermissionId = "grep" | "aft_search" | "aft_search_external";

/**
 * Trigger an OpenCode host-side search permission check using grep-compatible
 * pattern, always, and metadata fields. The permission id is a parameter so
 * aft_search can be governed independently from the raw grep tool.
 */
async function askSearchPatternPermission(
  context: ToolContext,
  permission: SearchPermissionId,
  pattern: string,
  metadata: { path?: string; include?: string } = {},
): Promise<string | undefined> {
  if (typeof context.ask !== "function") return UNSUPPORTED_ASK_HOST;
  try {
    await runAsk(
      context.ask({
        permission,
        patterns: [pattern],
        always: ["*"],
        metadata: { pattern, ...metadata },
      }),
    );
    return undefined;
  } catch (error) {
    const failure = classifyPermissionError(error, `Permission denied (${permission}).`);
    return failure.kind === "rule_denied" ? permissionRuleDenial(permission) : failure.message;
  }
}

/**
 * Trigger the host OpenCode permission check for grep.
 *
 * Uses the same request shape as OpenCode's built-in grep tool so a user's
 * `"permission": { "grep": { "*": "ask" } }` (or "deny") setting behaves
 * the same for the plugin-provided grep tool and OpenCode's native grep tool.
 */
export async function askGrepPermission(
  context: ToolContext,
  pattern: string,
  metadata: { path?: string; include?: string } = {},
): Promise<string | undefined> {
  return askSearchPatternPermission(context, "grep", pattern, metadata);
}

/**
 * Trigger the host OpenCode permission check for aft_search.
 *
 * Passes the same pattern value and metadata as askGrepPermission but registers
 * under the `aft_search` permission id so rules targeting only `grep` do not
 * apply.
 */
export async function askSearchPermission(
  context: ToolContext,
  pattern: string,
  metadata: { path?: string; include?: string } = {},
): Promise<string | undefined> {
  return askSearchPatternPermission(context, "aft_search", pattern, metadata);
}

/**
 * Trigger OpenCode's host-side `glob` permission check.
 *
 * Mirrors `opencode/src/tool/glob.ts` shape exactly so users with
 * `"permission": { "glob": { "*": "ask" } }` see the same prompt
 * regardless of which glob tool is used.
 */
export async function askGlobPermission(
  context: ToolContext,
  pattern: string,
  metadata: { path?: string } = {},
): Promise<string | undefined> {
  if (typeof context.ask !== "function") return UNSUPPORTED_ASK_HOST;
  try {
    await runAsk(
      context.ask({
        permission: "glob",
        patterns: [pattern],
        always: ["*"],
        metadata: { pattern, ...metadata },
      }),
    );
    return undefined;
  } catch (error) {
    const failure = classifyPermissionError(error, "Permission denied (glob).");
    return failure.kind === "rule_denied" ? permissionRuleDenial("glob") : failure.message;
  }
}

export function permissionDeniedResponse(message: string, context?: ToolContext): string {
  // V2 reports explicit local refusals as failures, without parsing tool text.
  // V1 retains its serialized denial contract.
  if ((context as ToolRuntime | undefined)?.hostVersion === 2) throw new Error(message);
  return JSON.stringify({
    success: false,
    code: "permission_denied",
    message,
    error: message,
  });
}
