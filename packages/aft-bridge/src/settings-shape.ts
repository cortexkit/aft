type ConfigObject = Record<string, unknown>;

export const OUTSIDE_PROJECT_VALUES = ["allow", "ask_to_change", "ask", "refuse"] as const;
export type OutsideProject = (typeof OUTSIDE_PROJECT_VALUES)[number];
export const DEFAULT_OUTSIDE_PROJECT: OutsideProject = "ask_to_change";
export const USER_ONLY_CONFIG_REASON =
  "security: this setting only honors user-level config and project values are ignored";
const TOP_LEVEL_ONLY_CONFIG_REASON =
  "This setting must be at the top level of the user settings file.";

/** Values of `approvals.card_check` that a file may still have. AFT ignores the setting. */
export const CARD_CHECK_VALUES = ["tap", "tap_and_check"] as const;

export const SANDBOX_ESCAPE_VALUES = ["allow", "ask"] as const;
export type SandboxEscape = (typeof SANDBOX_ESCAPE_VALUES)[number];
export const DEFAULT_SANDBOX_ESCAPE: SandboxEscape = "ask";

export function resolveSandboxEscape(sandbox?: { escape?: SandboxEscape }): SandboxEscape {
  return sandbox?.escape ?? DEFAULT_SANDBOX_ESCAPE;
}

/** Strip the escape setting without dropping the sandbox override's other fields. */
export function dropSandboxEscapeOverride(
  sandbox: { escape?: SandboxEscape } | undefined,
  tier: "project" | "user_harness",
): string | undefined {
  if (sandbox?.escape === undefined) return undefined;
  delete sandbox.escape;
  return tier === "user_harness" ? TOP_LEVEL_ONLY_CONFIG_REASON : USER_ONLY_CONFIG_REASON;
}

export type SandboxPrograms = Record<string, "ask" | "inside">;

const PRIVILEGED_PROGRAMS = new Set(["sudo", "su", "doas", "pkexec"]);

export function isSandboxPrograms(value: unknown): value is SandboxPrograms {
  const programs = object(value);
  if (!programs) return false;
  const entries = Object.entries(programs);
  return (
    entries.length <= 200 &&
    entries.every(
      ([name, policy]) =>
        name.length >= 1 &&
        name.length <= 64 &&
        !/[^A-Za-z0-9._+-]/.test(name) &&
        (policy === "ask" || policy === "inside"),
    )
  );
}

export function resolveSandboxPrograms(programs: SandboxPrograms): SandboxPrograms {
  return Object.fromEntries(
    Object.entries(programs).filter(
      ([name, policy]) => policy !== "inside" || !PRIVILEGED_PROGRAMS.has(name),
    ),
  );
}

/** Discard ignored tiers before validation so they cannot reject the user's configuration. */
export function dropSandboxProgramsOverrides(config: ConfigObject, tier: "user" | "project"): void {
  const remove = (block: ConfigObject | undefined) => {
    const sandbox = object(block?.sandbox);
    if (sandbox) delete sandbox.programs;
  };
  if (tier === "project") remove(config);
  for (const block of Object.values(object(config.harnesses) ?? {})) remove(object(block));
}

export const PROJECT_FILTERS_VALUES = ["always", "trusted_only"] as const;
export type ProjectFilters = (typeof PROJECT_FILTERS_VALUES)[number];
export const DEFAULT_PROJECT_FILTERS: ProjectFilters = "trusted_only";

/** Strip the filter policy from a copied override before merging its other bash fields. */
export function dropProjectFiltersOverride(
  bash: { project_filters?: ProjectFilters },
  tier: "user" | "project",
): string | undefined {
  if (bash.project_filters === undefined) return undefined;
  delete bash.project_filters;
  return tier === "user" ? TOP_LEVEL_ONLY_CONFIG_REASON : USER_ONLY_CONFIG_REASON;
}

export function isOutsideProject(value: unknown): value is OutsideProject {
  return OUTSIDE_PROJECT_VALUES.some((mode) => mode === value);
}

export function outsideProjectRank(value: unknown): number {
  return OUTSIDE_PROJECT_VALUES.indexOf(isOutsideProject(value) ? value : DEFAULT_OUTSIDE_PROJECT);
}

export function mergeHarnessFileAccess(
  base: { outside_project?: OutsideProject } | undefined,
  override: { outside_project?: OutsideProject } | undefined,
): { outside_project?: OutsideProject } | undefined {
  return override?.outside_project !== undefined ? override : base;
}

function object(value: unknown): ConfigObject | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as ConfigObject)
    : undefined;
}

/**
 * Read the off signal in a user document for the plugin's resolved config view.
 * Invalid sections still go through normal validation and are not restored;
 * only an explicit off or an unusable switch survives that validation. Native
 * AFT applies the history policy using the original user settings.
 */
export function userConfigTurnsHistoryOff(input: unknown, harness: string): boolean {
  const config = object(input);
  const host = object(object(config?.harnesses)?.[harness]);
  const isOff = (value: unknown) => {
    if (value === undefined) return false;
    const backup = object(value);
    return backup === undefined || (Object.hasOwn(backup, "enabled") && backup.enabled !== true);
  };
  return isOff(config?.backup) || isOff(host?.backup);
}

export type CacheDirChoice =
  | { kind: "default" }
  | { kind: "main_disk" }
  | { kind: "dir"; path: string };

export function isCacheDirChoice(value: unknown): value is CacheDirChoice {
  const choice = object(value);
  if (!choice) return false;
  const keys = Object.keys(choice);
  if (choice.kind === "dir") {
    return (
      keys.length === 2 &&
      Object.hasOwn(choice, "kind") &&
      Object.hasOwn(choice, "path") &&
      typeof choice.path === "string"
    );
  }
  return (
    (choice.kind === "default" || choice.kind === "main_disk") &&
    keys.length === 1 &&
    Object.hasOwn(choice, "kind")
  );
}

export function hasMalformedCacheDirChoice(input: unknown): boolean {
  const config = object(input);
  if (!config) return false;
  const malformed = (block: ConfigObject | undefined) => {
    const choice = object(block?.storage)?.cache_dir;
    return object(choice) !== undefined && !isCacheDirChoice(choice);
  };
  return (
    malformed(config) ||
    Object.values(object(config.harnesses) ?? {}).some((block) => malformed(object(block)))
  );
}

// Keep the compatibility translation in step with Rust's feature_config/settings_shape.rs.
export function translateSettingsShape(
  block: ConfigObject,
  tier: "user" | "project",
  isBase: boolean,
): string[] {
  const notices: string[] = [];
  if (typeof block.bash === "boolean") {
    const projectTrue = block.bash && tier === "project";
    block.bash = block.bash
      ? {
          ...(projectTrue ? {} : { enabled: true }),
          rewrite: true,
          compress: true,
          background: true,
        }
      : { enabled: false, rewrite: false, compress: false, background: false };
    notices.push(
      projectTrue
        ? "bash boolean → bash.rewrite, bash.compress and bash.background"
        : "bash boolean → bash.enabled",
    );
  }
  const lsp = object(block.lsp);
  if (lsp?.idle_minutes === "never") {
    if (!Object.hasOwn(lsp, "idle_shutdown")) lsp.idle_shutdown = false;
    delete lsp.idle_minutes;
    notices.push('lsp.idle_minutes "never" → lsp.idle_shutdown');
  }
  const servers = object(lsp?.servers);
  for (const server of Object.values(servers ?? {})) {
    const settings = object(server);
    const value = settings?.initialization_options;
    if (settings && value !== undefined && value !== null && typeof value !== "string") {
      settings.initialization_options = JSON.stringify(value);
      notices.push("lsp.servers.<name>.initialization_options → JSON text");
    }
  }
  const storage = object(block.storage);
  if (storage?.cache_dir === null && isBase && tier === "user") {
    storage.cache_dir = { kind: "main_disk" };
    notices.push("storage.cache_dir null → storage.cache_dir main_disk");
  } else if (typeof storage?.cache_dir === "string") {
    storage.cache_dir = { kind: "dir", path: storage.cache_dir };
    notices.push("storage.cache_dir string → storage.cache_dir dir");
  }
  const duplicates = object(object(block.inspect)?.duplicates);
  if (duplicates && Array.isArray(duplicates.expected_mirrors)) {
    let changed = false;
    const mirrors = (duplicates.expected_mirrors as unknown[]).map((entry) => {
      if (Array.isArray(entry) && entry.length === 2) {
        const [source, mirror] = entry;
        if (typeof source === "string" && typeof mirror === "string") {
          changed = true;
          return { source, mirror };
        }
      }
      return entry;
    });
    if (changed) {
      duplicates.expected_mirrors = mirrors;
      notices.push("inspect.duplicates.expected_mirrors pairs → source and mirror objects");
    }
  }
  return notices;
}

export function nullSettingPath(value: unknown, path: string[] = []): string | undefined {
  if (value === null) {
    // The project-base legacy opt-out was accepted but ignored.
    return path.length === 2 && path[0] === "storage" && path[1] === "cache_dir"
      ? undefined
      : path.join(".");
  }
  if (typeof value !== "object") return undefined;
  for (const key of Object.keys(value).sort()) {
    const invalid = nullSettingPath((value as ConfigObject)[key], [...path, key]);
    if (invalid !== undefined) return invalid;
  }
  return undefined;
}
