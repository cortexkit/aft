/**
 * How to mark and recognize a permission request for text in a terminal.
 * `terminal-text.ts` makes these requests, and `v2.ts` reads them on OpenCode 2.
 */

import type { HostPermissionRule } from "./bash-policy.js";

/** How the resource of each request for text in a terminal starts. */
export const TERMINAL_TEXT_RESOURCE = "bash_write ";

/** A symbol key is copied by object spread but never reaches the host or any JSON. */
const TERMINAL_TEXT: unique symbol = Symbol("aft.terminalText");

export function tagTerminalText<T extends object>(request: T): T {
  return Object.assign(request, { [TERMINAL_TEXT]: true });
}

export function isTerminalTextRequest(request: object): boolean {
  return (request as { [TERMINAL_TEXT]?: true })[TERMINAL_TEXT] === true;
}

/** Whether a person wrote `rule` for text in terminals, as in `bash_write *`. */
export function terminalTextHasOwnRule(rule: HostPermissionRule): boolean {
  return rule.resource.startsWith(TERMINAL_TEXT_RESOURCE.trim());
}
