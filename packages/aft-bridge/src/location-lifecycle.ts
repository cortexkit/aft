import { randomUUID } from "node:crypto";
import { log } from "./active-logger.js";
import { BridgeTransportUnavailableError, type VersionMismatchCallback } from "./bridge.js";
import type { BridgeToolCallRuntime } from "./pool.js";
import { canonicalizeProjectRoot } from "./project-identity.js";
import type {
  AftProjectTransport,
  AftTransportPool,
  EditRegistration,
  ToolCallArguments,
  ToolCallOptions,
  ToolCallResult,
} from "./transport.js";
import { type AftTransportFactoryOptions, createAftTransportPool } from "./transport-factory.js";

const LIFECYCLE_STATE: unique symbol = Symbol.for(
  "@cortexkit/aft-bridge/location-lifecycle/v1",
) as never;
const STANDALONE_REGISTRY: unique symbol = Symbol.for(
  "@cortexkit/aft-bridge/standalone-owners",
) as never;
const RELEASE_LOCATION: unique symbol = Symbol.for(
  "@cortexkit/aft-bridge/location-release/v1",
) as never;
const OWNER_LOCK = "process-global-owner";
/** How long a closing Location's goodbye to its engine may stay unanswered. */
const RELEASE_REGISTRATION_TIMEOUT_MS = 5_000;

type TransportMode = "standalone" | "subc";
type PoolFactory = typeof createAftTransportPool;

export interface AcquireBridgeDependencies {
  /** Construction seam for lifecycle tests. Production always uses createAftTransportPool. */
  createPool?: PoolFactory;
}

export interface BridgeLifecycleTopology {
  /** Live standalone daemon processes held by this JavaScript process. */
  daemonProcesses: number;
  /** Location-scoped routes. A route exists for every acquired Location lease. */
  routes: number;
  /** Plugin-owned subc clients. The externally supervised daemon is not included. */
  subcClients: number;
  /** All currently acquired V2 Location leases. */
  locations: number;
}

export interface BridgeLifecycleCensus {
  watchers: number;
  listenPorts: number;
  routes: number;
  lspChildren: number;
  daemonProcesses: number;
}

export interface BridgeLifecycleCensusOptions {
  /** Delay before sampling. Leak probes use the required 2,000 ms settle. */
  settleMs?: number;
  abortSignal?: AbortSignal;
}

interface LegacyStandaloneOwner {
  readonly pool: AftTransportPool;
  references: number;
}

interface StandaloneOwner extends LegacyStandaloneOwner {
  binaryPath: string;
  readonly identity: object;
  readonly configByRoot: Map<string, Record<string, unknown>>;
  /**
   * Each live Location's own version-mismatch handler, in acquisition order.
   * The pool is built once with the first Location's options, but that
   * handler closes over the first Location's lease, which throws once that
   * Location is released while others still use the pool. The pool therefore
   * calls a live Location's handler instead (see `acquireBridge`).
   */
  readonly versionMismatchHandlers: Map<LocationBridgeLease, VersionMismatchCallback>;
  readonly referencesByRoot: Map<string, number>;
}

interface LifecycleState {
  // An older module releases its leases only while this still points to the exact
  // owner it acquired. Leave the slot to that module; it has no binary-path key.
  standalone: LegacyStandaloneOwner | null;
  readonly subcLeases: Set<LocationBridgeLease>;
  readonly locks: Map<string, Promise<void>>;
}

interface StandaloneRegistry {
  readonly version: 1;
  current: StandaloneOwner | null;
  readonly draining: Set<StandaloneOwner>;
}

type LifecycleGlobal = typeof globalThis & {
  [LIFECYCLE_STATE]?: LifecycleState;
  [STANDALONE_REGISTRY]?: StandaloneRegistry | { version: number };
};

interface ReleasableLocationPool extends AftTransportPool {
  readonly standaloneOwner?: object;
  captureEditRegistration(hashline: boolean): EditRegistration | undefined;
  [RELEASE_LOCATION](): Promise<void>;
}

function lifecycleState(): LifecycleState {
  const host = globalThis as LifecycleGlobal;
  host[LIFECYCLE_STATE] ??= {
    standalone: null,
    subcLeases: new Set(),
    locks: new Map(),
  };
  return host[LIFECYCLE_STATE];
}

function newStandaloneRegistry(): StandaloneRegistry {
  return { version: 1, current: null, draining: new Set() };
}

let localStandaloneRegistry: StandaloneRegistry | undefined;

function standaloneRegistry(): StandaloneRegistry {
  const host = globalThis as LifecycleGlobal;
  host[STANDALONE_REGISTRY] ??= newStandaloneRegistry();
  const registry = host[STANDALONE_REGISTRY];
  if (registry.version === 1 && "draining" in registry) return registry;
  // A module that sees a shape it doesn't understand must use its own owner,
  // never replace the registry or release another module's owners.
  localStandaloneRegistry ??= newStandaloneRegistry();
  return localStandaloneRegistry;
}

function standaloneOwners(): LegacyStandaloneOwner[] {
  const { current, draining } = standaloneRegistry();
  const legacy = lifecycleState().standalone;
  return [...draining, ...(current ? [current] : []), ...(legacy ? [legacy] : [])];
}

function modeFor(options: AftTransportFactoryOptions): TransportMode {
  return options.subcConnectionFile?.trim() ? "subc" : "standalone";
}

async function withLock<T>(key: string, operation: () => Promise<T>): Promise<T> {
  const locks = lifecycleState().locks;
  const previous = locks.get(key) ?? Promise.resolve();
  let unlock!: () => void;
  const current = new Promise<void>((resolve) => {
    unlock = resolve;
  });
  const tail = previous.catch(() => undefined).then(() => current);
  locks.set(key, tail);

  await previous.catch(() => undefined);
  try {
    return await operation();
  } finally {
    unlock();
    if (locks.get(key) === tail) locks.delete(key);
  }
}

function assertLive(released: boolean): void {
  if (released) {
    throw new BridgeTransportUnavailableError(
      "AFT bridge Location lease has already been released",
    );
  }
}

/**
 * A Location receives its own idempotent lease even when it shares the standalone
 * owner. This prevents one finalizer from shutting down resources still used by a
 * sibling Location and makes duplicate host disposal harmless.
 */
class LocationBridgeLease implements ReleasableLocationPool {
  private released = false;
  private releasePromise: Promise<void> | null = null;
  private readonly lifecycleUnsubscribes = new Set<() => void>();
  private registration: EditRegistration | undefined;

  constructor(
    readonly directory: string,
    readonly mode: TransportMode,
    private readonly pool: AftTransportPool,
    private readonly releaseOwner: () => Promise<void>,
    private readonly owner?: StandaloneOwner,
    private readonly fallback?: () => LocationBridgeLease | undefined,
    private readonly inheritedRegistration?: EditRegistration,
  ) {
    this.registration = inheritedRegistration;
  }

  get standaloneOwner(): object | undefined {
    return this.owner?.identity ?? this.fallback?.()?.standaloneOwner;
  }

  getBridge(projectRoot: string): AftProjectTransport {
    assertLive(this.released);
    return this.pool.getBridge(projectRoot);
  }

  getActiveBridgeForRoot(projectRoot: string): AftProjectTransport | null {
    if (this.released) return null;
    return this.pool.getActiveBridgeForRoot(projectRoot);
  }

  subscribeBridgeActivations(listener: (canonicalRoot: string) => void): () => void {
    if (this.released || !this.pool.subscribeBridgeActivations) return () => {};
    const unsubscribe = this.pool.subscribeBridgeActivations((canonicalRoot) => {
      if (this.released) return;
      listener(canonicalRoot);
    });
    const dispose = () => {
      this.lifecycleUnsubscribes.delete(dispose);
      unsubscribe();
    };
    this.lifecycleUnsubscribes.add(dispose);
    return dispose;
  }

  subscribeBridgeEvictions(listener: (canonicalRoot: string) => void): () => void {
    if (this.released || !this.pool.subscribeBridgeEvictions) return () => {};
    const unsubscribe = this.pool.subscribeBridgeEvictions((canonicalRoot) => {
      if (this.released) return;
      listener(canonicalRoot);
    });
    const dispose = () => {
      this.lifecycleUnsubscribes.delete(dispose);
      unsubscribe();
    };
    this.lifecycleUnsubscribes.add(dispose);
    return dispose;
  }

  activeBridges(): AftProjectTransport[] {
    if (this.released) return [];
    return this.pool.activeBridges();
  }

  toolCall(
    projectRoot: string,
    runtime: BridgeToolCallRuntime,
    name: string,
    rawArgs?: ToolCallArguments,
    options?: ToolCallOptions,
  ): Promise<ToolCallResult> {
    assertLive(this.released);
    return this.pool.toolCall(projectRoot, runtime, name, rawArgs, options);
  }

  setConfigureOverride(key: string, value: unknown): void {
    assertLive(this.released);
    // The switch's replay of the subc-only edit override must not change the
    // shared engine. This Location's edit format travels on each request.
    if (key === "edit_slot_survives" && this.inheritedRegistration) return;
    this.pool.setConfigureOverride(key, value);
  }

  get editRegistration(): EditRegistration | undefined {
    return this.registration;
  }

  captureEditRegistration(hashline: boolean): EditRegistration | undefined {
    assertLive(this.released);
    const format: EditRegistration["format"] = hashline ? "hashline" : "standard";
    if (this.registration && this.registration.format !== format) {
      throw new Error(
        `This project is already registered with the ${this.registration.format} edit format, so it cannot also register the ${format} one; close and reopen it to change the format`,
      );
    }
    if (this.mode === "subc") {
      // This Location has the client to itself, so the client's one setting
      // for all its calls is already this Location's own.
      if (!this.registration) this.pool.setConfigureOverride("edit_slot_survives", hashline);
      this.registration ??= Object.freeze({ lease: randomUUID(), format });
      return this.fallback ? this.registration : undefined;
    }
    this.registration ??= Object.freeze({ lease: randomUUID(), format });
    return this.registration;
  }

  reconfigure(projectRoot: string, overrides: Record<string, unknown>): Promise<void> {
    assertLive(this.released);
    return this.pool.reconfigure(projectRoot, overrides);
  }

  replaceBinary(path: string): Promise<string> {
    assertLive(this.released);
    const replaced = this.pool.replaceBinary(path);
    const owner = this.owner;
    if (!owner) return replaced;
    return replaced.then((binaryPath) => {
      owner.binaryPath = binaryPath;
      return binaryPath;
    });
  }

  closeSession(projectRoot: string, session: string): Promise<void> {
    if (this.released) return Promise.resolve();
    return this.pool.closeSession(projectRoot, session);
  }

  isShutdown(): boolean {
    return this.released || this.pool.isShutdown();
  }

  shutdown(): Promise<void> {
    return this[RELEASE_LOCATION]();
  }

  healthBridges(): AftProjectTransport[] {
    return this.released ? [] : this.pool.activeBridges();
  }

  [RELEASE_LOCATION](): Promise<void> {
    if (this.releasePromise) return this.releasePromise;
    this.released = true;
    for (const dispose of [...this.lifecycleUnsubscribes]) dispose();
    this.lifecycleUnsubscribes.clear();
    this.releasePromise = this.releaseOwner();
    return this.releasePromise;
  }
}

/**
 * Tell a project's running engine that a Location closed, so its sessions can
 * be used by a Location with another edit format. The engine reads requests in
 * order, so nothing waits for the answer: a later Location's calls arrive
 * after this one. A process that has not started a call yet knows no sessions.
 */
function releaseEditRegistration(
  pool: AftTransportPool,
  directory: string,
  registration: EditRegistration | undefined,
): void {
  if (!registration) return;
  const bridge = pool.getActiveBridgeForRoot(directory);
  if (!bridge || bridge.getStartupState?.() === "not_started") return;
  void bridge
    .send(
      "release_edit_registration",
      { lease: registration.lease },
      { transportTimeoutMs: RELEASE_REGISTRATION_TIMEOUT_MS, keepBridgeOnTimeout: true },
    )
    .catch((err: unknown) => {
      log(
        `edit registration of ${directory} was not released: ${err instanceof Error ? err.message : String(err)}`,
      );
    });
}

/**
 * Acquire the transport resources for one host Location. A different standalone
 * path starts a new owner; existing leases keep the pool they acquired. Subc
 * Locations each own one client while the daemon remains externally supervised.
 */
export async function acquireBridge(
  locationDirectory: string,
  options: AftTransportFactoryOptions,
  dependencies: AcquireBridgeDependencies = {},
): Promise<AftTransportPool> {
  const directory = canonicalizeProjectRoot(locationDirectory);
  const createPool = dependencies.createPool ?? createAftTransportPool;
  const mode = modeFor(options);

  return withLock(directory, async () => {
    if (mode === "subc") {
      let lease!: LocationBridgeLease;
      let standalone: LocationBridgeLease | undefined;
      const canSwitch = options.pluginRetirement !== undefined;
      const pool = await createPool(options, {
        acquireStandalone: async (fallbackOptions) => {
          standalone = await acquireStandaloneLocation(fallbackOptions, lease.editRegistration);
          lifecycleState().subcLeases.delete(lease);
          return standalone;
        },
      });
      lease = new LocationBridgeLease(
        directory,
        mode,
        pool,
        async () => {
          await withLock(directory, async () => {
            lifecycleState().subcLeases.delete(lease);
            if (!canSwitch) await pool.shutdown();
          });
          // A replacement may be a standalone lease that takes the Location
          // lock during shutdown. Do not hold that same lock while releasing it.
          if (canSwitch) await pool.shutdown();
        },
        undefined,
        canSwitch ? () => standalone : undefined,
      );
      lifecycleState().subcLeases.add(lease);
      return lease;
    }

    return acquireStandaloneLocation(options);
  });

  function acquireStandaloneLocation(
    options: AftTransportFactoryOptions,
    registration?: EditRegistration,
  ): Promise<LocationBridgeLease> {
    return withLock(OWNER_LOCK, async () => {
      const { binaryPath } = options;
      if (binaryPath === null) {
        throw new Error(
          "the standalone AFT bridge needs a resolved aft binary, but none was provided",
        );
      }
      const registry = standaloneRegistry();
      let owner = registry.current;
      if (owner?.binaryPath !== binaryPath) {
        const configByRoot = new Map<string, Record<string, unknown>>();
        const versionMismatchHandlers = new Map<LocationBridgeLease, VersionMismatchCallback>();
        const configuredLoader = options.poolOptions.projectConfigLoader;
        const pool = await createPool({
          ...options,
          configOverrides: {},
          poolOptions: {
            ...options.poolOptions,
            projectConfigLoader: (projectRoot) => ({
              ...(configuredLoader?.(projectRoot) ?? {}),
              ...(configByRoot.get(canonicalizeProjectRoot(projectRoot)) ?? {}),
              // Each Location registers its own edit tool and says so on its
              // requests; the process start belongs to none of them.
              edit_registration_per_request: true,
            }),
            // The most recently acquired live Location answers. With none live
            // the last lease is being released and the pool is shutting down,
            // so null declines the upgrade and the running binary stays.
            onVersionMismatch: (binaryVersion, minVersion) =>
              [...versionMismatchHandlers.values()].at(-1)?.(binaryVersion, minVersion) ?? null,
          },
        });
        owner = {
          binaryPath,
          identity: {},
          pool,
          configByRoot,
          versionMismatchHandlers,
          referencesByRoot: new Map(),
          references: 0,
        };
        if (registry.current) registry.draining.add(registry.current);
        registry.current = owner;
      }

      owner.references += 1;
      owner.referencesByRoot.set(directory, (owner.referencesByRoot.get(directory) ?? 0) + 1);
      owner.configByRoot.set(directory, { ...options.configOverrides });
      const acquiredOwner = owner;
      const lease: LocationBridgeLease = new LocationBridgeLease(
        directory,
        "standalone",
        owner.pool,
        async () => {
          await withLock(directory, () =>
            withLock(OWNER_LOCK, async () => {
              acquiredOwner.versionMismatchHandlers.delete(lease);
              acquiredOwner.references -= 1;
              const rootReferences = (acquiredOwner.referencesByRoot.get(directory) ?? 1) - 1;
              if (rootReferences > 0) acquiredOwner.referencesByRoot.set(directory, rootReferences);
              else {
                acquiredOwner.referencesByRoot.delete(directory);
                acquiredOwner.configByRoot.delete(directory);
              }
              if (acquiredOwner.references > 0) {
                releaseEditRegistration(acquiredOwner.pool, directory, lease.editRegistration);
                return;
              }
              if (registry.current === acquiredOwner) registry.current = null;
              registry.draining.delete(acquiredOwner);
              await acquiredOwner.pool.shutdown();
            }),
          );
        },
        owner,
        undefined,
        registration,
      );
      const onVersionMismatch = options.poolOptions.onVersionMismatch;
      if (onVersionMismatch) owner.versionMismatchHandlers.set(lease, onVersionMismatch);
      return lease;
    });
  }
}

/** Identity shared by the standalone Locations that use one owner, not by folder. */
export function getStandaloneBridgeOwner(pool: AftTransportPool): object | undefined {
  return (pool as Partial<ReleasableLocationPool>).standaloneOwner;
}

/**
 * Record which `edit` tool a Location registered with its host. The answer
 * stays the same until the Location is released; asking for the other one
 * throws. Returns what the Location's requests must carry, or undefined when
 * its transport adds the setting to every call itself. A pool that is not a
 * Location lease takes it as its pool-wide setting.
 */
export function captureEditRegistration(
  pool: Pick<AftTransportPool, "setConfigureOverride">,
  hashline: boolean,
): EditRegistration | undefined {
  const lease = pool as Partial<ReleasableLocationPool>;
  if (typeof lease.captureEditRegistration === "function") {
    return lease.captureEditRegistration(hashline);
  }
  pool.setConfigureOverride("edit_slot_survives", hashline);
  return undefined;
}

/** Release one Location lease. Non-lifecycle pools retain shutdown compatibility. */
export async function releaseBridge(pool: AftTransportPool): Promise<void> {
  const releasable = pool as Partial<ReleasableLocationPool>;
  const release = releasable[RELEASE_LOCATION];
  if (typeof release === "function") {
    await release.call(pool);
    return;
  }
  await pool.shutdown();
}

function numericField(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : 0;
}

function maxField(
  values: readonly Record<string, unknown>[],
  read: (value: Record<string, unknown>) => unknown,
): number {
  return values.reduce((maximum, value) => Math.max(maximum, numericField(read(value))), 0);
}

/**
 * Sample daemon-reported lifecycle health without creating a bridge. Once every
 * Location has released, the empty process topology is returned after the same
 * settle window used by host leak probes.
 */
export async function sampleBridgeLifecycleCensus(
  options: BridgeLifecycleCensusOptions = {},
): Promise<BridgeLifecycleCensus> {
  const settleMs = options.settleMs ?? 2_000;
  if (settleMs > 0) await new Promise((resolve) => setTimeout(resolve, settleMs));

  const bridges = new Map<AftProjectTransport, boolean>();
  for (const owner of standaloneOwners()) {
    for (const bridge of owner.pool.activeBridges()) bridges.set(bridge, true);
  }
  for (const lease of lifecycleState().subcLeases) {
    for (const bridge of lease.healthBridges()) bridges.set(bridge, false);
  }
  const responses = await Promise.allSettled(
    [...bridges].map(async ([bridge, standalone]) => ({
      standalone,
      status: await bridge.send(
        "status",
        {},
        {
          abortSignal: options.abortSignal,
          keepBridgeOnTimeout: true,
        },
      ),
    })),
  );
  const status = responses.flatMap((result) =>
    result.status === "fulfilled" ? [result.value] : [],
  );
  if (bridges.size > 0 && status.length === 0) {
    throw new Error("AFT lifecycle census could not read any live daemon health surface");
  }
  const standalone = status.filter((entry) => entry.standalone).map((entry) => entry.status);
  const subc = status.filter((entry) => !entry.standalone).map((entry) => entry.status);
  // Standalone bridges have separate processes, while multiple subc clients
  // sample the same externally supervised daemon.
  const count = (read: (value: Record<string, unknown>) => unknown) =>
    standalone.reduce((sum, value) => sum + numericField(read(value)), maxField(subc, read));

  return {
    watchers: count((value) => (value.runtime as Record<string, unknown>)?.live_watchers),
    listenPorts: count((value) => (value.runtime as Record<string, unknown>)?.listen_ports),
    routes: count((value) => (value.runtime as Record<string, unknown>)?.open_routes),
    lspChildren: count(
      (value) => (value.lsp as Record<string, unknown>)?.children_total ?? value.lsp_servers,
    ),
    daemonProcesses: getBridgeLifecycleTopology().daemonProcesses,
  };
}

/** Process-local topology used by lifecycle probes; it never starts a daemon. */
export function getBridgeLifecycleTopology(): BridgeLifecycleTopology {
  const owners = standaloneOwners();
  const standaloneLocations = owners.reduce((sum, owner) => sum + owner.references, 0);
  const subcLocations = lifecycleState().subcLeases.size;
  const daemonProcesses = owners.reduce((sum, owner) => sum + owner.pool.activeBridges().length, 0);
  return {
    daemonProcesses,
    routes: standaloneLocations + subcLocations,
    subcClients: subcLocations,
    locations: standaloneLocations + subcLocations,
  };
}
