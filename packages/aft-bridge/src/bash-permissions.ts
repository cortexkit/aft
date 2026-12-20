import { log } from "./active-logger.js";

export interface BashPermissionAsk {
  kind?: string;
  patterns?: string[];
  always?: string[];
  operation?: string;
  reason?: string;
  /**
   * Set when the scanner cannot fully model a line. Its `*` pattern stands
   * for unknown commands; matching it does not check individual shell rules.
   */
  unreadable?: boolean;
}

export const BASH_PERMISSION_NOT_SETTLED =
  "bash permission not settled after {rounds} rounds: still asking for {kind} {path} (operation: {operation}; granted already: {granted})";

// Keep the shared refusal wording identical across host integrations.
export const BASH_PERMISSION_DENIED =
  "Permission denied for this shell command: one or more of these parts was denied: {parts} ({host reason}). The parts are checked together, so one denied part denies the whole command; run the allowed parts in a separate call.";

export const BASH_PERMISSION_DENIED_KNOWN =
  "Permission denied for this shell command: the host denied {parts} ({host reason}). These parts were not denied: {not denied parts}. The parts are checked together, so one denied part denies the whole command; run the allowed parts in a separate call.";

export class BashPermissionLoopError extends Error {}

export function bashPermissionRetryGrants(ask: BashPermissionAsk): string[] {
  return ask.always?.length ? ask.always : (ask.patterns ?? []);
}

export function groupBashPermissionAsks(asks: readonly BashPermissionAsk[]): BashPermissionAsk[] {
  const grouped: BashPermissionAsk[] = [];
  let bash: BashPermissionAsk | undefined;
  for (const ask of asks) {
    if (ask.kind !== "bash" || ask.reason || ask.unreadable) {
      grouped.push(ask);
      continue;
    }
    if (!bash) {
      bash = { kind: "bash", patterns: [], always: [] };
      grouped.push(bash);
    }
    bash.patterns = [...new Set([...(bash.patterns ?? []), ...(ask.patterns ?? [])])];
    bash.always = [...new Set([...(bash.always ?? []), ...(ask.always ?? [])])];
  }
  return grouped;
}

function permissionAskParts(ask: BashPermissionAsk): string[] {
  const paths = ask.patterns?.length ? ask.patterns : bashPermissionRetryGrants(ask);
  return paths.length ? paths : ["<no asks returned>"];
}

function permissionAskPath(ask: BashPermissionAsk): string {
  return permissionAskParts(ask).join(", ");
}

export function hostWildcardMatches(
  input: string,
  pattern: string,
  platform: NodeJS.Platform = process.platform,
): boolean {
  // OpenCode @opencode/core 2.1.0, dist/util/wildcard.js:1-7 re-exports this
  // matcher from dist/chunks/shell-y1fvbwt7.js:11-16 (src/util/wildcard.ts).
  const normalized = input.replaceAll("\\", "/");
  let escaped = pattern
    .replaceAll("\\", "/")
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, ".*")
    .replace(/\?/g, ".");
  if (escaped.endsWith(" .*")) escaped = `${escaped.slice(0, -3)}( .*)?`;
  // Mirror the host: it ignores case only on Windows. On macOS the scanner
  // already sends a lower-case program-name variant of each part.
  return new RegExp(`^${escaped}$`, platform === "win32" ? "si" : "s").test(normalized);
}

interface HostPermissionRule {
  action: string;
  resource: string;
  effect: "allow" | "deny" | "ask";
}

function isHostPermissionRule(rule: unknown): rule is HostPermissionRule {
  return (
    typeof rule === "object" &&
    rule !== null &&
    "action" in rule &&
    typeof rule.action === "string" &&
    "resource" in rule &&
    typeof rule.resource === "string" &&
    "effect" in rule &&
    (rule.effect === "allow" || rule.effect === "deny" || rule.effect === "ask")
  );
}

function hostDeniedParts(
  error: unknown,
  parts: readonly string[],
  platform: NodeJS.Platform,
): Set<string> {
  const denied = new Set<string>();
  if (typeof error !== "object" || error === null || !("_tag" in error)) return denied;
  const blocked = error._tag === "Tool.Error" && "error" in error ? error.error : error;
  if (
    typeof blocked !== "object" ||
    blocked === null ||
    !("_tag" in blocked) ||
    blocked._tag !== "Permission.BlockedError" ||
    !("permission" in blocked) ||
    blocked.permission !== "shell" ||
    !("resources" in blocked) ||
    !Array.isArray(blocked.resources) ||
    !("rules" in blocked) ||
    !Array.isArray(blocked.rules) ||
    !blocked.rules.every(isHostPermissionRule)
  ) {
    return denied;
  }
  for (const part of parts) {
    if (!blocked.resources.includes(part)) continue;
    // OpenCode's last matching rule wins: @opencode/core 2.1.0,
    // dist/chunks/shell-envzrdm3.js:117-122 (src/permission.ts).
    for (let index = blocked.rules.length - 1; index >= 0; index--) {
      const rule = blocked.rules[index];
      if (
        !rule ||
        !hostWildcardMatches(blocked.permission, rule.action, platform) ||
        !hostWildcardMatches(part, rule.resource, platform)
      ) {
        continue;
      }
      if (rule.effect === "deny") denied.add(part);
      break;
    }
  }
  return denied;
}

/**
 * Whether an error thrown by a host approval prompt represents a plain caller
 * cancellation rather than a real permission refusal.
 *
 * OpenCode 2's `PermissionStepAbort` wraps a host Effect failure when the user
 * rejects a prompt without feedback — that is a real refusal (and must still be
 * counted). When the caller's own abort signal interrupts `requestPermission`
 * instead, `PermissionStepAbort.original` carries an interruption / abort
 * error (e.g. `AbortError`, `Cause.InterruptedException`, or the abort
 * signal's reason), which is a plain cancellation and must not be counted.
 */
export function isPermissionCancellationError(
  error: unknown,
  signals: readonly AbortSignal[] = [],
): boolean {
  if (error instanceof Error && error.name === "PermissionStepAbort") {
    const abortErr = error as { original?: unknown; interrupted?: boolean };
    if (abortErr.interrupted === true) return true;
    return isCancellationValue(abortErr.original, signals);
  }
  return isCancellationValue(error, signals);
}

function isCancellationValue(value: unknown, signals: readonly AbortSignal[]): boolean {
  if (value === undefined || value === null) return false;
  for (const signal of signals) {
    if (signal.aborted && signal.reason !== undefined && value === signal.reason) {
      return true;
    }
  }
  if (value instanceof Error) {
    if (value.name === "AbortError" || value.name === "InterruptedException") return true;
  }
  if (typeof value === "object") {
    const record = value as Record<string, unknown>;
    if (record.name === "AbortError" || record.name === "InterruptedException") return true;
    if (record._tag === "Interrupt" || record._tag === "InterruptedException") return true;
  }
  return false;
}

/** Protocol field tying a permission retry or terminal denial to its exact ask. */
export const REPEAT_ASK_TOKEN_FIELD = "repeat_ask_token";

/** Append a repeat-breaker reminder to a host-rendered refusal message. */
export function appendRepeatReminder(message: string, reminder: unknown): string {
  if (typeof reminder !== "string" || !reminder.trim()) return message;
  const trimmed = reminder.trim();
  if (!message) return trimmed;
  return `${message}\n\n${trimmed}`;
}

export interface BashPermissionLoopOptions {
  request: (granted: readonly string[], askToken?: string) => Promise<Record<string, unknown>>;
  approve: (asks: readonly BashPermissionAsk[]) => Promise<void>;
  /**
   * Optional callback invoked when the host stops the permission loop with a
   * refusal (denied, no UI, or stalled). Returns a repeat-breaker reminder
   * string when the breaker fires so it can be appended to the final error.
   */
  onDenied?: (info: { askToken?: string; message: string }) => Promise<string | undefined>;
  /**
   * Optional cancellation signals for the calling tool execution. Used to
   * distinguish a plain cancellation (interrupted while waiting on a prompt)
   * from a real permission refusal (which still settles even if the caller's
   * signal also aborted as the denial arrived).
   */
  abortSignals?: readonly (AbortSignal | undefined)[];
  operation?: string;
  platform?: NodeJS.Platform;
}

/** Hosts provide approval UI; this helper passes approved grants to retries and limits rounds. */
export async function withBashPermissionLoop(
  options: BashPermissionLoopOptions,
): Promise<Record<string, unknown>> {
  const granted = new Set<string>();
  const alreadyGranted = (ask: BashPermissionAsk) => {
    const grants = bashPermissionRetryGrants(ask);
    return grants.length > 0 && grants.every((grant) => granted.has(grant));
  };
  let askToken: string | undefined;
  const settleDenied = async (message: string): Promise<string> => {
    if (!options.onDenied) return message;
    try {
      const reminder = await options.onDenied({ askToken, message });
      return appendRepeatReminder(message, reminder);
    } catch {
      return message;
    }
  };
  for (let round = 0; ; round++) {
    const response = await options.request([...granted], askToken);
    if (response.success !== false || response.code !== "permission_required") return response;
    if (typeof response[REPEAT_ASK_TOKEN_FIELD] === "string" && response[REPEAT_ASK_TOKEN_FIELD]) {
      askToken = response[REPEAT_ASK_TOKEN_FIELD];
    }
    const asks = Array.isArray(response.asks) ? (response.asks as BashPermissionAsk[]) : [];
    log("bash permission round", {
      round,
      operation: options.operation ?? "bash",
      asks: asks.map((ask) => ({
        kind: ask.kind,
        patterns: ask.patterns,
        always: ask.always,
        already_granted: alreadyGranted(ask),
      })),
    });
    const unsettled = async () => {
      const base = (asks.length ? asks : [{}])
        .map((ask) => {
          return BASH_PERMISSION_NOT_SETTLED.replace("{rounds}", String(round))
            .replace("{kind}", ask.kind ?? "unknown")
            .replace("{operation}", ask.operation ?? options.operation ?? "bash")
            .replace("{granted}", alreadyGranted(ask) ? "yes" : "no")
            .replace("{path}", () => permissionAskPath(ask));
        })
        .join("; ");
      return new BashPermissionLoopError(await settleDenied(base));
    };
    if (asks.length === 0 || asks.every(alreadyGranted) || round >= 8) throw await unsettled();
    const pendingAsks = asks.filter((ask) => !alreadyGranted(ask));
    try {
      await options.approve(pendingAsks);
    } catch (error) {
      const activeSignals = (options.abortSignals ?? []).filter(
        (signal): signal is AbortSignal => signal !== undefined,
      );
      // A plain cancellation (e.g. user stopped the turn while the prompt was
      // open) must NOT be counted as a permission refusal.
      if (isPermissionCancellationError(error, activeSignals)) {
        throw error;
      }
      // Rejecting a prompt without feedback ends the current step; preserve
      // PermissionStepAbort rather than replacing it with a loop error, while
      // still recording the refusal with the engine.
      if (error instanceof Error && error.name === "PermissionStepAbort") {
        await settleDenied(error.message || "Permission denied.");
        throw error;
      }
      const parts = pendingAsks.flatMap(permissionAskParts);
      const denied = hostDeniedParts(error, parts, options.platform ?? process.platform);
      const quotedParts = (parts: readonly string[]) =>
        parts.map((part) => `\`${part}\``).join(", ");
      const notDenied = parts.filter((part) => !denied.has(part));
      let message = denied.size ? BASH_PERMISSION_DENIED_KNOWN : BASH_PERMISSION_DENIED;
      if (denied.size && notDenied.length === 0) {
        message = message.replace(" These parts were not denied: {not denied parts}.", "");
      }
      // The host's reason sits in parentheses, so drop its own final period.
      // Without a reason, drop the parenthetical rather than inventing one.
      const reason =
        error instanceof Error && error.message ? error.message.trim().replace(/\.$/, "") : "";
      if (!reason) message = message.replace(" ({host reason})", "");
      const replacements: Record<string, string> = {
        "{parts}": quotedParts(denied.size ? [...denied] : parts),
        "{not denied parts}": quotedParts(notDenied),
        "{host reason}": reason,
      };
      message = message.replace(
        /\{parts\}|\{not denied parts\}|\{host reason\}/g,
        (placeholder) => replacements[placeholder] ?? placeholder,
      );
      throw new BashPermissionLoopError(await settleDenied(message), { cause: error });
    }
    for (const ask of asks) {
      for (const grant of bashPermissionRetryGrants(ask)) granted.add(grant);
    }
  }
}
