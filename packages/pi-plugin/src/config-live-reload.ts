/**
 * Live reload of the plugin's own copy of the AFT config (`ctx.config`) when
 * `~/.config/cortexkit/aft.jsonc` or `<project>/.cortexkit/aft.jsonc` changes,
 * or the legacy project file that is read while the shared one does not exist.
 * Used by the Pi extension. The engine applies its own keys from the same
 * files separately.
 */

import {
  aftLiveConfigKeys,
  aftLiveSecurityKeys,
  formatConfigParseErrorMessage,
  type LiveConfigLoad,
  type LiveConfigReload,
  projectConfigReadPaths,
  projectConfigText,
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
export const PI_LIVE_CONFIG_KEYS = aftLiveConfigKeys<AftConfig>(
  (config) =>
    resolveBashConfig(config) as ReturnType<typeof resolveBashConfig> & Record<string, unknown>,
);

/**
 * Load both config files for a live reload. A parse failure, a setting whose
 * value does not validate, or a rejected key is an error here, not a default:
 * the reload then keeps the last valid config. (Loading at host startup keeps
 * the valid part of such a file instead.)
 */
export function loadPiConfigForLiveReload(directory: string): LiveConfigLoad<AftConfig> {
  try {
    const config = loadAftConfig(directory);
    const [failure] = getConfigLoadErrors();
    if (failure) {
      return { ok: false, message: formatConfigParseErrorMessage(failure.path, failure.message) };
    }
    const [invalid] = getConfigValidationErrors();
    if (invalid) {
      return {
        ok: false,
        message: `AFT config at ${invalid.path} has an invalid setting: ${invalid.message}`,
      };
    }
    const texts = Object.fromEntries(getConfigLoadTexts());
    return {
      ok: true,
      config,
      sources: [...getConfigLoadSources()],
      projectText: projectConfigText(directory, texts),
      texts,
    };
  } catch (err) {
    return { ok: false, message: err instanceof Error ? err.message : String(err) };
  }
}

export interface PiLiveConfigReloadOptions {
  /** The directory whose project config applies. */
  directory: string;
  /** The config files the startup load read (the bootstrap result's `sources`). */
  initialSources: readonly string[];
  /** Their texts (the bootstrap result's `sourceTexts`). */
  initialSourceTexts?: Readonly<Record<string, string>>;
  getConfig(): AftConfig;
  setConfig(config: AftConfig): void;
  /** Replace host-captured read schemas after the revision-read gate changes. */
  refreshRevisionReadTools?(): void;
  /** Show a config error to the user. */
  notify(message: string): void;
  /** Tests drive `reload()` directly instead of watching. */
  watch?: boolean;
}

/** Keep `ctx.config` current for the live keys while the host runs. */
export function startPiLiveConfigReload(options: PiLiveConfigReloadOptions): LiveConfigReload {
  const { userConfigPath, projectConfigPath } = resolveCortexKitConfigPaths(options.directory);
  return startLiveConfigReload<AftConfig>({
    paths: [userConfigPath, projectConfigPath],
    projectPath: projectConfigPath,
    projectReadPaths: projectConfigReadPaths(options.directory),
    load: () => loadPiConfigForLiveReload(options.directory),
    initialSources: options.initialSources,
    initialProjectText: projectConfigText(options.directory, options.initialSourceTexts ?? {}),
    initialTexts: options.initialSourceTexts,
    securityKeys: aftLiveSecurityKeys(PI_LIVE_CONFIG_KEYS),
    keys: PI_LIVE_CONFIG_KEYS,
    getConfig: options.getConfig,
    setConfig: (next) => {
      const revisionReadsChanged = options.getConfig().revision_reads !== next.revision_reads;
      options.setConfig(next);
      if (revisionReadsChanged) options.refreshRevisionReadTools?.();
    },
    log: (message) => log(`${message} (${options.directory})`),
    reportError: (message) => {
      error(message);
      options.notify(message);
    },
    watch: options.watch,
  });
}
