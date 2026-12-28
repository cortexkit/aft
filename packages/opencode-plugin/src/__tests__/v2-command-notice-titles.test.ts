import { expect, test } from "bun:test";
import { Effect } from "effect";
import { V2SessionDelivery, type V2SessionSyntheticInput } from "../wakes/session-delivery.js";

function command(status: string, exit_code: number | null, task_id = "bash-test") {
  return { task_id, status, exit_code, display_command: "bun test" };
}

async function deliver(
  completions: readonly {
    task_id: string;
    status: string;
    exit_code: number | null;
    display_command?: string;
    command?: string;
  }[],
) {
  const notices: V2SessionSyntheticInput[] = [];
  const delivery = new V2SessionDelivery({
    get: () => Effect.succeed({}),
    prompt: () => Effect.die("a completion wake must be synthetic"),
    synthetic: (input) => Effect.sync(() => notices.push(input)),
  });
  const text = "<system-reminder>Existing model text</system-reminder>";
  const taskIDs = completions.map(({ task_id }) => task_id);
  await Effect.runPromise(delivery.completion({ sessionID: "s", text, taskIDs, completions }));
  expect(notices).toHaveLength(1);
  expect(notices[0]).toMatchObject({ text, delivery: "steer" });
  expect(notices[0]).not.toHaveProperty("resume");
  return notices[0];
}

test.each([
  ["completed", 0, "Finished: bun test", false],
  ["failed", 1, "Failed (exit 1): bun test", true],
  ["failed", null, "Failed: bun test", true],
  ["timed_out", null, "Timed out: bun test", true],
  ["killed", 137, "Killed: bun test", false],
  ["fate_unknown", null, "Ended while AFT restarted: bun test", false],
] as const)("shows %s (exit %s) with the right title and error marks", async (status, exit, title, error) => {
  const notice = await deliver([command(status, exit)]);
  expect(notice?.description).toBe(title);
  expect(notice?.metadata).toEqual({
    source: "aft",
    task_ids: ["bash-test"],
    ...(error ? { jobID: "bash-test", state: "error" } : {}),
  });
});

test("takes only the first 60 characters of the redacted first line", async () => {
  const prefix = "run --token=<REDACTED_SECRET> ";
  const notice = await deliver([
    {
      ...command("completed", 0),
      display_command: `${prefix}${"😀".repeat(32)}`,
      command: "run --token=opaque-private-token",
    },
  ]);
  expect(notice?.description).toBe(`Finished: ${prefix}${"😀".repeat(30)}`);
});

test("omits all lines after the first command line", async () => {
  const notice = await deliver([
    { ...command("completed", 0), display_command: "bun test\r\nnot part of the title" },
  ]);
  expect(notice?.description).toBe("Finished: bun test");
});

test("uses the task ID when a daemon has no safe command field", async () => {
  const notice = await deliver([
    {
      task_id: "bash-private",
      status: "failed",
      exit_code: 3,
      command: "run --token=opaque-private-token",
    },
  ]);
  expect(notice?.description).toBe("Failed (exit 3): bash-private");
});

test("summarizes a group of successful completions without error marks", async () => {
  const notice = await deliver([command("completed", 0, "one"), command("completed", 0, "two")]);
  expect(notice?.description).toBe("Finished: 2 commands");
  expect(notice?.metadata).toEqual({ source: "aft", task_ids: ["one", "two"] });
});

test("counts only failures and timeouts in a group and names the first one", async () => {
  const notice = await deliver([
    command("killed", 137, "stopped"),
    command("fate_unknown", null, "unknown"),
    { ...command("timed_out", null, "timeout-job"), display_command: "bun test slow" },
    command("failed", 3, "failed-job"),
  ]);
  expect(notice?.description).toBe("2 of 4 commands failed: bun test slow");
  expect(notice?.metadata).toEqual({
    source: "aft",
    task_ids: ["stopped", "unknown", "timeout-job", "failed-job"],
    jobID: "timeout-job",
    state: "error",
  });
});

test("does not report a group with an unknown outcome as a success or error", async () => {
  const notice = await deliver([
    command("completed", 0, "finished"),
    command("fate_unknown", null, "unknown"),
  ]);
  expect(notice?.description).toBe("Background bash completed");
  expect(notice?.metadata).toEqual({ source: "aft", task_ids: ["finished", "unknown"] });
});
