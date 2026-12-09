import { hostWildcardMatches } from "@cortexkit/aft-bridge";
import type { PluginContext } from "../types.js";

/** An unrecognized row is not evidence that the policy is allow-only. */
export function hasBashRestrictions(rows: unknown, version: 1 | 2): boolean | undefined {
  if (!Array.isArray(rows)) return undefined;
  let restricted = false;
  for (const row of rows) {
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
    if (
      effect !== "allow" &&
      (hostWildcardMatches("bash", action) || hostWildcardMatches("shell", action))
    ) {
      restricted = true;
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
