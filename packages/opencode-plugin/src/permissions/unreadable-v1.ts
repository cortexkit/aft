/**
 * The question about a shell command that AFT cannot read, on OpenCode 1.
 *
 * A denied command can hide in such a command, so when the host has a "deny"
 * or "ask" rule for shell commands, a person has to allow it. OpenCode 1 has
 * no hook that turns "allow" into a question: a general rule, such as
 * `"*": "allow"`, answers first. So the request has a resource of its own,
 * `unreadable <command>`, as text for a terminal has (`terminal-text.ts`). A
 * person can write a rule for it, and without one, AFT refuses the command
 * when another rule would allow it.
 */

import { BashPermissionLoopError } from "@cortexkit/aft-bridge";
import type { PluginContext } from "../types.js";
import { hostRule, hostRuleSetsRestrictBash, v1HostPermissionRuleSets } from "./bash-policy.js";
import { visible } from "./terminal-text.js";

const UNREADABLE_RESOURCE = "unreadable ";

/** What the agent reads when OpenCode 1 cannot ask. `part` is missing when AFT cannot name one. */
export function unreadableNotAskable(part: string | undefined): string {
  const [cannotRead, rewrite] = part
    ? [
        `AFT can't read this part of the command: \`${part}\`.`,
        "Write the command without that part",
      ]
    : ["AFT can't read this command.", "Write it in a simpler way"];
  return (
    `permission_denied: The command was not run. ${cannotRead} This session has permission rules ` +
    "for bash commands, and OpenCode 1 can't ask the person about this one, because another rule " +
    `allows it. ${rewrite}, or ask the person to add the rule \`"unreadable *": "ask"\` (or ` +
    '`"allow"`) as the last one under `permission.bash` in the OpenCode config.'
  );
}

/**
 * The resource to ask about, or undefined when no rule restricts shell
 * commands. Throws when a question is needed and OpenCode 1 cannot ask it.
 */
export async function v1UnreadableResource(
  client: PluginContext["client"],
  context: { sessionID?: string; agent?: string; directory?: string },
  command: string,
  part: string | undefined,
): Promise<string | undefined> {
  const rules = await v1HostPermissionRuleSets(client, context);
  if (rules && !hostRuleSetsRestrictBash(rules, 1)) return undefined;
  const resource = `${UNREADABLE_RESOURCE}${visible(command)}`;
  const rule = rules && hostRule([...rules.agent, ...rules.session], "bash", resource);
  if (rule?.effect === "allow" && !rule.resource.startsWith(UNREADABLE_RESOURCE.trim())) {
    throw new BashPermissionLoopError(unreadableNotAskable(part));
  }
  return resource;
}
