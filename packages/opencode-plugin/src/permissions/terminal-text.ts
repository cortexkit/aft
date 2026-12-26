/**
 * The question before an agent types text into a running terminal.
 *
 * A shell in a terminal runs what is typed into it, and the host doesn't see
 * these commands. Its rules for shell commands can't be checked against the
 * typed text either: a command can be spread over several writes, or be read
 * by a program in the terminal. So when the host has a "deny" or "ask" rule
 * for shell commands, a person has to allow each text.
 *
 * The request uses the action for shell commands and one resource,
 * `bash_write <task ID> <text>`. A rule for a shell command, or an answer
 * saved for one, doesn't match it. The answer "always" saves
 * `bash_write <task ID> *`, which covers one terminal and no shell command.
 */

import type { ToolContext } from "@opencode-ai/plugin";
import { classifyPermissionError, permissionRuleDenial, runAsk } from "../tools/permissions.js";
import type { PluginContext } from "../types.js";
import { hostRule, hostRuleSetsRestrictBash, v1HostPermissionRuleSets } from "./bash-policy.js";
import {
  TERMINAL_TEXT_RESOURCE,
  tagTerminalText,
  terminalTextHasOwnRule,
} from "./terminal-text-request.js";

export const TERMINAL_TEXT_NOT_ASKABLE =
  'permission_denied: this session has permission rules for bash commands, and OpenCode 1 can\'t ask the person about text for a terminal, because another rule allows it. Nothing was sent. Run the command with bash instead, or ask the person to add the rule `"bash_write *": "ask"` under `permission.bash` in the OpenCode config.';

export const TERMINAL_TEXT_NEEDS_STRING =
  'permission_denied: OpenCode 1 can\'t show a list in its permission question. Nothing was sent. Send the text as one string, such as "print(1)\\n", so that the person can see it. A list that has only keys needs no question.';

/** Characters that don't show, or change how the text around them shows. */
const HIDDEN_CHARACTERS = /[\p{Cc}\p{Cf}]/gu;

/** `text` with each hidden character except a line end written as its code. */
export function visible(text: string): string {
  return text.replace(HIDDEN_CHARACTERS, (character) =>
    character === "\n"
      ? character
      : `\\u{${(character.codePointAt(0) as number).toString(16).padStart(4, "0")}}`,
  );
}

function namedKey(item: unknown): string | undefined {
  if (typeof item !== "object" || item === null || !("key" in item)) return undefined;
  return typeof item.key === "string" ? item.key : undefined;
}

/**
 * The text of a `bash_write` input as a person reads it in the question, with
 * keys as `<enter>`. Undefined when it has no text: only named keys and
 * control characters.
 */
export function terminalText(input: unknown): string | undefined {
  const items = Array.isArray(input) ? input : [input];
  let hasText = false;
  const shown = items.map((item) => {
    const key = namedKey(item);
    if (key !== undefined) return `<${visible(key)}>`;
    const text = typeof item === "string" ? item : (JSON.stringify(item) ?? "");
    hasText ||= /\P{Cc}/u.test(text);
    return visible(text);
  });
  return hasText ? shown.join("") : undefined;
}

/** Resolves when the text can be sent. A denial, or a question that can't be asked, throws. */
export async function askForTerminalText(
  ctx: PluginContext,
  context: ToolContext & { hostVersion?: 2 },
  taskId: string,
  input: unknown,
): Promise<void> {
  const text = terminalText(input);
  if (text === undefined) return;
  const resource = `${TERMINAL_TEXT_RESOURCE}${taskId} ${text}`;
  const request = {
    permission: "bash",
    patterns: [resource],
    // The host reads `*` in a saved pattern as a wildcard.
    always: /^[\w-]+$/.test(taskId) ? [`${TERMINAL_TEXT_RESOURCE}${taskId} *`] : [],
    metadata: {},
  };
  if (context.hostVersion === 2) {
    // `requestPermission` reads the host's rules and decides if a question is needed.
    await runAsk(context.ask(tagTerminalText(request)));
    return;
  }

  const rules = await v1HostPermissionRuleSets(ctx.client, context);
  if (rules && !hostRuleSetsRestrictBash(rules, 1)) return;
  if (Array.isArray(input)) throw new Error(TERMINAL_TEXT_NEEDS_STRING);
  // OpenCode 1 has no hook that turns "allow" into a question. A general
  // rule, such as `"*": "allow"`, would let the text pass without one.
  const rule = rules && hostRule([...rules.agent, ...rules.session], "bash", resource);
  if (rule?.effect === "allow" && !terminalTextHasOwnRule(rule)) {
    throw new Error(TERMINAL_TEXT_NOT_ASKABLE);
  }
  try {
    await runAsk(context.ask(request));
  } catch (error) {
    const failure = classifyPermissionError(error);
    throw new Error(
      failure.kind === "rule_denied" ? permissionRuleDenial("bash") : failure.message,
    );
  }
}
