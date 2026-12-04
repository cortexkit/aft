import { expect, test } from "bun:test";
import { BinaryBridge, BridgeTransportTimeoutError } from "../bridge.js";
import { ManualClock } from "./test-utils/manual-clock.js";

function fixture(silentTool?: string) {
  const clock = new ManualClock();
  const bridge = new BinaryBridge("/unused/aft", process.cwd(), { clock, maxRestarts: 0 });
  const internals = bridge as unknown as {
    process: unknown;
    ensureSpawned(): void;
    onStdoutData(data: string): void;
  };
  const frames: { id: string; command: string; name?: string }[] = [];
  const reply = (id: string) =>
    internals.onStdoutData(`${JSON.stringify({ id, success: true })}\n`);
  let spawnAttempts = 0;
  internals.ensureSpawned = () => {
    if (internals.process) return;
    spawnAttempts++;
    internals.process = {
      exitCode: null,
      stdin: {
        writable: true,
        write(line: string) {
          const frame = JSON.parse(line) as (typeof frames)[number];
          frames.push(frame);
          if (
            frame.command !== "configure" &&
            (silentTool === undefined || frame.name !== silentTool)
          ) {
            queueMicrotask(() => reply(frame.id));
          }
        },
      },
    };
  };
  return {
    bridge,
    clock,
    frames,
    get spawnAttempts() {
      return spawnAttempts;
    },
    finishConfigure() {
      const configure = frames[0];
      if (configure?.command === "configure") reply(configure.id);
    },
    async close() {
      internals.process = null;
      await bridge.shutdown();
    },
  };
}

test("pre-aborted standalone mutation neither spawns nor writes", async () => {
  const f = fixture();
  try {
    const outcome = f.bridge.toolCall("session", "edit", {}, { abortSignal: AbortSignal.abort() });
    f.finishConfigure();
    const result = await outcome.catch((error: unknown) => error);
    expect([f.spawnAttempts, f.frames]).toEqual([0, []]);
    expect(result).toHaveProperty("name", "AbortError");
  } finally {
    await f.close();
  }
});

test("standalone admission detaches cancelled and expired callers while configure is held", async () => {
  const f = fixture();
  const controller = new AbortController();
  const sibling = f.bridge.toolCall("sibling", "read");
  let aborted: unknown;
  let expired: unknown;
  const cancelled = f.bridge
    .toolCall("cancelled", "edit", {}, { abortSignal: controller.signal })
    .catch((error: unknown) => {
      aborted = error;
    });
  const timedOut = f.bridge
    .toolCall("expired", "edit", {}, { transportTimeoutMs: 30 })
    .catch((error: unknown) => {
      expired = error;
    });
  try {
    controller.abort();
    f.clock.advance(30);
    await Bun.sleep(0);
    expect(aborted).toHaveProperty("name", "AbortError");
    expect(expired).toBeInstanceOf(BridgeTransportTimeoutError);
    expect(f.frames.map(({ command }) => command)).toEqual(["configure"]);
    f.finishConfigure();
    expect((await sibling).success).toBe(true);
    expect(f.frames.map(({ command, name }) => name ?? command)).toEqual(["configure", "read"]);
  } finally {
    f.finishConfigure();
    await Promise.allSettled([sibling, cancelled, timedOut]);
    await f.close();
  }
});

test("standalone sends with only the budget left after shared configure", async () => {
  const f = fixture("read");
  const first = f.bridge.toolCall("first", "edit", {}, { transportTimeoutMs: 20 });
  const outcome = f.bridge.toolCall("sibling", "read", {}, { transportTimeoutMs: 50 });
  let expired: unknown;
  const pickedUp = outcome.catch((error: unknown) => {
    expired = error;
  });
  try {
    f.clock.advance(30);
    await expect(first).rejects.toBeInstanceOf(BridgeTransportTimeoutError);
    f.finishConfigure();
    await Bun.sleep(0);
    expect(f.frames.map(({ command, name }) => name ?? command)).toEqual(["configure", "read"]);
    f.clock.advance(20);
    await Bun.sleep(0);
    expect(expired).toHaveProperty("message", expect.stringContaining("timed out"));
  } finally {
    await f.close();
    await Promise.allSettled([first, pickedUp]);
  }
});
