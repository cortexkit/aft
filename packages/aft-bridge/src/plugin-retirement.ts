import { SubcClient, SubcError } from "@cortexkit/subc-client";

const SERVICE_MESSAGE = "The CortexKit service now runs AFT 1.0, which this plugin can't use.";

export function pluginRetirementNotice(offerSetup: boolean): string {
  return `${SERVICE_MESSAGE} AFT goes on with its own program.${
    offerSetup ? " To move to the new version, run `ck setup --with aft`." : ""
  }`;
}

const noticeKey = Symbol.for("@cortexkit/aft-bridge/plugin-retirement-notices");
type NoticeHost = typeof globalThis & { [noticeKey]?: Set<string> };

export function notifyPluginRetirementOnce(app: string, notice: () => void): void {
  const seen = ((globalThis as NoticeHost)[noticeKey] ??= new Set());
  if (seen.has(app)) return;
  seen.add(app);
  notice();
}

/** A request rejected before dispatch can go to the plugin's program instead. */
export class AftPluginRetiredError extends Error {
  constructor(readonly serviceVersion?: string) {
    super(SERVICE_MESSAGE);
    this.name = "AftPluginRetiredError";
  }
}

export function isPluginRetiredBind(error: unknown): boolean {
  return error instanceof SubcError && error.code === "plugin_retired";
}

interface CatalogClient {
  catalogList?(moduleId?: string): Promise<unknown>;
}

/** The daemon reports the running module's version in the catalog without binding a route to it. */
async function catalogAftVersion(client: CatalogClient): Promise<string | undefined> {
  let entries: unknown;
  try {
    entries = await client.catalogList?.("aft");
  } catch {
    // Older daemons may not answer catalog.list. The bind remains authoritative.
    return undefined;
  }
  if (!Array.isArray(entries)) return undefined;
  for (const entry of entries) {
    if (entry?.module_id !== "aft") continue;
    const version: unknown = entry.module_version;
    if (
      typeof version === "string" &&
      /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.test(
        version,
      )
    ) {
      return version;
    }
  }
  return undefined;
}

export async function retiredAftVersion(client: CatalogClient): Promise<string | undefined> {
  const version = await catalogAftVersion(client);
  return version && !version.startsWith("0.") ? version : undefined;
}

/** Doctor reads the catalog, and uses just a bind when the daemon has no version. */
export async function probePluginRetirement(
  connectionFile: string,
  projectRoot: string,
  harness: string,
): Promise<boolean> {
  let client: SubcClient | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    client = await SubcClient.connect({ connectionFile, handshakeTimeoutMs: 1_000 });
    const connected = client;
    const probe = async () => {
      const version = await catalogAftVersion(connected);
      if (version) return !version.startsWith("0.");
      try {
        await connected.routeOpen(
          { kind: "tool_provider", module_id: "aft" },
          {
            project_root: projectRoot,
            harness,
            session: "default",
          },
        );
      } catch (error) {
        return isPluginRetiredBind(error);
      }
      return false;
    };
    return await Promise.race([
      probe(),
      new Promise<false>((resolve) => {
        timer = setTimeout(() => resolve(false), 2_000);
      }),
    ]);
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
    client?.close();
  }
}

export function standaloneAfterRetirementError(
  retirement: AftPluginRetiredError,
  cause: unknown,
): Error {
  const service = retirement.serviceVersion ? ` (reported ${retirement.serviceVersion})` : "";
  const reason = cause instanceof Error ? cause.message : String(cause);
  return new Error(
    `${retirement.message}${service} AFT could not start its own program: ${reason}`,
    {
      cause,
    },
  );
}
