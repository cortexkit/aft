import { acquireBridge, announceStepAside, captureEditRegistration, getStandaloneBridgeOwner, notifyPluginRetirementOnce, pluginRetirementNotice, releaseBridge } from "@cortexkit/aft-bridge";
import { Cause, Effect } from "effect";

import {
  applyToolSurfaceOverrides,
  createProjectAcceptance,
  createSharedPoolOptions,
  defaultBridgeBootstrapDependencies,
  prepareBridgeEnvironment,
  reportHashlineDowngrade,
  resolveBootstrapConfig,
  unknownDisabledToolsReporter,
} from "../bridge-bootstrap.js";
import { resolveBridgePoolTransportOptions } from "../config.js";
import { buildConfigErrorToolMap } from "../config-error-surface.js";
import { startOpenCodeLiveConfigReload } from "../config-live-reload.js";
import { debug, error, log, warn } from "../logger.js";
import { resolvePluginVersion } from "../plugin-version.js";
import { registerAftConfigErrorRpc, registerAftRpc } from "../rpc/register.js";
import { readOpenCode2Ownership } from "../shared/app-ownership.js";
import { hoistedV2ToolConsumers } from "../tools/hoisted/v2.js";
import { V2_HOST_TOOL_NAMES } from "../v2-host-tool-names.js";
import { registerV2PromptDetachHook } from "../v2-prompt-detach.js";
import { registerV2ToolHooks } from "../v2-tool-hooks.js";
import { registerV2SessionLifecycle } from "../v2-session-lifecycle.js";
import { registerV2WorkflowHints } from "../v2-workflow-hints.js";
import { createV2RuntimeConsumer } from "../wakes/runtime-consumer.js";
import { recoverV2StandaloneSessions } from "../wakes/standalone-recovery.js";
import { recoverV2SubcSessions } from "../wakes/subc-recovery.js";
import {
  buildAftToolDefinitions,
  openCodeHashlineEffective,
  registerAftTools,
} from "../tool-registration.js";

// The bridge environment (binary, configure overrides, ONNX
// Runtime, LSP installs) comes from the bootstrap shared with the OpenCode 1
// entry; every one of those steps can be replaced here through overrides.
const defaults = {
  ...defaultBridgeBootstrapDependencies,
  buildToolMap: buildAftToolDefinitions,
  registerTools: registerAftTools,
  registerRpc: registerAftRpc,
  registerConfigErrorRpc: registerAftConfigErrorRpc,
  registerPromptHook: registerV2PromptDetachHook,
  registerToolHooks: registerV2ToolHooks,
  registerWorkflowHints: registerV2WorkflowHints,
  // `getConfig` returns the Location's current config, which a live reload
  // replaces; the wake consumer reads it when a completion arrives.
  toolConsumers: (context, config, getConfig = () => config, getBridge, getStandaloneOwner) => ({
    ...hoistedV2ToolConsumers(context),
    ...createV2RuntimeConsumer(context, getConfig, getBridge, { getStandaloneOwner }),
  }),
  acquireBridge,
  releaseBridge,
  startLiveConfigReload: startOpenCodeLiveConfigReload,
  resolvePoolOptions: resolveBridgePoolTransportOptions,
  resolveVersion: () => resolvePluginVersion(import.meta.url),
};

async function bootLocation(context, location, dependencies) {
  const directory = location.directory;
  // The V2 host has no session UI to deliver startup warnings into, so they
  // go to the plugin log.
  const notify = (message) => warn(message);
  const bootstrap = await resolveBootstrapConfig(directory, notify, dependencies);
  if (!bootstrap.ok) {
    // The config error state: register the tool surface with every call
    // failing, and acquire no bridge.
    log(`AFT is in the config error state for ${directory}; every tool call will fail`);
    return {
      configError: bootstrap.message,
      consumers: {},
      pool: null,
      tools: buildConfigErrorToolMap(
        bootstrap.config,
        bootstrap.message,
        context,
        dependencies.buildToolMap,
      ),
    };
  }
  const config = bootstrap.config;

  const pluginVersion = dependencies.resolveVersion();
  const environment = await prepareBridgeEnvironment(
    { configRoot: directory, config, pluginVersion, notify },
    dependencies,
  );
  let liveConfig = config;
  // The callbacks run only after the Location acquires its lease.
  let pool;
  const consumers = dependencies.toolConsumers(
    context,
    config,
    () => liveConfig,
    (root = directory) => pool.getBridge(root),
    () => getStandaloneBridgeOwner(pool),
  );
  // Only a rejected configuration keeps AFT out of a project; there is no
  // config switch that turns it off.
  const isProjectEnabled = createProjectAcceptance(directory, dependencies);
  const subcWakes = config.subc?.connection_file?.trim()
    ? consumers.subcWakes?.(() => pool, directory)
    : undefined;
  let markRetired;
  const retirement = new Promise((resolve) => { markRetired = resolve; });
  let liveConfigReload;
  try {
  pool = await dependencies.acquireBridge(directory, {
    harness: "opencode",
    binaryPath: environment.binaryPath,
    poolOptions: {
      ...dependencies.resolvePoolOptions(config),
      ...createSharedPoolOptions({
        pluginVersion,
        getPool: () => pool,
        isProjectEnabled,
        notifyForRoot: (_projectRoot, message) => notify(message),
        dependencies,
      }),
      ...consumers.bridgeOptions,
    },
    configOverrides: { ...environment.configOverrides, retain_unrouted_completions: true },
    subcConnectionFile: config.subc?.connection_file,
    pluginRetirement: {
      resolveBinary: () => dependencies.resolveBinary(pluginVersion),
      notify: () => {
        markRetired();
        notifyPluginRetirementOnce("opencode2", () => notify(pluginRetirementNotice(true)));
      },
    },
    ...consumers.transportOptions,
    ...subcWakes?.handlers,
  });
  environment.attach(pool);
  const toolContext = {
    pool,
    client: context,
    config,
    hashlineEffective: openCodeHashlineEffective(config),
    // The engine's reply text names AFT's command and patch tools ("Prefer
    // `read` tool over bash."), and on OpenCode 2 they are `shell` and
    // `patch`. Every tool request sends this map, beside its session; it is
    // never configure state, because one AFT process can serve an OpenCode 1
    // head, an OpenCode 2 session and a Pi session on the same project.
    hostToolNames: V2_HOST_TOOL_NAMES,
    storageDir: environment.storageDir,
    isProjectEnabled,
    drainBgNotifications: subcWakes?.drainSession,
  };
  const tools = dependencies.buildToolMap(
    toolContext,
    config,
    unknownDisabledToolsReporter(notify),
  );
  const registeredTools = new Set(Object.keys(tools));
  // Projects opened in one host process can share the pool, and each may ask
  // for its own way of editing. What this one registers therefore travels on its
  // own requests and stays the same until the project closes.
  const { hashlineEditRegistered } = applyToolSurfaceOverrides(
    pool,
    config,
    registeredTools,
    (hashline) => {
      toolContext.editRegistration = captureEditRegistration(pool, hashline);
    },
  );
  reportHashlineDowngrade(config, registeredTools, notify);
  toolContext.hashlineEffective = hashlineEditRegistered;
  // Keep this Location's live config keys current when a config file changes.
  // The finalizer that releases the bridge also stops the watch.
  liveConfigReload = dependencies.startLiveConfigReload({
    directory,
    initialSources: bootstrap.sources ?? [],
    initialSourceTexts: bootstrap.sourceTexts,
    getConfig: () => toolContext.config,
    setConfig: (next) => {
      toolContext.config = next;
      liveConfig = next;
    },
    notify,
  });
  return { consumers, pool, tools, liveConfigReload, toolContext, directory, config, registeredTools, subcWakes, retirement };
  } catch (error) {
    // Boot failures precede finalizer ownership, so unwind every acquired resource here.
    await Promise.allSettled([
      Promise.resolve().then(() => liveConfigReload?.stop()),
      Promise.resolve().then(() => consumers.dispose?.()),
      Promise.resolve().then(() => pool && dependencies.releaseBridge(pool)),
    ]);
    throw error;
  }
}

/**
 * Locations whose runtime is running in this process, by directory, so the
 * start line can say when the host starts a second Location for a directory
 * that already has one.
 */
const runningByDirectory = new Map();
let startsInProcess = 0;

/**
 * The start line names the entry, the Location and how many starts this
 * process has seen. The V2 host calls the server effect once per Location and
 * again when it reloads one, so two start lines on one host launch are two
 * Locations or a reload; with the Location and the matching "stopped" line in
 * the log, a reader can tell which instead of seeing the same line twice.
 */
function logRuntimeStart(location) {
  startsInProcess += 1;
  const directory = location.directory;
  const running = runningByDirectory.get(directory) ?? 0;
  runningByDirectory.set(directory, running + 1);
  const id = typeof location.id === "string" ? location.id : "(no id)";
  const overlap =
    running > 0
      ? `; ${running} other Location(s) for this directory still running`
      : "";
  log(
    `AFT V2 runtime starting (server entry, Location ${id} at ${directory}; start ${startsInProcess} in this process${overlap})`,
  );
  return () => {
    const left = (runningByDirectory.get(directory) ?? 1) - 1;
    if (left > 0) runningByDirectory.set(directory, left);
    else runningByDirectory.delete(directory);
    log(`AFT V2 runtime stopped (server entry, Location ${id} at ${directory})`);
  };
}

export function makeServerEffect(overrides = {}) {
  const dependencies = { ...defaults, ...overrides };

  return (context) => {
    // The V2 host already resolved the Location before invoking the plugin. Capture
    // it now so every registration and transport route belongs to that exact scope.
    const location = context.location;
    // A V1 host's bundled core loader can decode {id, effect} and call this
    // function with a PluginHost context that has no location. Throws inside the
    // boot body are discarded by Effect.ignoreCause, so skip when that
    // capability is missing rather than relying on the throw.
    if (typeof location?.directory !== "string") {
      debug("V2 effect skipped: host context has no location");
      return Effect.void;
    }

    if (typeof context.permission?.assert !== "function") {
      throw new Error("AFT requires OpenCode 2.0.29 or newer: this V2 host has no permission.assert. Upgrade OpenCode before loading AFT.");
    }

    return Effect.gen(function* () {
      const ownership = yield* Effect.promise(readOpenCode2Ownership);
      if (ownership.kind === "step-aside") {
        warn(ownership.message);
        if (ownership.state === "new_plugin") {
          const withdraw = announceStepAside("@cortexkit/aft-opencode", location.directory);
          yield* Effect.addFinalizer(() => Effect.sync(withdraw));
        }
        return;
      }
      if (ownership.debug) debug(ownership.debug);
      // Logged when the program runs, so every start pairs with the stop its
      // finalizer logs when the host disposes the Location.
      const logRuntimeStop = logRuntimeStart(location);
      yield* Effect.addFinalizer(() => Effect.sync(logRuntimeStop));
      // The host runs this program under Effect.ignoreCause, so a rejected boot
      // would otherwise leave the Location without AFT and without any log.
      // Interruption is the host disposing the Location mid-boot, not a failure.
      const runtime = yield* Effect.acquireRelease(
        Effect.promise(() => bootLocation(context, location, dependencies)),
        (runtime) => Effect.promise(async () => {
          try {
            runtime.liveConfigReload?.stop();
          } finally {
            try {
              runtime.consumers.dispose?.();
            } finally {
              if (runtime.pool) await dependencies.releaseBridge(runtime.pool);
            }
          }
        }),
      ).pipe(
        Effect.tapCause((cause) =>
          Effect.sync(() => {
            if (Cause.hasInterruptsOnly(cause)) return;
            error(
              `AFT V2 boot failed for Location ${location.id ?? "(no id)"} at ${location.directory}: ${Cause.pretty(cause)}`,
            );
          }),
        ),
      );
      if (!runtime) return;

      if (runtime.configError !== undefined) {
        const rpc = yield* dependencies.registerConfigErrorRpc(
          context,
          runtime.configError,
          location,
        );
        yield* Effect.addFinalizer(() => Effect.promise(() => rpc.dispose()));
        yield* dependencies.registerTools(context, location, runtime.tools, runtime.consumers);
        return;
      }

      const rpc = yield* dependencies.registerRpc(context, location, runtime.pool, runtime.toolContext);
      yield* Effect.addFinalizer(() => Effect.promise(() => rpc.dispose()));
      yield* registerV2SessionLifecycle(
        context,
        runtime.toolContext,
        runtime.consumers.onTurnEnd,
      );
      // OpenCode 2 has no chat.message hook; its session prompt hook is where a
      // new message detaches a waiting bash, as chat.message does on OpenCode 1.
      // The config is read through the tool context so live reloads apply.
      // The bridge asked first is the one this Location's tools run on, the
      // Location's own directory; for a Location in a linked git worktree that
      // is the worktree, not the canonical main checkout. Other bridges are
      // still tried after it.
      yield* dependencies.registerPromptHook(context, {
        pool: runtime.pool,
        projectRoot: runtime.directory,
        getConfig: () => runtime.toolContext.config,
        registerSession: runtime.consumers.registerSession,
      });
      yield* dependencies.registerTools(
        context,
        location,
        runtime.tools,
        runtime.consumers,
      );
      yield* dependencies.registerToolHooks(
        context,
        runtime.toolContext,
        runtime.registeredTools,
        runtime.tools.bash?.description,
      );
      yield* dependencies.registerWorkflowHints(
        context,
        runtime.config,
        runtime.registeredTools,
        runtime.toolContext.hashlineEffective,
      );
      const usesSubc = Boolean(runtime.config.subc?.connection_file?.trim());
      const retired = Effect.promise(() => runtime.retirement);
      if (runtime.subcWakes) {
        yield* Effect.forkScoped(Effect.raceFirst(
          recoverV2SubcSessions(context, runtime.directory, runtime.subcWakes.restoreSession),
          retired,
        ));
      }
      if (runtime.consumers.registerSession) {
        const recoverStandalone = recoverV2StandaloneSessions(
          context, runtime.pool, runtime.consumers.registerSession,
        );
        yield* Effect.forkScoped(usesSubc ? Effect.andThen(retired, recoverStandalone) : recoverStandalone);
      }
    });
  };
}

export const serverEffect = makeServerEffect();
