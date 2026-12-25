/** V2 passes a Location-scoped Effect context where V1 passes an SDK client. */
export function isV2PluginContext(client: unknown): boolean {
  return (
    typeof (client as { location?: { directory?: unknown } } | null)?.location?.directory ===
    "string"
  );
}

/**
 * True for a stable OpenCode 2 release at or above 2.`minor`.`patch`, read from
 * the plugin context's `app.version`. A missing, prerelease or locally built
 * version gives false, so callers keep the behaviour that is safe on every host.
 */
export function v2HostAtLeast(client: unknown, minor: number, patch: number): boolean {
  const version = (client as { app?: { version?: unknown } } | null | undefined)?.app?.version;
  if (typeof version !== "string") return false;
  const parsed = /^2\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:\+[\w.-]+)?$/.exec(version);
  if (!parsed) return false;
  const hostMinor = Number(parsed[1]);
  return hostMinor > minor || (hostMinor === minor && Number(parsed[2]) >= patch);
}

/**
 * Since 2.3.0 OpenCode reports every turn of a subagent to its parent, so a turn
 * started by a background result is read. Before that only the first turn was.
 */
export function v2HostReportsEverySubagentTurn(client: unknown): boolean {
  return v2HostAtLeast(client, 3, 0);
}

/**
 * True for a subagent whose later turns OpenCode reports to nobody: one started
 * by an automation run, or by Code Mode's `agent()` or `agent.start()`. OpenCode
 * marks the first by its session ID and the second in its metadata. Children
 * inherit their parent's metadata, so the marker counts only for the session it names.
 */
export function v2SubagentIsUnreported(
  sessionID: string,
  session: { metadata?: Record<string, unknown> } | undefined,
): boolean {
  const marker = session?.metadata?.codemodeAgent as { childID?: unknown } | null | undefined;
  return sessionID.startsWith("ses_aut_") || marker?.childID === sessionID;
}
