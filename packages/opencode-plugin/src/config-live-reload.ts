/**
 * Live reload of the plugin's own copy of the AFT config (`ctx.config`) when
 * `~/.config/cortexkit/aft.jsonc` or `<project>/.cortexkit/aft.jsonc` changes.
 * Shared by the OpenCode 1 plugin and the OpenCode 2 server entry. The engine
 * applies its own keys from the same files separately.
 */

import {
  aftLiveConfigKeys,
  aftLiveSecurityKeys,
  type LiveConfigLoad,
  type LiveConfigReload,
  projectLiveConfigLoad,
  resolveCortexKitConfigPaths,
  startLiveConfigReload,
} from "@cortexkit/aft-bridge";

import {
  type AftConfig,
  getConfigLoadErrors,
  getConfigLoadSources,
  getConfigLoadTexts,
  getConfigValidationErrors,
  loadAftConfig,
  resolveBashConfig,
} from "./config.js";
import { error, log } from "./logger.js";

/** The live keys, read through this host's bash resolution. */
export const OPENCODE_LIVE_CONFIG_KEYS = aftLiveConfigKeys<AftConfig>(
  (config) =>
    resolveBashConfig(config) as ReturnType<typeof resolveBashConfig> & Record<string, unknown>,
);

export function loadOpenCodeConfigForLiveReload(directory: string): LiveConfigLoad<AftConfig> {
  try {
    const config = loadAftConfig(directory);
    return projectLiveConfigLoad({
      config,
      directory,
      parseErrors: getConfigLoadErrors(),
      validationErrors: getConfigValidationErrors(),
      sources: getConfigLoadSources(),
      texts: getConfigLoadTexts(),
    });
  } catch (err) {
    return { ok: false, message: err instanceof Error ? err.message : String(err) };
  }
}

export interface OpenCodeLiveConfigReloadOptions {
  /** The directory whose project config applies. */
  directory: string;
  /** The config files the startup load read (the bootstrap result's `sources`). */
  initialSources: readonly string[];
  /** Their texts (the bootstrap result's `sourceTexts`). */
  initialSourceTexts?: Readonly<Record<string, string>>;
  getConfig(): AftConfig;
  setConfig(config: AftConfig): void;
  /** Show a config error to the user. */
  notify(message: string): void;
  /** Tests drive `reload()` directly instead of watching. */
  watch?: boolean;
}

/** Keep `ctx.config` current for the live keys while the host runs. */
export function startOpenCodeLiveConfigReload(
  options: OpenCodeLiveConfigReloadOptions,
): LiveConfigReload {
  const { userConfigPath, projectConfigPath } = resolveCortexKitConfigPaths(options.directory);
  return startLiveConfigReload<AftConfig>({
    paths: [userConfigPath, projectConfigPath],
    projectPath: projectConfigPath,
    load: () => loadOpenCodeConfigForLiveReload(options.directory),
    initialSources: options.initialSources,
    initialProjectText: options.initialSourceTexts?.[projectConfigPath] ?? null,
    initialTexts: options.initialSourceTexts,
    securityKeys: aftLiveSecurityKeys(OPENCODE_LIVE_CONFIG_KEYS),
    keys: OPENCODE_LIVE_CONFIG_KEYS,
    getConfig: options.getConfig,
    setConfig: options.setConfig,
    log: (message) => log(`${message} (${options.directory})`),
    reportError: (message) => {
      error(message);
      options.notify(message);
    },
    watch: options.watch,
  });
}
