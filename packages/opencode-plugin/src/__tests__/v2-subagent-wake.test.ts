import { afterEach, expect, test } from "bun:test";
import type { BashCompletedPayload } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";
import { Effect, Exit, PubSub, Scope, Stream } from "effect";

import {
  __resetBgNotificationStateForTests,
  consumeBgCompletion,
  sessionBgStates,
} from "../bg-notifications.js";
import { _resetSubagentCacheForTest } from "../shared/subagent-detect.js";
import { v2HostReportsEverySubagentTurn } from "../shared/v2-context.js";
import { createBashStatusTool } from "../tools/bash.js";
import type { PluginContext } from "../types.js";
import {
  allowV2WatchWake,
  decideV2SubagentNotice,
  registerV2SessionLifecycle,
  trackV2BackgroundTask,
  v2SubagentIsWoken,
} from "../v2-session-lifecycle.js";
import { registerV2ToolHooks } from "../v2-tool-hooks.js";
import { __resetV2WakeRoutesForTests, createV2RuntimeConsumer } from "../wakes/runtime-consumer.js";
import type { V2SessionSyntheticInput } from "../wakes/session-delivery.js";

const directory = process.cwd();

afterEach(() => {
  __resetV2WakeRoutesForTests();
  _resetSubagentCacheForTest();
  __resetBgNotificationStateForTests();
});

type RigOptions = {
  version?: string;
  sessionID?: string;
  parentID?: string;
  metadata?: Record<string, unknown>;
  transport?: "standalone" | "subc";
};

/**
 * One Location with a subagent that has run and ended a turn, and a bridge that
 * keeps each result pending until it is acknowledged.
 */
async function rig(options: RigOptions = {}) {
  const { sessionID = "child", transport = "standalone" } = options;
  const version = "version" in options ? options.version : "2.3.0";
  const parentID = options.parentID ?? "parent";
  const bus = await Effect.runPromise(
    PubSub.unbounded<{ type: string; durable?: { seq: number }; data: Record<string, unknown> }>(),
  );
  const scope = await Effect.runPromise(Scope.make());
  const hooks: Array<(event: never) => Effect.Effect<unknown>> = [];
  const wakes: V2SessionSyntheticInput[] = [];
  const host = {
    ...(version === undefined ? {} : { app: { version } }),
    location: { directory },
    event: { subscribe: () => Stream.fromPubSub(bus) },
    session: {
      get: () => Effect.succeed({ parentID, metadata: options.metadata, location: { directory } }),
      prompt: () => Effect.die("wakes must use session.synthetic"),
      synthetic: (input: V2SessionSyntheticInput) => Effect.sync(() => wakes.push(input)),
    },
    tool: {
      hook: (name: string, callback: (event: never) => Effect.Effect<unknown>) =>
        Effect.sync(() => {
          if (name === "execute.after") hooks.push(callback);
        }),
    },
  };
  const pending = new Map<string, BashCompletedPayload>();
  const bridge = {
    getCwd: () => directory,
    send: async (command: string, params: { task_ids?: string[]; task_id?: string }) => {
      if (command === "bash_drain_completions")
        return { success: true, bg_completions: [...pending.values()], pending_matches: [] };
      if (command === "bash_ack_completions")
        return {
          success: true,
          acked_task_ids: (params.task_ids ?? []).filter((id) => pending.delete(id)),
        };
      if (command === "bash_status")
        return { success: true, task_id: params.task_id, status: "completed", exit_code: 0 };
      return { success: true };
    },
  };
  const pool = { getBridge: () => bridge, getActiveBridgeForRoot: () => bridge };
  const consumer = createV2RuntimeConsumer(
    host as never,
    () => ({}),
    () => bridge as never,
  );
  const subc =
    transport === "subc" ? consumer.subcWakes(() => pool as never, directory) : undefined;
  const ctx = {
    client: host,
    pool,
    config: {},
    drainBgNotifications: subc?.drainSession,
  } as unknown as PluginContext;
  await Effect.runPromise(
    registerV2SessionLifecycle(host, ctx, consumer.onTurnEnd).pipe(
      Effect.provideService(Scope.Scope, scope),
    ),
  );
  await Effect.runPromise(registerV2ToolHooks(host, ctx, new Set(["bash"])));
  consumer.registerSession?.(sessionID);

  const publish = async (type: string, reason?: string) => {
    await Effect.runPromise(PubSub.publish(bus, { type, data: { sessionID, reason } }));
    await Bun.sleep(20);
  };
  const event = (type: string, reason?: string) => publish(`session.execution.${type}`, reason);
  const r = {
    host,
    ctx,
    wakes,
    pending,
    publish,
    event,
    async hostEvent(type: string, data: Record<string, unknown>, seq?: number) {
      await Effect.runPromise(
        PubSub.publish(bus, { type, data, durable: seq === undefined ? undefined : { seq } }),
      );
      await Bun.sleep(20);
    },
    async launch(taskID: string) {
      await event("started");
      await trackV2BackgroundTask(ctx, { sessionID, directory }, taskID, 0);
      await r.hostEvent(
        "session.inbox.delivered",
        { sessionID: parentID, inboxID: "msg_parent" },
        2,
      );
      await r.hostEvent(
        "session.step.started",
        { sessionID: parentID, assistantMessageID: "msg_launch" },
        3,
      );
      const call = {
        tool: "subagent",
        sessionID: parentID,
        messageID: "msg_launch",
        input: {},
        status: "completed",
        result: { output: { sessionID }, metadata: { sessionID } },
      };
      for (const hook of hooks) await Effect.runPromise(hook(call as never));
      await event("succeeded");
    },
    wokenBy: () => wakes.map((wake) => wake.metadata?.task_ids),
    async finish(taskID: string) {
      const completion = {
        type: "bash_completed",
        session_id: sessionID,
        task_id: taskID,
        status: "completed",
        command: "make",
        exit_code: 0,
        output_preview: "built",
      } as BashCompletedPayload;
      pending.set(taskID, completion);
      if (subc) await subc.handlers.onBgEventsNudge?.(directory, sessionID);
      else await consumer.bridgeOptions.onBashCompletion?.(completion, bridge as never);
    },
    /** The text a finished tool call ends up with after AFT's hooks. */
    async toolResult() {
      const call = { tool: "read", sessionID, status: "completed", result: { content: "file" } };
      for (const hook of hooks) await Effect.runPromise(hook(call as never));
      return call.result.content;
    },
    async close() {
      consumer.dispose();
      await Effect.runPromise(Scope.close(scope, Exit.succeed(undefined)));
    },
  };
  await event("started");
  await event("succeeded");
  return r;
}

for (const transport of ["standalone", "subc"] as const) {
  test(`${transport}: cancelling the host job of an idle child suppresses its completion wake`, async () => {
    const r = await rig({ transport });
    try {
      await r.hostEvent("experimental.job.updated", {
        info: {
          kind: "subagent",
          status: "cancelled",
          sessionID: "parent",
          childSessionID: "child",
        },
      });
      await r.finish("bash-old");
      expect(r.wokenBy()).toEqual([]);
      await r.event("started");
      await r.event("succeeded");
      await r.finish("bash-new");
      expect(r.wokenBy()).toEqual([["bash-new"]]);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: a parent revert committed before delivery suppresses the child completion wake`, async () => {
    const r = await rig({ transport });
    try {
      await r.launch("bash-undone");
      await r.hostEvent("session.revert.committed", { sessionID: "parent", to: "msg_parent" }, 4);
      await r.hostEvent("session.execution.started", { sessionID: "parent" }, 5);
      await r.finish("bash-undone");
      expect(r.wokenBy()).toEqual([]);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: a result held before parent undo does not wake the child after an explicit resume`, async () => {
    const r = await rig({ transport });
    try {
      await r.launch("bash-held-then-undone");
      await r.event("started");
      await r.finish("bash-held-then-undone");
      expect(r.wokenBy()).toEqual([]);
      await r.hostEvent("session.revert.staged", {
        sessionID: "parent",
        revert: { messageID: "msg_parent" },
      });
      await r.event("started");
      await r.event("succeeded");
      expect(r.wokenBy()).toEqual([]);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: OpenCode 2.3.0 wakes an idle subagent once with its result`, async () => {
    const r = await rig({ transport });
    try {
      await r.finish("bash-a");
      expect(r.wokenBy()).toEqual([["bash-a"]]);
      expect(r.wakes[0]).toMatchObject({ sessionID: "child", delivery: "steer" });
      expect(r.wakes[0]?.text).toContain("bash-a");
      expect(r.pending.size).toBe(0);
      // The woken turn neither repeats the result nor starts another turn.
      await r.event("started");
      expect(await r.toolResult()).toBe("file");
      await r.event("succeeded");
      expect(r.wakes).toHaveLength(1);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: two results that finish together share the woken turn`, async () => {
    const r = await rig({ transport });
    try {
      await r.finish("bash-a");
      await r.event("started");
      await r.finish("bash-b");
      // The second one joins the turn already running, so none is left to
      // start another turn when that one ends.
      expect(r.wokenBy()).toEqual([["bash-a"], ["bash-b"]]);
      await r.event("succeeded");
      expect(r.wakes).toHaveLength(2);
      expect(r.pending.size).toBe(0);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: a running subagent gets the result with its next tool result`, async () => {
    const r = await rig({ transport });
    try {
      await r.event("started");
      await r.finish("bash-a");
      expect(r.wakes).toEqual([]);
      expect(await r.toolResult()).toContain("bash-a");
      await r.event("succeeded");
      expect(r.wakes).toEqual([]);
    } finally {
      await r.close();
    }
  });

  test(`${transport}: a result that no tool call picked up wakes the subagent when its turn ends`, async () => {
    const r = await rig({ transport });
    try {
      await r.event("started");
      await r.finish("bash-a");
      expect(r.wakes).toEqual([]);
      await r.event("succeeded");
      expect(r.wokenBy()).toEqual([["bash-a"]]);
      expect(r.pending.size).toBe(0);
      expect(await r.toolResult()).toBe("file");
    } finally {
      await r.close();
    }
  });

  for (const version of ["2.2.7", "2.3.0-beta.1", "local", undefined]) {
    test(`${transport}: OpenCode version ${version ?? "unknown"} holds the result for a tool result`, async () => {
      const r = await rig({ transport, version });
      try {
        await r.finish("bash-a");
        await r.event("started");
        await r.event("succeeded");
        expect(r.wakes).toEqual([]);
        expect(r.pending.has("bash-a")).toBe(true);
        expect(await r.toolResult()).toContain("bash-a");
      } finally {
        await r.close();
      }
    });
  }

  for (const reason of ["user", "inactivity"]) {
    test(`${transport}: a subagent stopped by ${reason} stays asleep, also after it is resumed`, async () => {
      const r = await rig({ transport });
      try {
        await r.event("started");
        await r.event("interrupted", reason);
        await r.finish("bash-a");
        expect(r.wakes).toEqual([]);
        await r.event("started");
        await r.event("succeeded");
        expect(r.wakes).toEqual([]);
        expect(await r.toolResult()).toContain("bash-a");
      } finally {
        await r.close();
      }
    });
  }

  test(`${transport}: a result the subagent read with bash_status does not wake it`, async () => {
    const r = await rig({ transport });
    try {
      await r.event("started");
      await createBashStatusTool(r.ctx).execute({ taskId: "bash-a" }, {
        sessionID: "child",
        directory,
        abort: new AbortController().signal,
        metadata: () => {},
      } as unknown as ToolContext);
      await r.event("succeeded");
      await r.finish("bash-a");
      expect(r.wakes).toEqual([]);
    } finally {
      await r.close();
    }
  });
}

test("a result the subagent already has is acknowledged without a wake", async () => {
  const r = await rig();
  try {
    consumeBgCompletion("child", "bash-a");
    await r.finish("bash-a");
    expect(r.wakes).toEqual([]);
    expect(r.pending.size).toBe(0);
  } finally {
    await r.close();
  }
});

test("a subagent deleted while the host is being asked about it is not woken", async () => {
  const r = await rig();
  try {
    let answer = () => {};
    const asked = new Promise<void>((resolve) => {
      r.host.session.get = () =>
        Effect.promise(async () => {
          resolve();
          await new Promise<void>((done) => {
            answer = done;
          });
          return { parentID: "parent", metadata: undefined, location: { directory } };
        });
    });
    const finishing = r.finish("bash-a");
    await asked;
    await r.publish("session.deleted");
    answer();
    await finishing;
    expect(r.wakes).toEqual([]);
    expect(sessionBgStates.has("child")).toBe(false);
  } finally {
    await r.close();
  }
});

for (const [name, options] of [
  ["an automation run's subagent", { sessionID: "ses_aut_nightly_3" }],
  [
    "a Code Mode agent() subagent",
    { metadata: { codemodeAgent: { childID: "child", structured: false } } },
  ],
] as const) {
  test(`${name}, which OpenCode reports to nobody, keeps its result held`, async () => {
    const r = await rig(options);
    try {
      await r.finish("bash-a");
      expect(r.wakes).toEqual([]);
      expect(await r.toolResult()).toContain("bash-a");
    } finally {
      await r.close();
    }
  });
}

test("a Code Mode marker inherited from the parent does not hold the result", async () => {
  const r = await rig({ metadata: { codemodeAgent: { childID: "parent", structured: false } } });
  try {
    await r.finish("bash-a");
    expect(r.wokenBy()).toEqual([["bash-a"]]);
  } finally {
    await r.close();
  }
});

test("a watch the subagent set still wakes it before OpenCode 2.3.0", async () => {
  const r = await rig({ version: "2.2.7" });
  try {
    allowV2WatchWake(r.host, "child", "bash-a");
    await r.finish("bash-a");
    expect(r.wokenBy()).toEqual([["bash-a"]]);
  } finally {
    await r.close();
  }
});

test("the rule never applies to an OpenCode 1 client", async () => {
  const client = { session: { get: async () => ({ data: { parentID: "parent" } }) }, app: {} };
  expect(v2HostReportsEverySubagentTurn(client)).toBe(false);
  expect(await decideV2SubagentNotice(client, "child", "bash-a")).toBe("hold");
  expect(sessionBgStates.has("child")).toBe(false);
});

test("a subagent is told about its later wake only where one comes", async () => {
  const cases: Array<[RigOptions, boolean]> = [
    [{}, true],
    [{ version: "2.2.9" }, false],
    [{ version: undefined }, false],
    [{ sessionID: "ses_aut_1" }, false],
    [{ metadata: { codemodeAgent: { childID: "child" } } }, false],
  ];
  for (const [options, woken] of cases) {
    const r = await rig(options);
    expect(await v2SubagentIsWoken(r.host, options.sessionID ?? "child")).toBe(woken);
    await r.close();
  }
  const unknown = {
    app: { version: "2.3.0" },
    session: { get: () => Effect.fail(new Error("no such session")) },
  };
  expect(await v2SubagentIsWoken(unknown, "child")).toBe(false);
});
