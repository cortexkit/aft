import { hostWildcardMatches } from "@cortexkit/aft-bridge";
import type { PluginContext } from "../types.js";

/**
 * Check one ruleset at a time: OpenCode's recorded responses do not establish
 * which ruleset wins when agent and session rules conflict.
 */
export function hasBashRestrictions(rows: unknown, version: 1 | 2): boolean | undefined {
  if (!Array.isArray(rows)) return undefined;
  const [nativeName, legacyName] = version === 1 ? ["bash", "shell"] : ["shell", "bash"];
  const allowed = new Set<string>();
  let restricted = false;
  for (let i = rows.length - 1; i >= 0; i--) {
    const row: unknown = rows[i];
    // Keep validating after finding a restriction: an unknown row makes the ruleset unreliable.
    if (typeof row !== "object" || row === null) return undefined;
    const rule = row as Record<string, unknown>;
    const action = version === 2 ? rule.action : rule.permission;
    const resource = version === 2 ? rule.resource : rule.pattern;
    const effect = version === 2 ? rule.effect : rule.action;
    if (
      typeof action !== "string" ||
      typeof resource !== "string" ||
      (effect !== "allow" && effect !== "deny" && effect !== "ask")
    ) {
      return undefined;
    }
    const matchesNative = hostWildcardMatches(nativeName, action);
    const matchesLegacy = hostWildcardMatches(legacyName, action);
    if (effect === "allow") {
      // Matching both probes requires a free `*`: the empty string rules out
      // required characters, and "x" rules out just the host's optional ` *` suffix.
      if (hostWildcardMatches("", resource) && hostWildcardMatches("x", resource)) {
        if (matchesNative) allowed.add(nativeName);
        if (matchesLegacy) allowed.add(legacyName);
      }
    } else {
      // A wildcard deny belongs to the native action. An explicit legacy
      // restriction still counts, but only an allow for that name clears it.
      const name = matchesNative ? nativeName : matchesLegacy ? legacyName : undefined;
      if (name !== undefined && !allowed.has(name)) restricted = true;
    }
  }
  return restricted;
}

export async function v1BashRestrictions(
  client: PluginContext["client"],
  context: { sessionID?: string; agent?: string; directory?: string },
): Promise<boolean | undefined> {
  if (!context.sessionID || !client?.session?.get || !client.app?.agents) return undefined;
  const signal = AbortSignal.timeout(1_000);
  try {
    // The V1 server publishes these configured rows through its session and
    // agent endpoints. Older clients also have these methods, but their
    // responses may lack the rows or use a legacy shape.
    const result = await client.session.get({
      path: { id: context.sessionID },
      query: context.directory ? { directory: context.directory } : undefined,
      signal,
    });
    const session = result.data as
      | { id?: string; directory?: string; agent?: string; permission?: unknown }
      | undefined;
    if (session?.id !== context.sessionID || !session.directory) return undefined;
    const agentName = context.agent ?? session.agent;
    if (!agentName) return undefined;
    const { data } = await client.app.agents({ query: { directory: session.directory }, signal });
    const agent = Array.isArray(data) ? data.find((row) => row?.name === agentName) : undefined;
    if (!agent) return undefined;
    const fromAgent = hasBashRestrictions(agent.permission, 1);
    const fromSession = hasBashRestrictions(
      session.permission === undefined ? [] : session.permission,
      1,
    );
    return fromAgent === undefined || fromSession === undefined
      ? undefined
      : fromAgent || fromSession;
  } catch {
    return undefined;
  }
}
