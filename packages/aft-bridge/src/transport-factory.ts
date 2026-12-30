/**
 * The SINGLE injection point that selects AFT's transport: standalone NDJSON
 * (spawn the `aft` binary, today's default) or the Subconscious daemon (talk to
 * AFT as a supervised module). Both plugins call this one factory so the choice
 * lives in exactly one place and everything downstream (tool registration,
 * hoisting, permission UI, sidebar) stays transport-agnostic behind the shared
 * {@link AftTransportPool} interface.
 *
 * Selection is by the USER-tier `subc.connection_file` config key (a project
 * config can never set it — enforced in each plugin's config loader). Present +
 * the file exists ⇒ subc; absent/empty ⇒ standalone (the default). Present but
 * the file is MISSING ⇒ FAIL LOUD (throw) — never a silent downgrade to
 * standalone, which would split-brain a user who meant to run under the daemon.
 */

import { existsSync } from "node:fs";

import type { ConsumerIdentity } from "@cortexkit/subc-client";

import {
  formatSubcConnectionMissingMessage,
  resolveSubcConnectionFilePath,
} from "./config-error.js";
import {
  type CanonicalRootPath,
  type ConcretePoolId,
  getLifecycleRegistry,
  type LifecycleRegistry,
} from "./lifecycle-registry.js";
import { type AftPluginRetiredError, standaloneAfterRetirementError } from "./plugin-retirement.js";
import { BridgePool, type PoolOptions } from "./pool.js";
import { RevivableTransportPool } from "./revivable-transport.js";
import { type BgNudgeRef, SubcTransportPool } from "./subc-transport.js";
import type { AftTransportPool } from "./transport.js";

export interface AftTransportFactoryOptions {
  /** Harness identity ("opencode" | "pi"). Carried in every subc BindIdentity. */
  harness: string;
  /**
   * Standalone path: resolved `aft` binary. Null when `subcConnectionFile` is
   * set: the subc daemon runs its own binary, so the plugin does not resolve
   * one. A null path with no subc connection is a caller bug and throws.
   */
  binaryPath: string | null;
  /** Standalone path: pool/bridge options (callbacks, timeouts, project loader). */
  poolOptions: PoolOptions;
  /** Standalone path: global configure overrides baked into every bridge. */
  configOverrides: Record<string, unknown>;
  /**
   * USER-tier `subc.connection_file` (already stripped of any project override).
   * Present + existing ⇒ subc transport; absent/empty ⇒ standalone. Tilde and
   * relative paths are resolved against the user's home directory.
   */
  subcConnectionFile?: string;
  /** Use the host's normal standalone resolution only after confirmed retirement. */
  pluginRetirement?: {
    resolveBinary(): Promise<string | null>;
    notify(): void;
  };
  /** Test/in-process override for route principal identity. Production leaves this undefined. */
  subcConsumerIdentity?: ConsumerIdentity | null;
  /**
   * User-tier `subc.client_reaper`. The value is captured in each concrete
   * registration and is never mutated in place. Omitted means the merge default
   * is off; a production candidate may opt in by passing true explicitly.
   */
  subcClientReaper?: boolean;
  /** Optional registry override for tests; production uses this module's shared lifecycle registry. */
  lifecycleRegistry?: LifecycleRegistry;
  /**
   * Synchronous filesystem-demand seam used by lifecycle-enabled getBridge calls.
   * Production defaults to checking that the canonical root exists.
   */
  subcLifecycleDemandCheck?: (
    root: CanonicalRootPath,
    poolId: ConcretePoolId,
  ) => boolean | { readonly exists?: boolean };
  /**
   * Subc path: idle bg-completion wake handler (a `{op:"bg_events"}` nudge). The
   * handler MUST force a drain (the nudge is payload-less). Ignored standalone.
   */
  onBgEventsNudge?: (projectRoot: string, session: string) => void;
  /** Subc path: idle bg-completion wake handler with complete root provenance. */
  onBgEventsNudgeRef?: (ref: BgNudgeRef) => void;
}

// This expansion becomes `subc_transport::connection_file::discover(explicit)`
// when the shared transport callable reaches TypeScript. It will replace this
// configured-only path with: explicit (exclusive); non-empty
// SUBC_CONNECTION_FILE (exclusive); non-empty XDG_RUNTIME_DIR plus
// `subc-connection.json`; non-empty HOME plus
// `.local/share/cortexkit/run/subc-connection.json`; user-scoped temp file.
// Keep the explicit path: on its own the search also looks in the temp folder,
// where another account can put a file first.
// Last re-derived 2026-09-06 against subconscious
// d5e09914b0791a66f2a5a00a9bb3422860ade95e: compare ordered guards with
// `subc-transport/src/connection_file.rs::discovery_candidates_with_environment`
// and resolve `CONNECTION_FILE_NAME` and `PROD_CONNECTION_RELATIVE_PATH`.
function resolveConnectionFilePath(raw: string): string {
  return resolveSubcConnectionFilePath(raw);
}

const SUBC_CLIENT_REAPER_PROCESS_KEY = "subc_client_reaper";

const retirementKey = Symbol.for("@cortexkit/aft-bridge/retired-service-connections");
type RetirementHost = typeof globalThis & { [retirementKey]?: Map<string, AftPluginRetiredError> };

interface RetirementHooks {
  /** A Location must acquire its usual shared standalone owner, not a private pool. */
  acquireStandalone?: (opts: AftTransportFactoryOptions) => Promise<AftTransportPool>;
}

function booleanOption(value: unknown): boolean | undefined {
  return typeof value === "boolean" ? value : undefined;
}

/**
 * Construct the transport pool for this plugin process. Async because the subc
 * presence check stats the connection file. Returns a pool satisfying
 * {@link AftTransportPool} either way; the caller's downstream code does not
 * branch on which. The returned ownership layer replaces a terminal subc or
 * standalone instance when a later tool call arrives after host teardown.
 */
export async function createAftTransportPool(
  opts: AftTransportFactoryOptions,
  hooks: RetirementHooks = {},
): Promise<AftTransportPool> {
  let binaryPath = opts.binaryPath;
  const configuredReaper = booleanOption(opts.configOverrides[SUBC_CLIENT_REAPER_PROCESS_KEY]);
  const configuredCamelCaseReaper = booleanOption(opts.configOverrides.subcClientReaper);
  const reapingEnabled =
    opts.subcClientReaper ?? configuredReaper ?? configuredCamelCaseReaper ?? false;
  const configOverrides = { ...opts.configOverrides };
  delete configOverrides[SUBC_CLIENT_REAPER_PROCESS_KEY];
  delete configOverrides.subcClientReaper;
  const concreteOptions = { ...opts, configOverrides };
  const lifecycleRegistry = opts.lifecycleRegistry ?? getLifecycleRegistry();
  let wrapper: RevivableTransportPool | null = null;
  const file = opts.subcConnectionFile?.trim();
  const support = file ? opts.pluginRetirement : undefined;
  const connectionKey = file ? JSON.stringify([opts.harness, resolveConnectionFilePath(file)]) : "";
  const retirements = ((globalThis as RetirementHost)[retirementKey] ??= new Map());
  let retirement = support ? retirements.get(connectionKey) : undefined;

  const createPool = async (): Promise<AftTransportPool> => {
    if (!support || !retirement) {
      return createConcreteAftTransportPool(
        { ...concreteOptions, binaryPath },
        support
          ? (error) => {
              retirement = error;
              retirements.set(connectionKey, error);
              wrapper?.retireActivePool();
              support.notify();
            }
          : undefined,
      );
    }
    try {
      binaryPath ??= await support.resolveBinary();
      if (!binaryPath) throw new Error("a compatible AFT binary was not found or downloaded");
      const standalone = { ...concreteOptions, binaryPath, subcConnectionFile: undefined };
      return await (hooks.acquireStandalone ?? createConcreteAftTransportPool)(standalone);
    } catch (error) {
      throw standaloneAfterRetirementError(retirement, error);
    }
  };

  const registerConcretePool = (pool: AftTransportPool): void => {
    if (!(pool instanceof SubcTransportPool)) return;
    const owner = wrapper;
    if (!owner) throw new Error("subc lifecycle registration requires its wrapper");
    pool.registerLifecyclePool(lifecycleRegistry, {
      reapingEnabled,
      evictOuterFacade: (root) => owner.evictInactiveFacade(root),
    });
  };

  // Construct the initial concrete pool without lifecycle participation. Create
  // the wrapper before binding its callback, then register the concrete pool only
  // after the wrapper exists so lifecycle cleanup can safely inspect it.
  const initialPool = retirement ? null : await createPool();
  const createRegisteredPool = async (): Promise<AftTransportPool> => {
    const replacement = await createPool();
    // ensureActivePool publishes a replacement only after this promise settles.
    registerConcretePool(replacement);
    return replacement;
  };
  wrapper = new RevivableTransportPool(
    initialPool,
    createRegisteredPool,
    (path) => {
      binaryPath = path;
    },
    reapingEnabled
      ? (pool, root) => {
          if (pool instanceof SubcTransportPool) pool.getBridgeForCanonicalRoot(root);
        }
      : undefined,
  );
  if (initialPool) registerConcretePool(initialPool);
  else support?.notify();
  return wrapper;
}

/**
 * The error for a configured `subc.connection_file` that does not exist, or
 * null when subc is not configured or its connection file is present. Plugins
 * call this before building a pool so a missing file puts them in the config
 * error state instead of failing initialization; the factory below applies the
 * same check.
 */
export async function subcConnectionFileError(
  subcConnectionFile: string | undefined,
): Promise<string | null> {
  const raw = subcConnectionFile?.trim();
  if (!raw) return null;
  const connectionFile = resolveConnectionFilePath(raw);
  if (await SubcTransportPool.connectionAvailable(connectionFile)) return null;
  return formatSubcConnectionMissingMessage(raw, connectionFile);
}

async function createConcreteAftTransportPool(
  opts: AftTransportFactoryOptions,
  onPluginRetired?: (error: AftPluginRetiredError) => void,
): Promise<AftTransportPool> {
  const raw = opts.subcConnectionFile?.trim();
  if (raw && raw.length > 0) {
    const connectionFile = resolveConnectionFilePath(raw);
    const missing = await subcConnectionFileError(raw);
    if (missing !== null) {
      // FAIL LOUD: the user explicitly selected subc but the daemon's connection
      // file is absent. Downgrading to standalone here would split-brain a user
      // who expects the daemon to own indexes/caches — surface the error so they
      // start the daemon or clear the config.
      throw new Error(missing);
    }
    return new SubcTransportPool({
      connectionFile,
      harness: opts.harness,
      onPluginRetired,
      consumerIdentity: opts.subcConsumerIdentity,
      onBgEventsNudge: opts.onBgEventsNudge,
      onBgEventsNudgeRef: opts.onBgEventsNudgeRef,
      lifecycleDemandCheck: opts.subcLifecycleDemandCheck ?? ((root) => existsSync(root)),
    });
  }
  if (opts.binaryPath === null) {
    throw new Error("the standalone AFT bridge needs a resolved aft binary, but none was provided");
  }
  return new BridgePool(opts.binaryPath, opts.poolOptions, opts.configOverrides);
}
