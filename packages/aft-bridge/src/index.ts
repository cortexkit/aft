/**
 * @cortexkit/aft-bridge
 *
 * Shared transport, binary resolution, and ONNX runtime helpers for AFT
 * agent-host plugins. Public surface intentionally narrow — host policies
 * (config loading, permission UX, tool registration, notifications) stay in
 * each host plugin.
 */

export { setActiveLogger } from "./active-logger.js";
export { AST_LANGUAGES } from "./ast-languages.js";
// --- bash.env deny list (shared by both plugin hosts and the engine) ---
export {
  BLOCKED_BASH_ENV_NAMES,
  BLOCKED_BASH_ENV_PREFIXES,
  isBlockedBashEnvKey,
  isProjectBlockedBashEnvKey,
  PROJECT_ONLY_BLOCKED_BASH_ENV_NAMES,
  PROJECT_ONLY_BLOCKED_BASH_ENV_PREFIXES,
  PROJECT_ONLY_BLOCKED_BASH_ENV_SUBSTRINGS,
  PROJECT_ONLY_NETWORK_BLOCKED_BASH_ENV_NAMES,
} from "./bash-env.js";
export { type ForegroundAbortOptions, listenForForegroundAbort } from "./bash-foreground-abort.js";
// --- bash output hints (shared by both plugin hosts) ---
export {
  formatForegroundResult,
  formatSeconds,
  formatUnknownPtyExit,
  isLiveBackgroundTaskReply,
  isTerminalStatus,
  monotonicNowMs,
  sleep,
  TERMINAL_BG_TASK_STATUSES,
} from "./bash-format.js";
export {
  abortableSleep,
  BASH_BACKGROUND_TIMEOUT_DESCRIPTION,
  BASH_STATUS_WAIT_PART,
  BASH_WAIT_DESCRIPTION,
  BASH_WRITE_DESCRIPTION_PARTS,
  bashDescriptionName,
  bashDescriptionParts,
  bashToolDescription,
  bashWatchDescriptionParts,
  carryFolderWaitNote,
  commandInvokesCodeSearch,
  DEFAULT_PRIMARY_WATCH_TIMEOUT_MS,
  DEFAULT_WORKER_WAIT_MAX_MS,
  folderWaitSuffix,
  formatWaitDuration,
  formatWatchWaited,
  interruptedWatchTail,
  LONGEST_TIMER_DELAY_MS,
  MAX_WATCH_TIMEOUT_MS,
  MIN_WORKER_WAIT_MAX_MS,
  maxWatchTimeoutMs,
  maybeAppendConflictsHint,
  maybeAppendGrepSearchHint,
  outputTail,
  resolveBashTaskId,
  resolveWatchTimeoutMs,
  runningTaskStatusHint,
  taskKillDeadlineText,
  taskKillDeadlineWithinHandoffMargin,
  WATCH_SYNC_DEFAULTS_DESCRIPTION,
  WATCH_TIMEOUT_PARAM_DESCRIPTION,
  WATCH_UNAVAILABLE_GIVE_UP_MS,
  type WatchCallerRole,
  WORKER_KEEP_WAITING,
  watchClock,
  watchPollDelayMs,
  watchTimeoutSteer,
  watchUnavailableSteer,
  withWokenWorkerNote,
  workerBackgroundTaskNote,
  workerWatchStillRunning,
} from "./bash-hints.js";
export {
  BASH_DESCRIPTION,
  BASH_HOST_FALLBACK_BANNER,
  BASH_HOST_FALLBACK_MAX_OUTPUT_BYTES,
  BASH_HOST_FALLBACK_MAX_TIMEOUT_MS,
  BASH_HOST_FALLBACK_REFUSAL,
  BASH_RETURN_PATHS_DESCRIPTION,
  BASH_RUNON_DESCRIPTION,
  BASH_RUNON_GUIDANCE,
  type BashHostFallbackOptions,
  type BashHostFallbackResult,
  bashHostFallbackAskPattern,
  runBashHostFallback,
} from "./bash-host-fallback.js";
export {
  BashOutputPageDecoder,
  OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT,
  REGEX_WINDOW_SCAN_INCOMPLETE_TEXT,
  TERMINAL_SCAN_INCOMPLETE_TEXT,
} from "./bash-output-page.js";
export {
  type BashAckTarget,
  bashAckKey,
  bashAckRequest,
  bashAcksConfirmed,
  bashAckTargetFromKey,
  bashAckTargets,
  bashPatternAckTarget,
} from "./bash-pattern-ack.js";
export {
  BASH_PERMISSION_DENIED,
  BASH_PERMISSION_DENIED_KNOWN,
  BASH_PERMISSION_NOT_SETTLED,
  type BashPermissionAsk,
  BashPermissionLoopError,
  bashPermissionRetryGrants,
  groupBashPermissionAsks,
  hostWildcardMatches,
  withBashPermissionLoop,
} from "./bash-permissions.js";
export { formatBashRemoteTiming } from "./bash-reminder.js";
export { BashReminderFreshness } from "./bash-reminder-freshness.js";
export {
  formatBashOutputPages,
  formatWatchLineBatch,
  mergeWatchLineBatches,
  WATCH_EACH_LINE_NEEDS_BACKGROUND,
} from "./bash-watch-lines.js";
export { pauseForWatchNews, statusRecheckMs, type WatchNews } from "./bash-watch-pause.js";
export {
  WatchBatchAdmissions,
  WatchBatchProgress,
  watchBatchHasContent,
} from "./bash-watch-progress.js";
export {
  type BashRegexMatcher,
  type BashStatusWaited,
  type BashWaitPattern,
  type BashWatchMatch,
  BashWatchScan,
  parseBashWaitPattern,
  scanIncompleteText,
} from "./bash-watch-scan.js";
// --- binary identity (no-exec cache trust) ---
export type { BinaryIdentity, BinaryIdentityCheck } from "./binary-identity.js";
export {
  __fileDigestWorkForTests,
  cachedFileSha256,
  cachedFileSha256Sync,
  checkBinaryIdentity,
  identitySidecarPath,
  isTrustedCachedBinary,
  readBinaryIdentity,
  writeStampedFileDigest,
} from "./binary-identity.js";
export type {
  BashCompletedPayload,
  BashLongRunningPayload,
  BashPatternMatchAck,
  BashPatternMatchFrame,
  BashWatchLineBatch,
  BridgeClock,
  BridgeOptions,
  BridgeRequestOptions,
  BridgeTimer,
  ConfigureDroppedKey,
  ConfigureWarning,
  ConfigureWarningsContext,
  ShellTimeoutOutcome,
  StatusSnapshot,
} from "./bridge.js";
export {
  BinaryBridge,
  BridgeRestartedError,
  BridgeTransportTimeoutError,
  BridgeTransportUnavailableError,
  BridgeTransportUnknownOutcomeError,
  compareSemver,
  hangWindowMs,
  isBridgeRestarted,
  isBridgeTransportTimeout,
  tagStderrLine,
} from "./bridge.js";
// --- cache paths and binary resolution ---
export {
  getAftBinaryCacheDir,
  getAftCacheRoot,
  getAftLspBinariesDir,
  getAftLspPackagesDir,
  getOpenCodeCacheRoot,
  getOpenCodeConfigRoot,
  type OpenCodePathEnvironment,
  versionedBinaryPath,
} from "./cache-paths.js";
// --- aft_callgraph flat formatter (shared by both plugin hosts) ---
export type { CallgraphFormatOptions, CallgraphTheme } from "./callgraph-format.js";
export { formatCallgraphSections, PLAIN_CALLGRAPH_THEME } from "./callgraph-format.js";
// --- child processes and PATH lookup: every spawn in the TypeScript packages
// goes through these so Windows never opens a console window for a child ---
export type {
  ChildProcess,
  ExecFileSyncOptions,
  ExecSyncOptions,
  SpawnOptions,
  SpawnSyncOptions,
  SpawnSyncReturns,
} from "./child-process.js";
export {
  execFile,
  execFileSync,
  execSync,
  spawn,
  spawnSync,
  withWindowsHidden,
} from "./child-process.js";
export {
  coerceAliasedStringParam,
  coerceBoolean,
  coerceJsonCollectionParam,
  coerceOptionalInt,
  coerceStringArray,
  coerceTargetParam,
  isBlankParam,
  isEmptyParam,
  isFindReplaceOnlyEdit,
  requireStringArray,
  UNDO_FILES_REFUSAL,
  usableZoomTargets,
} from "./coerce.js";
export {
  isReadOnlyRetryCommand,
  LONG_RUNNING_COMMAND_TIMEOUT_MS,
  READ_ONLY_RETRY_COMMANDS,
  timeoutForCommand,
} from "./command-timeouts.js";
// --- config error state (a plugin that loads but fails every tool call) ---
export {
  AftConfigError,
  CONFIG_ERROR_RESTART_NOTE,
  type ConfigErrorCode,
  ConfigErrorTransportPool,
  configErrorStatusSnapshot,
  formatConfigErrorMessage,
  formatConfigErrorStatusLine,
  formatConfigParseErrorMessage,
  formatSubcConnectionMissingMessage,
  resolveSubcConnectionFilePath,
} from "./config-error.js";
export type {
  AftConfigFileMigrationOptions,
  AftConfigFileMigrationResult,
} from "./config-file-migration.js";
export { migrateAftConfigFile } from "./config-file-migration.js";
// --- shared harness config keys ---
export {
  OPENCODE_ONLY_KEYS,
  PI_ONLY_KEYS,
  stripHarnessSpecificConfigKeys,
} from "./config-keys.js";
export { keepValidSettings, type SettingsSchema } from "./config-sections.js";
// --- config tiers ---
export type { ConfigTier } from "./config-tiers.js";
export { formatDroppedKeyWarnings, inlineUserConfigTier, readConfigTiers } from "./config-tiers.js";
export {
  aftLiveConfigKeys,
  aftLiveSecurityKeys,
  applyLiveConfigKeys,
  CONFIG_LIVE_KEEP_NOTE,
  CONFIG_WATCH_DEBOUNCE_MS,
  type LiveConfigApply,
  type LiveConfigKey,
  type LiveConfigLoad,
  type LiveConfigReload,
  type LiveConfigReloadOptions,
  type LiveSecurityKey,
  liveConfigReloadLogLine,
  projectLiveConfigLoad,
  type ResolvedBashForLiveReload,
  startLiveConfigReload,
  type WatchAftConfigFilesOptions,
  watchAftConfigFiles,
} from "./config-watch.js";
export {
  AST_SAFETY_PART,
  callgraphSteerParts,
  type DescriptionNames,
  type DescriptionPart,
  type DescriptionParts,
  DOCUMENT_EDIT_DESCRIPTION,
  deleteBackupParts,
  GREP_DOCUMENTS_DESCRIPTION,
  INSPECT_DESCRIPTION_PARTS,
  joinParts,
  needsTools,
  outlineDescriptionParts,
  renderDescription,
  toolName,
  writeBackupParts,
} from "./description-parts.js";
export {
  downloadBinary,
  ensureBinary,
  getBinaryName,
  getCacheDir,
  getCachedBinaryPath,
} from "./downloader.js";
export type { RotatingLogOptions } from "./durable-log.js";
// --- durable module/plugin logs ---
export {
  DEFAULT_LOG_BYTES,
  DEFAULT_LOG_GENERATIONS,
  RotatingLogSink,
} from "./durable-log.js";
export type { EditSummaryInput } from "./edit-summary.js";
export { formatEditSummary } from "./edit-summary.js";
// --- host-neutral agent tool errors ---
export {
  AftModuleUnavailableError,
  AftToolError,
  type AftToolErrorCause,
  adaptToolError,
  BASH_FRAME_READ_TIMEOUT_DISPOSITION,
  BASH_TRANSPORT_DISPOSITION,
  type BashHostFallbackCause,
  BRIDGE_TRANSPORT_UNKNOWN_OUTCOME_DISPOSITION,
  bashConnectionClosedDisposition,
  classifyBashHostFallbackError,
  isBashTransportDeadError,
  refuseAftModuleOptionWithoutFallback,
  SHELL_TIMEOUT_UNKNOWN_DISPOSITION,
  SUBC_CONNECTION_CLOSED_MID_CALL_DISPOSITION,
  SUBC_FRAME_READ_TIMEOUT_DISPOSITION,
  SUBC_ROUTE_CLOSED_MID_CALL_DISPOSITION,
  shellTimeoutNotStartedDisposition,
  shellTimeoutTaskDisposition,
  toolErrorFromResponse,
} from "./error-contract.js";
// --- feature-based configuration policy (shared with crates/aft feature_config.rs) ---
export * from "./feature-config.js";
// --- fetch through the computer's proxy, and its errors ---
export { type FormatFetchErrorOptions, formatFetchError } from "./fetch-error.js";
// --- compact UI formatting ---
export { compressionSavingsPercent, formatTokenCount } from "./format.js";
export { hashlineTagSourceSentence } from "./hashline-tag-sources.js";
// --- jsonc helpers ---
export { stripJsoncSymbols } from "./jsonc.js";
// --- transport ---
export { asCanonicalRootPath, type CanonicalRootPath } from "./lifecycle-registry.js";
// --- per-Location process-global transport ownership ---
export type {
  AcquireBridgeDependencies,
  BridgeLifecycleCensus,
  BridgeLifecycleCensusOptions,
  BridgeLifecycleTopology,
} from "./location-lifecycle.js";
export {
  acquireBridge,
  captureEditRegistration,
  getBridgeLifecycleTopology,
  getStandaloneBridgeOwner,
  releaseBridge,
  sampleBridgeLifecycleCensus,
} from "./location-lifecycle.js";
export type { Logger, LogMeta } from "./logger.js";
// --- which incoming messages interrupt a blocking bash wait ---
export {
  BASH_WAIT_DETACH_MAGIC_KEYWORD,
  containsStandaloneDetachKeyword,
  detachStripEdits,
  shouldInterruptWaitsForMessage,
  standaloneDetachKeywordRanges,
  stripDetachKeywordsAndTidyGap,
  stripStandaloneDetachKeywords,
} from "./message-detach.js";
export {
  clearMigrationNotices,
  deliverMigrationNoticeOnce,
  type MigrationNoticeOptions,
  migrationNoticeStorePath,
} from "./migration-notices.js";
export { type NetworkShare, networkShareInText, reachesNetworkShare } from "./network-share.js";
// --- npm resolution (PATH-stripped GUI launch fallback) ---
export type { NpmInvocation, ResolvedNpm } from "./npm-resolver.js";
export {
  isNpmAvailable,
  NPM_INSTALL_TIMEOUT_MS,
  NpmTerminationUnknownError,
  npmInvocation,
  npmSpawnEnv,
  probeNpmVersion,
  resolveNpm,
  terminateNpmProcessTree,
} from "./npm-resolver.js";
export { type OnnxRuntimeLoadProbe, probeOnnxRuntimeLoadable } from "./onnx-probe.js";
// --- ONNX runtime ---
export {
  __test__ as __onnxTest__,
  cleanupOnnxRuntime,
  ensureManagedOnnxRuntime,
  ensureOnnxRuntime,
  getManualInstallHint,
  getOnnxRuntimeInstallFailure,
  isOrtAutoDownloadSupported,
  isPinnedOnnxRuntimeLibrary,
} from "./onnx-runtime.js";
export { type OutboundRequest, outboundFetch } from "./outbound-fetch.js";
export { type OwnApp, type OwnAppDecision, readOwnApp } from "./own-app.js";
export {
  InvalidRequestError,
  isWellFormedUnicodeString,
  prepareCanonicalEditArguments,
  prepareCanonicalPathArguments,
} from "./path-aliases.js";
export { relativePathEscapesRoot, shortenHomePath } from "./path-display.js";
export { withPathPrepended } from "./path-env.js";
export {
  findExecutableOnPath,
  findExecutablesOnPath,
  type PathLookupOptions,
} from "./path-lookup.js";
export type { LegacyAftConfigSource, MigrationHarness, ResolvedAftConfigPaths } from "./paths.js";
export {
  decodeFileUrl,
  getPiAgentDir,
  hasPendingWindowsUserConfigMove,
  legacyProjectConfigLocationNotice,
  markAnnouncementSeen,
  projectConfigReadPaths,
  projectConfigText,
  repairRootScopedStorageFile,
  resolveCortexKitConfigPaths,
  resolveCortexKitProjectConfigPath,
  resolveCortexKitUserConfigPath,
  resolveCortexKitUserConfigReadPath,
  resolveHarnessStoragePath,
  resolveLegacyAftConfigSources,
  resolveProjectConfigReadPath,
  shouldShowAnnouncement,
} from "./paths.js";
// --- platform helpers ---
export { PLATFORM_ARCH_MAP, PLATFORM_ASSET_MAP } from "./platform.js";
export { createPluginLog, type LogLevel, type PluginLog } from "./plugin-log.js";
export {
  notifyPluginRetirementOnce,
  pluginRetirementNotice,
  probePluginRetirement,
} from "./plugin-retirement.js";
export type { BridgeToolCallRuntime, PoolOptions } from "./pool.js";
export { BridgePool, HomeProjectRootError, isHomeDirectoryRoot } from "./pool.js";
// --- project-root identity (single canonicalizer; mirrors cortexkit-paths) ---
export { canonicalizeProjectRoot, projectRootKeyHash } from "./project-identity.js";
// --- wire contract ---
export type {
  AftErrorResponse,
  AftPushFrame,
  AftRequestEnvelope,
  AftResponse,
  AftSuccessResponse,
  BashChangedFiles,
  BashCompletedFrame,
  BgCompletion,
  ConfigureWarningFrame,
  LiveDescendant,
  LiveDescendantsUnavailable,
  PermissionAskFrame,
  ProgressFrame,
  StatusCompression,
  StatusCompressionAggregate,
  StatusRemovalHealth,
  StatusResponse,
} from "./protocol.js";
export { LIVE_DESCENDANTS_UNAVAILABLE_REASONS } from "./protocol.js";
export { findBinary, findBinarySync, isNativeExecutable, platformKey } from "./resolver.js";
// --- reading a file at a git revision (`ref`) ---
export {
  REVISION_REF_DESCRIPTION,
  REVISION_REF_TOOL_NOTE,
  revisionReadsOffered,
  revisionRefArg,
} from "./revision-reads.js";
export { RevivableTransportPool } from "./revivable-transport.js";
// --- logger contract ---
export {
  ESCAPE_SANDBOX_DESCRIPTION,
  ESCAPE_SANDBOX_NO_CARD,
  ESCAPE_SANDBOX_UNAVAILABLE,
} from "./sandbox-escape.js";
export { type SearchPath, splitSearchPaths } from "./search-paths.js";
// --- semantic-index status vocabulary (shared by both plugin hosts) ---
export type { SemanticBackendDetail, SemanticIndexStatusKind } from "./semantic-status.js";
export {
  diskPausedIndexLabel,
  formatSearchIndexLabel,
  formatSemanticIndexStatus,
  indexDiskPauseMessage,
  semanticIndexStatusKind,
} from "./semantic-status.js";
export { parseSemver } from "./semver.js";
export { announceStepAside, clearStepAside } from "./steps-aside.js";
export {
  isTestEnvironment,
  resolveAftLogPath,
  resolveAftStorageRoot,
  resolveCortexKitStorageRoot,
  resolveDataHome,
  resolvePluginLogPath,
  resolveStoragePath,
  type StorageEnvironmentLookup,
  type StoragePathContext,
  type StoragePlatform,
} from "./storage-paths.js";
export {
  type BgNudgeRef,
  isSubcFrameReadTimeoutError,
  resolveBridgeForNudge,
  SubcFrameReadTimeoutError,
  type SubcLocalRouteCloseReason,
  SubcRouteClosedMidCallError,
  SubcTransportPool,
  type SubcTransportPoolOptions,
  SubcTransportShuttingDownError,
} from "./subc-transport.js";
export { createSyncWatchAbortStore, type SyncWatchAbortStore } from "./sync-watch-abort.js";
export { execTarExtractionSync, windowsTarExecutable } from "./tar-executable.js";
// --- shared agent-facing tool formatting ---
export type { ReadFooterOptions } from "./tool-format.js";
export { formatBridgeErrorMessage, formatReadFooter } from "./tool-format.js";
export type {
  AftProjectTransport,
  AftTransport,
  AftTransportOptions,
  AftTransportPool,
  EditRegistration,
  HostToolNames,
  ToolCallArguments,
  ToolCallOptions,
  ToolCallResult,
} from "./transport.js";
export {
  callPresetFor,
  EDIT_REGISTRATION_FIELD,
  HOST_TOOL_NAMES_FIELD,
  observeFreshSessionStart,
  PRESET_FIELD,
  WORKER_SESSION_FIELD,
} from "./transport.js";
export {
  type AftTransportFactoryOptions,
  createAftTransportPool,
  subcConnectionFileError,
} from "./transport-factory.js";
export { readBinaryVersionOffThread } from "./version-probe.js";
export { mintViewToken, type ViewToken } from "./view-token.js";
export { WaitClock } from "./wait-clock.js";
// --- aft_zoom plain-text formatter (shared by both plugin hosts) ---
export type {
  RustZoomBatchEntry,
  ZoomMultiTargetEntry,
  ZoomMultiTargetResult,
  ZoomMultiTargetSymbolResult,
  ZoomResponseLike,
} from "./zoom-format.js";
export {
  formatZoomMultiTargetResult,
  formatZoomText,
  isRustZoomBatchEnvelope,
  unwrapRustZoomBatchEnvelope,
} from "./zoom-format.js";
