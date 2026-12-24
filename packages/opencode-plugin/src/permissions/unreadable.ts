/**
 * Unreadable shell requests that still need OpenCode 2 to ask.
 *
 * When the scanner cannot read a command it fails closed with one bash ask
 * for `*`, marked `unreadable`. On OpenCode 2 a rule such as `"*": allow`
 * matches that `*` and would run the command without a prompt, while a deny
 * rule such as `git stash *` can never match it, because nobody knows which
 * commands are inside. The plugin therefore tags the permission request for
 * such an ask. Unless the request can use the native opaque-shell guard
 * and the configured shell rules are allow-only, the plugin records its
 * tool call and turns `allow` into `ask` in `permission.evaluate`.
 *
 * With `bash.match_unreadable_text`, the request of a local command has the
 * texts from `unreadable-text.ts` together with `*`. The hook then does nothing,
 * because `*` is not the only resource and rules can match the texts.
 *
 * OpenCode checks configured deny rules before plugin hooks, so a deny that
 * matches `*` still denies. In a session with an unattended ruleset (work
 * nobody is present to answer, such as a schedule's check), OpenCode settles
 * an `ask` with those rules after the hooks run, so an unattended allow still
 * allows the command there; that stays as OpenCode decides it.
 *
 * A question about text for a terminal (`terminal-text.ts`) uses the same
 * mechanism with its own resource.
 */

/** Tags a permission request for an unreadable command. A symbol key, so it
 * is copied by object spread but never reaches the host or any JSON. */
export const UNREADABLE_COMMAND: unique symbol = Symbol("aft.unreadableCommand");
const KEEP_UNREADABLE_PROMPT: unique symbol = Symbol("aft.keepUnreadablePrompt");

export interface UnreadableCommandTag {
  [UNREADABLE_COMMAND]?: true;
  [KEEP_UNREADABLE_PROMPT]?: true;
}

/** Tag `request` as asking for a command the scanner could not parse. */
export function tagUnreadableCommand<T extends object>(
  request: T,
  keepPrompt = false,
): T & UnreadableCommandTag {
  return Object.assign(request, {
    [UNREADABLE_COMMAND]: true as const,
    ...(keepPrompt ? { [KEEP_UNREADABLE_PROMPT]: true as const } : {}),
  });
}

export function isUnreadableCommandRequest(request: object): boolean {
  return (request as UnreadableCommandTag)[UNREADABLE_COMMAND] === true;
}

export function keepsUnreadablePrompt(request: object): boolean {
  return (request as UnreadableCommandTag)[KEEP_UNREADABLE_PROMPT] === true;
}

/** Tool calls and the resource OpenCode is evaluating for them now. */
const evaluating = new Map<string, number>();

function callKey(messageID: string, callID: string, resource: string): string {
  return `${messageID}\u0000${callID}\u0000${resource}`;
}

/** Record the tool call for the duration of `evaluate`. */
export async function whileUnreadableCommandIsAsked<T>(
  messageID: string,
  callID: string,
  evaluate: () => Promise<T>,
  resource = "*",
): Promise<T> {
  const key = callKey(messageID, callID, resource);
  evaluating.set(key, (evaluating.get(key) ?? 0) + 1);
  try {
    return await evaluate();
  } finally {
    const left = (evaluating.get(key) ?? 1) - 1;
    if (left > 0) evaluating.set(key, left);
    else evaluating.delete(key);
  }
}

/** The fields of OpenCode 2's `permission.evaluate` event this hook reads and writes. */
export interface PermissionEvaluationEvent {
  readonly action: string;
  readonly resources: ReadonlyArray<string>;
  readonly source?: { readonly type?: string; readonly messageID?: string; readonly id?: string };
  effect: string;
}

/**
 * The `permission.evaluate` hook body: ask instead of allowing the shell
 * request of a recorded tool call whose only resource is the recorded one,
 * such as the scanner's `*`. Every other request keeps the host's decision.
 */
export function keepAskingForUnreadableCommand(event: PermissionEvaluationEvent): void {
  if (event.effect !== "allow" || event.action !== "shell") return;
  const [resource, ...others] = event.resources;
  if (resource === undefined || others.length > 0) return;
  const source = event.source;
  if (source?.type !== "tool" || !source.messageID || !source.id) return;
  if (!evaluating.has(callKey(source.messageID, source.id, resource))) return;
  event.effect = "ask";
}
