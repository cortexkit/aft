import { hostWildcardMatches } from "@cortexkit/aft-bridge";
import type { PluginContext } from "../types.js";

export type HostRuleEffect = "allow" | "deny" | "ask";

export interface HostPermissionRule {
  action: string;
  resource: string;
  effect: HostRuleEffect;
}

export interface HostPermissionRuleSets {
  agent: HostPermissionRule[];
  session: HostPermissionRule[];
}

/** An unrecognized row is not evidence that the policy is allow-only. */
export function readHostPermissionRules(
  rows: unknown,
  version: 1 | 2,
): HostPermissionRule[] | undefined {
  if (!Array.isArray(rows)) return undefined;
  const rules: HostPermissionRule[] = [];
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
    rules.push({ action, resource, effect });
  }
  return rules;
}

export function hasBashRestrictions(rows: unknown, version: 1 | 2): boolean | undefined {
  const rules = readHostPermissionRules(rows, version);
  return rules && rulesRestrictBash(rules, version);
}

/** Whether either ruleset restricts bash. An allow only shadows rules in its own set. */
export function hostRuleSetsRestrictBash(rules: HostPermissionRuleSets, version: 1 | 2): boolean {
  return rulesRestrictBash(rules.agent, version) || rulesRestrictBash(rules.session, version);
}

function rulesRestrictBash(rules: HostPermissionRule[], version: 1 | 2): boolean {
  const [nativeName, legacyName] = version === 1 ? ["bash", "shell"] : ["shell", "bash"];
  const allowed = new Set<string>();
  for (let i = rules.length - 1; i >= 0; i--) {
    const { action, resource, effect } = rules[i];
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
      if (name !== undefined && !allowed.has(name)) return true;
    }
  }
  return false;
}

/** The rule that decides: the last match wins. */
export function hostRule(
  rules: HostPermissionRule[],
  action: string,
  resource: string,
): HostPermissionRule | undefined {
  for (let i = rules.length - 1; i >= 0; i--) {
    const rule = rules[i];
    if (hostWildcardMatches(action, rule.action) && hostWildcardMatches(resource, rule.resource)) {
      return rule;
    }
  }
  return undefined;
}

/** Return null if no rule matched, undefined if rules were unavailable. */
export function hostRuleEffect(
  rules: HostPermissionRule[] | undefined,
  action: string,
  resource: string,
): HostRuleEffect | null | undefined {
  return rules && (hostRule(rules, action, resource)?.effect ?? null);
}

export async function v1HostPermissionRules(
  client: PluginContext["client"],
  context: { sessionID?: string; agent?: string; directory?: string },
): Promise<HostPermissionRule[] | undefined> {
  const rules = await v1HostPermissionRuleSets(client, context);
  return rules && [...rules.agent, ...rules.session];
}

export async function v1HostPermissionRuleSets(
  client: PluginContext["client"],
  context: { sessionID?: string; agent?: string; directory?: string },
): Promise<HostPermissionRuleSets | undefined> {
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
    const fromAgent = readHostPermissionRules(agent.permission, 1);
    const fromSession = readHostPermissionRules(
      session.permission === undefined ? [] : session.permission,
      1,
    );
    return fromAgent && fromSession ? { agent: fromAgent, session: fromSession } : undefined;
  } catch {
    return undefined;
  }
}

export async function v1BashRestrictions(
  client: PluginContext["client"],
  context: { sessionID?: string; agent?: string; directory?: string },
): Promise<boolean | undefined> {
  const rules = await v1HostPermissionRuleSets(client, context);
  return rules && hostRuleSetsRestrictBash(rules, 1);
}
