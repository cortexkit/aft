export interface SubcTransportPoolOptions {
  onPluginRetired?: (error: AftPluginRetiredError) => void;
  clock?: BridgeClock;
  connectionFile: string;
  harness: string;
  consumerIdentity?: ConsumerIdentity | null;
  handshakeTimeoutMs?: number;
  connect?: (opts: {
    connectionFile: string;
    handshakeTimeoutMs?: number;
    sleepGraceMs?: number;
    onControlPush?: (push: ControlPush) => void;
  }) => Promise<SubcClientLike>;
  /**
   * Called when an idle bg-completion WAKE arrives for `(projectRoot, session)`.
   * The nudge carries no payload. Fetch the actual completions separately.
   */
  onBgEventsNudge?: (projectRoot: string, session: string) => void;
  bgBackoffSleep?: (ms: number) => Promise<void>;
  routeRetrySleep?: (ms: number) => Promise<void>;
  bgDispatchProbeIntervalMs?: number;
  livenessProbeTimeoutMs?: number;
  lifecycleRegistry?: LifecycleRegistry;
  lifecycle?: {
    registry?: LifecycleRegistry;
    reapingEnabled?: boolean;
    demandCheck?: (root: CanonicalRootPath, poolId: ConcretePoolId) => boolean;
    evictOuterFacade?: (root: CanonicalRootPath, generation: RootGeneration) => void;
    onEvent?: (event: LifecycleEvent) => void;
  };
  reapingEnabled?: boolean;
  lifecycleDemandCheck?: (
    root: CanonicalRootPath,
    poolId: ConcretePoolId,
  ) => boolean | { readonly exists?: boolean };
  onLifecycleEvent?: (event: LifecycleEvent) => void;
  onBgNudgeRejected?: (event: SubcBgNudgeRejectedEvent) => void;
}
