import {
  appendRepeatReminder,
  isPermissionCancellationError,
  REPEAT_ASK_TOKEN_FIELD,
} from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";
import { classifyPermissionError, permissionRuleDenial, runAsk } from "./permissions.js";

type Runtime = Partial<Pick<ToolContext, "ask">> & {
  effectAbort?: AbortSignal;
  /** OpenCode 1's per-call cancellation signal (`ToolContext.abort`). */
  abort?: AbortSignal;
  hostVersion?: 2;
  sessionID?: string;
  messageID?: string;
  id?: string;
  callID?: string;
};
type Continuation = { key: string; tokens: string[] };
const continuations = new WeakMap<object, Continuation>();
const hostGrants = new WeakMap<object, readonly string[]>();
const hostAskTokens = new WeakMap<object, string>();

export function permissionOperation(tool: string, args: Record<string, unknown>): string {
  if (["hashline_preflight", "hashline_edit", "edit", "edit_symbol"].includes(tool)) return "edit";
  if (["undo_preview", "undo"].includes(tool)) return "safety:undo";
  if (["checkpoint_paths", "restore_checkpoint"].includes(tool)) return "safety:restore";
  if (tool === "checkpoint") return "safety:checkpoint";
  if (tool === "safety") return `safety:${String(args.op ?? "")}`;
  return (
    ({ read_file: "read", write_file: "write", delete_file: "delete" } as Record<string, string>)[
      tool
    ] ?? tool
  );
}

export function inheritHostPermissionGrants(source: object, target: object): void {
  const grants = hostGrants.get(source);
  if (grants) hostGrants.set(target, grants);
  const askToken = hostAskTokens.get(source);
  if (askToken) hostAskTokens.set(target, askToken);
}

/** Strip every whitespace-padded spelling of internal permission fields so
 * untrusted caller arguments cannot smuggle tokens past Rust key trimming. */
function stripUntrustedPermissionFields(args: Record<string, unknown>): Record<string, unknown> {
  const clean: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(args)) {
    const trimmed = key.trim();
    if (trimmed === "permissions_granted" || trimmed === REPEAT_ASK_TOKEN_FIELD) continue;
    clean[key] = value;
  }
  return clean;
}

/** Shell approvals come from the plugin's permission loop, never agent fields. */
export function withHostPermissionGrants(
  args: Record<string, unknown>,
  grants: readonly string[],
  askToken?: string,
) {
  const clean = stripUntrustedPermissionFields(args);
  hostGrants.set(clean, [...grants]);
  if (askToken) hostAskTokens.set(clean, askToken);
  return clean;
}

/** Hard ceiling on sends for one call. The engine reports one refused outside
 * path per attempt, so a batch needs one round per distinct outside path plus
 * the final run; this is far above any real batch. */
export const MAX_OUTSIDE_PERMISSION_ROUNDS = 256;

/** How many times one operation and path may be asked again because the
 * user's approval arrived after its token expired. */
export const MAX_EXPIRED_REASKS_PER_PATH = 2;

/** The engine asked again for outside access that was already approved in
 * this call, or the ceiling was reached: retrying would not make progress. */
export class OutsidePermissionStalled extends Error {
  readonly code = "outside_permission_stalled";
  constructor(message: string) {
    super(message);
    this.name = "OutsidePermissionStalled";
  }
}

/** Extract the refusal text OpenCode 2 will actually show to the model from a
 * host permission error, so repeat fingerprinting hashes the visible refusal
 * rather than a generic outer wrapper message. */
function visibleHostDenialText(error: unknown): string {
  if (!(error instanceof Error)) return "Permission denied.";
  const tagged = error as Error & { _tag?: unknown; error?: unknown };
  if (tagged._tag === "Tool.Error" && tagged.error instanceof Error) {
    const inner = tagged.error as Error & Record<string, unknown>;
    const tag = typeof inner._tag === "string" ? inner._tag : undefined;
    if (
      tag === "Permission.CorrectedError" &&
      typeof inner.feedback === "string" &&
      inner.feedback
    ) {
      return inner.feedback;
    }
    if (tag === "Permission.BlockedError") {
      if (typeof inner.reason === "string" && inner.reason) return inner.reason;
      if (typeof inner.message === "string" && inner.message) return inner.message;
    }
  }
  return error.message || "Permission denied.";
}

/** Attach a repeat-breaker reminder to a host denial error, preserving OC2's
 * Tool.Error / Permission.BlockedError / Permission.CorrectedError shape and
 * leaving PermissionStepAbort untouched. */
function appendReminderToHostError(
  error: unknown,
  baseText: string,
  reminder: string | undefined,
): unknown {
  if (typeof reminder !== "string" || !reminder.trim()) return error;
  if (error instanceof Error) {
    // Rejecting a prompt without feedback aborts the current step via
    // PermissionStepAbort; preserve that control-flow object untouched.
    if (error.name === "PermissionStepAbort") return error;
    const tagged = error as Error & { _tag?: unknown; error?: unknown; metadata?: unknown };
    if (tagged._tag === "Tool.Error" && tagged.error instanceof Error) {
      const inner = tagged.error as Error & Record<string, unknown>;
      const tag = typeof inner._tag === "string" ? inner._tag : undefined;
      const text = appendRepeatReminder(baseText, reminder);
      try {
        type HostErrorClass = new (
          args: Record<string, unknown>,
        ) => Error & Record<string, unknown>;
        const InnerClass = inner.constructor as HostErrorClass;
        let rebuilt: Error & Record<string, unknown>;
        let shown: unknown;
        if (tag === "Permission.BlockedError") {
          const { rules, permission, resources } = inner;
          rebuilt = new InnerClass({ rules, permission, resources, reason: text });
          shown = rebuilt.message;
        } else if (tag === "Permission.CorrectedError") {
          rebuilt = new InnerClass({ feedback: text });
          shown = rebuilt.feedback;
        } else {
          // Preserve unknown host error shapes intact rather than replacing them
          // with a plain Error that loses the host's error type.
          return error;
        }
        if (!(rebuilt instanceof InnerClass) || rebuilt._tag !== tag || shown !== text) {
          return error;
        }
        const ToolErrorClass = error.constructor as HostErrorClass;
        const rebuiltOuter = new ToolErrorClass({
          message: text,
          error: rebuilt,
          ...(tagged.metadata === undefined ? {} : { metadata: tagged.metadata }),
        });
        if (
          rebuiltOuter instanceof ToolErrorClass &&
          rebuiltOuter._tag === "Tool.Error" &&
          rebuiltOuter.message === text &&
          rebuiltOuter.error === rebuilt
        ) {
          return rebuiltOuter;
        }
      } catch {
        // Preserve the original host error type if rebuilding fails.
        return error;
      }
      return error;
    }
    const updated = new Error(appendRepeatReminder(error.message, reminder), { cause: error });
    updated.name = error.name;
    return updated;
  }
  return error;
}

/** Present AFT's outside-path requests through the host callback: OpenCode 2
 * binds it to permission.assert, while OpenCode 1 binds it to context.ask. */
export async function withOutsidePermissions<T extends Record<string, unknown>>(
  runtime: Runtime,
  args: Record<string, unknown>,
  send: (args: Record<string, unknown>) => Promise<T>,
  preview = false,
  operation = "",
  onDenied?: (info: { askToken?: string; message: string }) => Promise<string | undefined>,
): Promise<T> {
  const clean = stripUntrustedPermissionFields(args);
  const inherited = hostGrants.get(args) ?? [];
  // The continuation is stored on this call's runtime object, so it already
  // belongs to one tool call. The key adds the operation family and the
  // session, message and call identifiers the host provides, so a
  // continuation never moves to a different operation. It must not include
  // the arguments: a preview and its apply send different arguments
  // (undo_preview's `file`, then safety's `op` and its own path argument), and OpenCode 1
  // gives no call ID, so an argument-based key would never match and the user
  // would be asked twice.
  const key = JSON.stringify([
    permissionOperation(operation, clean),
    runtime.sessionID ?? null,
    runtime.messageID ?? null,
    runtime.id ?? runtime.callID ?? null,
  ]);
  const prior = continuations.get(runtime);
  let granted = prior?.key === key ? [...prior.tokens] : [];
  continuations.delete(runtime);
  // OpenCode 2 cancels through the Effect signal, OpenCode 1 through the
  // call's own `abort`; either one stops an outside-access prompt.
  const signals = [runtime.effectAbort, runtime.abort].filter(
    (signal, index, all): signal is AbortSignal =>
      signal !== undefined && all.indexOf(signal) === index,
  );
  const throwIfCancelled = () => {
    for (const signal of signals) signal.throwIfAborted();
  };
  // What this call has approved so far, by operation and path. A batch keeps
  // retrying while each round approves something new; the engine asking
  // again for something already approved means retrying cannot finish.
  const approvedThisCall = new Set<string>();
  // Re-asks the engine marked `approval_expired`, per operation and path:
  // the user said yes after the token expired, so asking again is progress.
  const expiredReasks = new Map<string, number>();
  // A reconnect can replace the route while its prompt is open. Offer one
  // fresh approval, but do not loop through repeated reconnects in one call.
  const replacedRouteReasks = new Set<string>();
  let askToken: string | undefined = hostAskTokens.get(args);
  const settleDenied = async (message: string): Promise<string | undefined> => {
    if (!onDenied) return undefined;
    try {
      return await onDenied({ askToken, message });
    } catch {
      return undefined;
    }
  };
  for (let round = 0; ; round++) {
    // Before an approved retry: a call cancelled while it waited for an
    // answer must not run.
    if (round > 0) throwIfCancelled();
    if (round >= MAX_OUTSIDE_PERMISSION_ROUNDS) {
      const msg = `outside-access permission retry stopped after ${MAX_OUTSIDE_PERMISSION_ROUNDS} rounds`;
      const reminder = await settleDenied(msg);
      throw new OutsidePermissionStalled(appendRepeatReminder(msg, reminder));
    }
    const approvals = [...inherited, ...granted];
    const requestArgs: Record<string, unknown> = approvals.length
      ? { ...clean, permissions_granted: approvals }
      : { ...clean };
    if (askToken) requestArgs[REPEAT_ASK_TOKEN_FIELD] = askToken;
    const response = await send(requestArgs);
    granted = Array.isArray(response.permissions_continuation)
      ? response.permissions_continuation.filter(
          (id): id is string => typeof id === "string" && id.startsWith("outside:"),
        )
      : [];
    delete response.permissions_continuation;
    if (response.success !== false || response.code !== "permission_required") {
      if (preview && response.success !== false && granted.length)
        continuations.set(runtime, { key, tokens: granted });
      return response;
    }
    const responseAskToken = response[REPEAT_ASK_TOKEN_FIELD];
    if (typeof responseAskToken === "string" && responseAskToken) {
      askToken = responseAskToken;
    }
    const asks = response.asks as
      | Array<{
          kind: string;
          grant_id?: string;
          patterns?: string[];
          always?: string[];
          path?: string;
          parentDir?: string;
          operation?: string;
          reason?: string;
        }>
      | undefined;
    if (
      !asks?.length ||
      !asks.every(
        (ask) => ask.kind === "external_directory" && ask.grant_id?.startsWith("outside:"),
      )
    ) {
      if (granted.length) continuations.set(runtime, { key, tokens: granted });
      return response;
    }
    if (typeof runtime.ask !== "function") {
      const msg = "Permission denied: outside access requires a permission-capable OpenCode host.";
      const reminder = await settleDenied(msg);
      throw new Error(appendRepeatReminder(msg, reminder));
    }
    // The same operation on the same path is the same request. An ask that
    // names no path can only be told apart by its own grant ID.
    const askKey = (ask: (typeof asks)[number]) =>
      ask.path === undefined
        ? JSON.stringify(["grant", ask.grant_id])
        : JSON.stringify([ask.operation ?? "", ask.path]);
    for (const ask of asks) {
      const key = askKey(ask);
      if (!approvedThisCall.has(key)) continue;
      const where = ask.path ?? ask.parentDir ?? "an outside path";
      const replacedRoute = ask.reason === "approval_route_replaced";
      // A fresh route needs fresh approval; no token crosses the route boundary.
      // Any other refusal, or a second replacement, cannot finish this call.
      if (
        (ask.reason !== "approval_expired" && !replacedRoute) ||
        (replacedRoute && replacedRouteReasks.has(key))
      ) {
        const msg = `outside access to ${where} was refused again after it was approved`;
        const reminder = await settleDenied(msg);
        throw new OutsidePermissionStalled(appendRepeatReminder(msg, reminder));
      }
      if (replacedRoute) {
        replacedRouteReasks.add(key);
        continue;
      }
      const reasked = expiredReasks.get(key) ?? 0;
      if (reasked >= MAX_EXPIRED_REASKS_PER_PATH) {
        const msg = `outside access to ${where} kept expiring before it was approved`;
        const reminder = await settleDenied(msg);
        throw new OutsidePermissionStalled(appendRepeatReminder(msg, reminder));
      }
      expiredReasks.set(key, reasked + 1);
    }
    for (const ask of asks) {
      throwIfCancelled();
      try {
        await runAsk(
          runtime.ask({
            permission: "external_directory",
            patterns: ask.patterns ?? [],
            always: ask.always ?? [],
            metadata: { filepath: ask.path, parentDir: ask.parentDir },
          }),
        );
      } catch (error) {
        // Plain caller cancellation (interrupted while waiting for a prompt)
        // must NOT be counted as a permission refusal.
        if (isPermissionCancellationError(error, signals)) {
          throw error;
        }
        // The OC2 adapter preserves host denial and step-abort objects.
        if (runtime.hostVersion === 2) {
          const message = visibleHostDenialText(error);
          const reminder = await settleDenied(message);
          throw appendReminderToHostError(error, message, reminder);
        }
        const failure = classifyPermissionError(error, "Permission denied (external directory).");
        const msg =
          failure.kind === "rule_denied"
            ? permissionRuleDenial(
                "external_directory",
                ask.parentDir ?? ask.path ?? ask.patterns?.[0] ?? "outside path",
              )
            : failure.message;
        const reminder = await settleDenied(msg);
        throw new Error(appendRepeatReminder(msg, reminder));
      }
      // An answer that arrives after cancellation is ignored.
      throwIfCancelled();
      approvedThisCall.add(askKey(ask));
      if (ask.grant_id && !granted.includes(ask.grant_id)) granted.push(ask.grant_id);
    }
  }
}
