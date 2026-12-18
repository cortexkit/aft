import { afterEach, expect, test } from "bun:test";
import type {
  AftProjectTransport,
  AftTransportFactoryOptions,
  BashCompletedPayload,
} from "@cortexkit/aft-bridge";
import { Clock, Effect, Exit, Scope } from "effect";
import { TestClock } from "effect/testing";
import { makeServerEffect } from "../entry/server-runtime.mjs";
import { __resetV2WakeRoutesForTests } from "../wakes/runtime-consumer.js";
import type { V2SessionSyntheticInput } from "../wakes/session-delivery.js";
import { drainEntry } from "./helpers/drain-wire.js";

const location = { directory: "/project/linked-worktree", workspaceID: "current" };
const completion = (session_id: string): BashCompletedPayload => ({
  type: "bash_completed",
  session_id,
  task_id: `task-${session_id}`,
  status: "completed",
  command: "true",
  exit_code: 0,
  output_preview: `finished ${session_id}`,
});

function registry() {
  let push: AftTransportFactoryOptions["poolOptions"]["onBashCompletion"];
  const pending = new Map<string, BashCompletedPayload>();
  const running = new Set<string>();
  const acked: string[] = [];
  const drained: string[] = [];
  let replayPending = false;
  let inventoryReads = 0;
  const bridge = {
    getCwd: () => location.directory,
    async send(command: string, params: Record<string, unknown> = {}) {
      const { session_id: sessionID } = params;
      if (command === "bash_wake_sessions") {
        inventoryReads++;
        return {
          success: true,
          session_ids: [...new Set([...running, ...pending.keys()])],
          replay_pending: replayPending,
        };
      }
      if (typeof sessionID !== "string") throw new Error(`Missing session for ${command}`);
      if (command === "bash_drain_completions") {
        drained.push(sessionID);
        const notice = pending.get(sessionID);
        return {
          success: true,
          bg_completions: notice ? [drainEntry(notice)] : [],
          pending_matches: [],
        };
      }
      if (command === "bash_ack_completions") {
        const notice = pending.get(sessionID);
        if (!notice || !Array.isArray(params.task_ids) || !params.task_ids.includes(notice.task_id))
          return { success: true, acked_task_ids: [] };
        pending.delete(sessionID);
        acked.push(sessionID);
        return { success: true, acked_task_ids: [notice.task_id] };
      }
      throw new Error(`Unexpected command ${command}`);
    },
  };
  return {
    pending,
    running,
    acked,
    drained,
    get inventoryReads() {
      return inventoryReads;
    },
    setReplayPending(value: boolean) {
      replayPending = value;
    },
    async finish(id: string, notify = true) {
      const notice = completion(id);
      running.delete(id);
      pending.set(id, notice);
      if (notify) await push?.(notice, bridge as AftProjectTransport);
    },
    async acquire(directory: string, options: AftTransportFactoryOptions) {
      expect(directory).toBe(location.directory);
      expect(options.configOverrides?.retain_unrouted_completions).toBe(true);
      push ??= options.poolOptions.onBashCompletion;
      return {
        setConfigureOverride: () => {},
        getBridge: (root: string) => {
          expect(root).toBe(directory);
          return bridge;
        },
      };
    },
  };
}

type SessionLookup = (id: string) => Effect.Effect<{ location: typeof location }, unknown>;

async function start(
  tasks: ReturnType<typeof registry>,
  lookup?: SessionLookup,
  { fakeTime = false } = {},
) {
  const synthetic: V2SessionSyntheticInput[] = [];
  const lookups: string[] = [];
  const scope = await Effect.runPromise(Scope.make());
  const host = {
    location,
    permission: { assert: () => Effect.void },
    session: {
      get: ({ sessionID }: { sessionID: string }) => {
        lookups.push(sessionID);
        return lookup ? lookup(sessionID) : Effect.succeed({ location });
      },
      prompt: () => Effect.die("recovery must not require a prompt"),
      synthetic: (input: V2SessionSyntheticInput) => Effect.sync(() => synthetic.push(input)),
    },
  };
  const effect = makeServerEffect({
    loadConfig: () => ({ disabled_tools: [], indexes: { semantic: false } }),
    configLoadErrors: () => [],
    configLoadSources: () => [],
    configLoadTexts: () => new Map(),
    deliverLoadNotices: () => {},
    migrateConfigLocations: () => [],
    ensureOnnxRuntime: async () => null,
    resolveStorageRoot: () => "/isolated/storage",
    buildConfigureParams: () => ({}),
    resolveVersion: () => "0.0.0-test",
    resolveBinary: async () => "/isolated/aft",
    acquireBridge: tasks.acquire,
    releaseBridge: async () => {},
    registerRpc: () => Effect.succeed({ dispose: async () => {} }),
    registerTools: () => Effect.void,
    registerPromptHook: () => Effect.void,
    registerToolHooks: () => Effect.void,
    registerWorkflowHints: () => Effect.void,
    startLiveConfigReload: () => ({ stop: () => {} }),
    buildToolMap: () => ({}),
  });
  const clock = fakeTime
    ? await Effect.runPromise(TestClock.make().pipe(Effect.provideService(Scope.Scope, scope)))
    : undefined;
  const scoped = effect(host).pipe(Effect.provideService(Scope.Scope, scope));
  await Effect.runPromise(clock ? scoped.pipe(Effect.provideService(Clock.Clock, clock)) : scoped);
  return {
    lookups,
    synthetic,
    advanceTime: (ms: number) => {
      if (!clock) throw new Error("Runtime has no test clock");
      return Effect.runPromise(clock.adjust(ms));
    },
    stop: () => Effect.runPromise(Scope.close(scope, Exit.void)),
  };
}

async function until(condition: () => boolean, timeoutMS = 2000) {
  const deadline = performance.now() + timeoutMS;
  while (!condition()) {
    if (performance.now() > deadline) throw new Error("standalone recovery did not settle");
    await Bun.sleep(5);
  }
}

afterEach(__resetV2WakeRoutesForTests);

test("OpenCode 2 standalone Location reload registers a running task's session without a prompt", async () => {
  const tasks = registry();
  tasks.running.add("running");
  const old = await start(tasks);
  await until(() => tasks.drained.includes("running"));
  await old.stop();
  tasks.drained.length = 0;

  const replacement = await start(tasks);
  try {
    await until(() => tasks.drained.includes("running"));
    await tasks.finish("running");
    await until(() => tasks.acked.includes("running"));
    expect(old.synthetic).toEqual([]);
    expect(replacement.synthetic).toEqual([
      expect.objectContaining({
        sessionID: "running",
        text: expect.stringContaining("finished running"),
      }),
    ]);
  } finally {
    await replacement.stop();
  }
});

test("OpenCode 2 standalone restart wakes for held and durable completion notices", async () => {
  const tasks = registry();
  tasks.running.add("evicted");
  const old = await start(tasks);
  await until(() => tasks.drained.includes("evicted"));
  await old.stop();
  await tasks.finish("evicted");
  expect(tasks.acked).toEqual([]);
  expect(old.synthetic).toEqual([]);

  // The replacement also sees a persisted completion whose push never
  // reached this process at all.
  await tasks.finish("cold", false);
  const replacement = await start(tasks);
  try {
    await until(() => tasks.acked.length === 2);
    expect(replacement.synthetic.map((wake) => wake.sessionID).sort()).toEqual(["cold", "evicted"]);
  } finally {
    await replacement.stop();
  }
});

test("OpenCode 2 standalone restart retires a deleted session but leaves foreign and unverified notices alone", async () => {
  const tasks = registry();
  for (const id of ["foreign-root", "foreign-workspace", "lookup-fails", "deleted", "local"]) {
    await tasks.finish(id, false);
  }
  const replacement = await start(tasks, (id) => {
    if (id === "deleted") return Effect.fail({ _tag: "Session.NotFoundError", sessionID: id });
    if (id === "lookup-fails") return Effect.fail(new Error("host temporarily unavailable"));
    if (id === "foreign-root")
      return Effect.succeed({ location: { ...location, directory: "/project/main" } });
    if (id === "foreign-workspace")
      return Effect.succeed({ location: { ...location, workspaceID: "another" } });
    return Effect.succeed({ location });
  });
  try {
    await until(() => tasks.acked.length === 2);
    expect([...tasks.acked].sort()).toEqual(["deleted", "local"]);
    expect([...tasks.pending.keys()]).toEqual([
      "foreign-root",
      "foreign-workspace",
      "lookup-fails",
    ]);
    expect(replacement.synthetic.map((wake) => wake.sessionID)).toEqual(["local"]);
  } finally {
    await replacement.stop();
  }
});

test("OpenCode 2 standalone recovery wakes a later session despite slow first lookups", async () => {
  const tasks = registry();
  for (let i = 0; i < 12; i++) tasks.running.add(`slow-${i}`);
  await tasks.finish("ready", false);

  const runtime = await start(tasks, (id) =>
    id.startsWith("slow-") ? Effect.never : Effect.succeed({ location }),
  );
  try {
    await until(() => tasks.acked.includes("ready"), 3000);
    expect(runtime.synthetic.map((wake) => wake.sessionID)).toEqual(["ready"]);
  } finally {
    await runtime.stop();
  }
});

test("OpenCode 2 standalone recovery retries timed-out and failed session lookups on the next pass", async () => {
  const tasks = registry();
  tasks.running.add("timeout");
  tasks.running.add("transient-error");
  const attempts = new Map<string, number>();
  const runtime = await start(tasks, (id) => {
    const attempt = (attempts.get(id) ?? 0) + 1;
    attempts.set(id, attempt);
    if (attempt === 1) {
      if (id === "timeout") return Effect.never;
      return Effect.fail(new Error("host temporarily unavailable"));
    }
    return Effect.succeed({ location });
  });
  try {
    await until(() => tasks.drained.length === 2, 3000);
    expect([...tasks.drained].sort()).toEqual(["timeout", "transient-error"]);
    expect(attempts.get("timeout")).toBe(2);
    expect(attempts.get("transient-error")).toBe(2);
    expect(tasks.inventoryReads).toBe(1);

    await tasks.finish("timeout");
    await tasks.finish("transient-error");
    await until(() => tasks.acked.length === 2);
    expect(runtime.synthetic.map((wake) => wake.sessionID).sort()).toEqual([
      "timeout",
      "transient-error",
    ]);
  } finally {
    await runtime.stop();
  }
});

test("OpenCode 2 standalone startup checks for completions restored by deferred replay", async () => {
  const tasks = registry();
  tasks.setReplayPending(true);
  const runtime = await start(tasks, undefined, { fakeTime: true });
  try {
    await runtime.advanceTime(0);
    expect(tasks.inventoryReads).toBe(1);
    await tasks.finish("replayed", false);
    tasks.setReplayPending(false);
    await runtime.advanceTime(499);
    expect(runtime.synthetic).toEqual([]);
    await runtime.advanceTime(1);
    expect(runtime.synthetic.map((wake) => wake.sessionID)).toEqual(["replayed"]);
    await runtime.advanceTime(180_000);
    expect(tasks.inventoryReads).toBe(2);
  } finally {
    await runtime.stop();
  }
});

test("OpenCode 2 standalone wakes for completions replayed past the startup window", async () => {
  const tasks = registry();
  tasks.setReplayPending(true);
  const runtime = await start(tasks, undefined, { fakeTime: true });
  try {
    await runtime.advanceTime(60_000);
    expect(runtime.synthetic).toEqual([]);

    // The session's task storage becomes readable only after the startup window.
    // Native replay queues the saved completion without notifying the plugin.
    await tasks.finish("late", false);
    tasks.setReplayPending(false);
    await runtime.advanceTime(180_000);
    expect(runtime.synthetic.map((wake) => wake.sessionID)).toEqual(["late"]);
    expect(tasks.acked).toEqual(["late"]);
  } finally {
    await runtime.stop();
  }
});

test("OpenCode 2 standalone replay polling backs off to two minutes and stops on unload", async () => {
  const tasks = registry();
  tasks.setReplayPending(true);
  const runtime = await start(tasks, undefined, { fakeTime: true });
  try {
    await runtime.advanceTime(30_000);
    const startupReads = tasks.inventoryReads;
    await runtime.advanceTime(15_000);
    expect(tasks.inventoryReads - startupReads).toBe(4);

    await runtime.advanceTime(600_000);
    const backedOffReads = tasks.inventoryReads;
    await runtime.advanceTime(360_000);
    expect(tasks.inventoryReads - backedOffReads).toBe(3);
  } finally {
    await runtime.stop();
  }

  const readsAtUnload = tasks.inventoryReads;
  await tasks.finish("after unload", false);
  await runtime.advanceTime(360_000);
  expect(tasks.inventoryReads).toBe(readsAtUnload);
  expect(runtime.synthetic).toEqual([]);
});

test("OpenCode 2 standalone replay retires later notices for a missing session without looking it up again", async () => {
  const tasks = registry();
  tasks.running.add("missing");
  tasks.setReplayPending(true);
  const runtime = await start(
    tasks,
    (id) =>
      id === "missing"
        ? Effect.fail({ _tag: "Session.NotFoundError", sessionID: id })
        : Effect.succeed({ location }),
    { fakeTime: true },
  );
  try {
    await runtime.advanceTime(60_000);
    expect(runtime.lookups).toEqual(["missing"]);
    await tasks.finish("missing", false);
    await tasks.finish("live", false);
    tasks.setReplayPending(false);
    await runtime.advanceTime(180_000);
    expect(runtime.lookups.filter((id) => id === "missing")).toHaveLength(1);
    expect([...tasks.acked].sort()).toEqual(["live", "missing"]);
    expect(runtime.synthetic.map((wake) => wake.sessionID)).toEqual(["live"]);
  } finally {
    await runtime.stop();
  }
});
