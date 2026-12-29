import { afterEach, expect, test } from "bun:test";
import { Effect } from "effect";

import { projectV2Tool } from "../tools/definitions/v2.js";
import { __resetV2WakeRoutesForTests, createV2RuntimeConsumer } from "../wakes/runtime-consumer.js";
import { V2SessionDelivery } from "../wakes/session-delivery.js";
import { recoverV2StandaloneSessions } from "../wakes/standalone-recovery.js";
import { drainEntry } from "./helpers/drain-wire.js";

afterEach(__resetV2WakeRoutesForTests);

function flakyHost() {
  let attempts = 0;
  return {
    attempts: () => attempts,
    session: {
      get: () => Effect.succeed({}),
      prompt: () => Effect.void,
      synthetic: () =>
        Effect.suspend(() =>
          ++attempts === 1 ? Effect.fail(new Error("host unavailable")) : Effect.succeed({}),
        ),
    },
  };
}

test("V2 completion retries the same task after synthetic admission fails", async () => {
  const host = flakyHost();
  const delivery = new V2SessionDelivery(host.session);
  const wake = { sessionID: "s", taskIDs: ["task"], text: "done" };
  expect((await Effect.runPromiseExit(delivery.completion(wake)))._tag).toBe("Failure");
  expect(await Effect.runPromise(delivery.completion(wake))).toBe("delivered");
  expect(await Effect.runPromise(delivery.completion(wake))).toBe("already-delivered");
  expect(host.attempts()).toBe(2);
});

async function execute(consumer: ReturnType<typeof createV2RuntimeConsumer>, name: string) {
  const tool = projectV2Tool(
    name,
    { description: name, args: {}, execute: async () => "ok" },
    { directory: "/work" },
    consumer,
  );
  await Effect.runPromise(tool.execute({}, { sessionID: "s", progress: () => Effect.void }));
}

const completion = {
  type: "bash_completed" as const,
  session_id: "s",
  task_id: "task",
  status: "completed",
  command: "true",
  exit_code: 0,
  output_preview: "done",
};
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

function standaloneLocation(owner?: object) {
  const notices: unknown[] = [];
  const acks: unknown[] = [];
  let pending = true;
  const host = {
    location: { directory: "/work" },
    session: {
      get: () => Effect.succeed({ location: { directory: "/work" } }),
      prompt: () => Effect.void,
      synthetic: (notice: unknown) => Effect.sync(() => notices.push(notice)),
    },
  };
  const bridge = {
    getCwd: () => "/work",
    send: async (command: string, params: Record<string, unknown> = {}) => {
      if (command === "bash_wake_sessions") return { success: true, session_ids: ["s"] };
      if (command === "bash_drain_completions") {
        return { success: true, bg_completions: pending ? [drainEntry(completion)] : [] };
      }
      if (command === "bash_ack_completions") {
        acks.push(params.task_ids);
        pending = false;
        return { success: true, acked_task_ids: params.task_ids };
      }
      return { success: true };
    },
  };
  const consumer = createV2RuntimeConsumer(host, undefined, undefined, {
    getStandaloneOwner: () => owner,
  });
  return {
    notices,
    acks,
    dispose: consumer.dispose,
    push: () => consumer.bridgeOptions.onBashCompletion?.(completion, bridge as never),
    recover: () =>
      Effect.runPromise(
        recoverV2StandaloneSessions(host, { getBridge: () => bridge } as never, (id, transport) =>
          consumer.registerSession?.(id, transport),
        ),
      ),
  };
}

test.each([
  "legacy",
  "updated",
])("same-folder replay does not claim the %s owner's session or report its task twice", async (kind) => {
  const old = standaloneLocation(kind === "legacy" ? undefined : {});
  const current = standaloneLocation({});
  try {
    await old.recover();
    await current.recover();
    await current.push();
    await old.push();
    await old.push();
    expect(old.notices).toHaveLength(1);
    expect(old.acks).toEqual([["task"]]);
    expect(current.notices).toEqual([]);
    expect(current.acks).toEqual([]);
  } finally {
    old.dispose();
    current.dispose();
  }
});

test("a held completion is not moved between owners, but the new program can replay its saved record", async () => {
  const old = standaloneLocation({});
  const current = standaloneLocation({});
  try {
    await old.push();
    // The old owner shuts down before the session registers. Its in-memory
    // push must not be delivered or acknowledged through the new bridge.
    old.dispose();
    await current.recover();
    await settle();
    expect(current.notices).toEqual([]);
    expect(current.acks).toEqual([]);
    // The started program replays the still-unacknowledged disk record itself.
    await current.push();
    await current.push();
    expect(current.notices).toHaveLength(1);
    expect(current.acks).toEqual([["task"]]);
    expect(old.acks).toEqual([]);
  } finally {
    old.dispose();
    current.dispose();
  }
});

test("V2 routing catches a failed synthetic admission and holds it for the next session registration", async () => {
  const host = flakyHost();
  const consumer = createV2RuntimeConsumer(host);
  const sends: string[] = [];
  const bridge = {
    send: async (command: string) => {
      sends.push(command);
      if (command === "bash_drain_completions")
        return { success: true, bg_completions: [drainEntry(completion)], pending_matches: [] };
      return { success: true, acked_task_ids: [completion.task_id] };
    },
  };
  try {
    await execute(consumer, "bash");
    await expect(
      Promise.resolve(consumer.bridgeOptions.onBashCompletion?.(completion, bridge as never)),
    ).resolves.toBeUndefined();
    expect(sends).toEqual(["bash_drain_completions"]);
    await execute(consumer, "bash");
    await settle();
    expect(host.attempts()).toBe(2);
    // An admitted completion detaches the session's waits, then is acknowledged.
    expect(sends).toEqual([
      "bash_drain_completions",
      "bash_drain_completions",
      "bash_wait_detach",
      "bash_ack_completions",
    ]);
  } finally {
    consumer.dispose();
  }
});

test("V2 bash companions route held completions without launching bash", async () => {
  for (const name of ["bash_status", "bash_watch"]) {
    __resetV2WakeRoutesForTests();
    const synthetic: unknown[] = [];
    const consumer = createV2RuntimeConsumer({
      session: {
        get: () => Effect.succeed({}),
        prompt: () => Effect.void,
        synthetic: (input) => Effect.sync(() => synthetic.push(input)),
      },
    });
    const sends: string[] = [];
    const bridge = {
      send: async (command: string) => {
        sends.push(command);
        if (command === "bash_drain_completions")
          return { success: true, bg_completions: [drainEntry(completion)], pending_matches: [] };
        return { success: true, acked_task_ids: [completion.task_id] };
      },
    };
    try {
      await consumer.bridgeOptions.onBashCompletion?.(completion, bridge as never);
      expect(synthetic).toEqual([]);
      await execute(consumer, name);
      await settle();
      expect(synthetic).toHaveLength(1);
      // An admitted completion detaches the session's waits, then is acknowledged.
      expect(sends).toEqual(["bash_drain_completions", "bash_wait_detach", "bash_ack_completions"]);
    } finally {
      consumer.dispose();
    }
  }
});

test("V2 routing withholds acknowledgement during a staged revert and retries after registration", async () => {
  let reverted = true;
  const synthetic: unknown[] = [];
  const consumer = createV2RuntimeConsumer({
    session: {
      get: () => Effect.sync(() => ({ revert: reverted ? { messageID: "boundary" } : undefined })),
      prompt: () => Effect.void,
      synthetic: (input) => Effect.sync(() => synthetic.push(input)),
    },
  });
  const sends: string[] = [];
  const bridge = {
    send: async (command: string) => {
      sends.push(command);
      if (command === "bash_drain_completions")
        return { success: true, bg_completions: [drainEntry(completion)], pending_matches: [] };
      return { success: true, acked_task_ids: [completion.task_id] };
    },
  };
  try {
    consumer.registerSession?.("s");
    await consumer.bridgeOptions.onBashCompletion?.(completion, bridge as never);
    expect(synthetic).toEqual([]);
    expect(sends).toEqual(["bash_drain_completions"]);
    reverted = false;
    consumer.registerSession?.("s");
    await settle();
    expect(synthetic).toHaveLength(1);
    // An admitted completion detaches the session's waits, then is acknowledged.
    expect(sends).toEqual([
      "bash_drain_completions",
      "bash_drain_completions",
      "bash_wait_detach",
      "bash_ack_completions",
    ]);
  } finally {
    consumer.dispose();
  }
});
