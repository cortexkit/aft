import { afterEach, beforeEach, expect, test } from "bun:test";

import {
  __messageNoteCountForTests,
  __resetMessageCallsForTests,
  beginMessageCall,
  isPlaceholderTaskId,
  noteMessageTask,
  waitForEarlierWrites,
  withMessageTask,
} from "../message-calls.js";

// Other test files of the same process leave notes too.
beforeEach(__resetMessageCallsForTests);
afterEach(__resetMessageCallsForTests);

const at = (messageID: string, sessionID = "ses") => ({
  hostVersion: 2 as const,
  sessionID,
  messageID,
});
const unknown = async (taskId: string): Promise<string> => {
  if (taskId === "bash-real") return "result";
  throw new Error(`background task not found: ${taskId}. No record.`);
};

test("a new message drops the idle earlier message of its session only", () => {
  beginMessageCall("bash", at("m1"))();
  beginMessageCall("bash", at("m1", "other"))();
  const endLong = beginMessageCall("bash", at("m2"));
  expect(__messageNoteCountForTests()).toBe(2);
  // m2 still has a call in progress, so its note stays.
  beginMessageCall("bash", at("m3"))();
  expect(__messageNoteCountForTests()).toBe(3);
  endLong();
  beginMessageCall("bash", at("m4"))();
  expect(__messageNoteCountForTests()).toBe(2);
});

test("the notes of many sessions stay bounded, also with calls in progress", () => {
  for (let index = 0; index < 600; index++) beginMessageCall("bash", at("m", `ses-${index}`));
  expect(__messageNoteCountForTests()).toBe(256);
});

test("calls that cannot start a task are not noted", () => {
  beginMessageCall("read", at("m"))();
  beginMessageCall("write", at("m"))();
  beginMessageCall("bash", { sessionID: "ses" })();
  expect(__messageNoteCountForTests()).toBe(0);
});

test("a message without a shell call gives the error after the arrival wait", async () => {
  const startedAt = performance.now();
  await expect(withMessageTask("bash_watch", "x", at("m"), unknown)).rejects.toThrow("not found");
  const elapsed = performance.now() - startedAt;
  expect(elapsed).toBeGreaterThan(2_900);
  expect(elapsed).toBeLessThan(6_000);
}, 10_000);

test("OpenCode 1 gives the error at once", async () => {
  const startedAt = performance.now();
  const context = { sessionID: "ses", messageID: "m" };
  await expect(withMessageTask("bash_watch", "x", context, unknown)).rejects.toThrow("not found");
  expect(performance.now() - startedAt).toBeLessThan(1_000);
});

test("an other error is never replaced by the task of the message", async () => {
  beginMessageCall("bash", at("m"))();
  noteMessageTask(at("m"), { taskId: "bash-real", command: "make" });
  await expect(
    withMessageTask("bash_watch", "x", at("m"), async () => {
      throw new Error("invalid_request: invalid_regex: (");
    }),
  ).rejects.toThrow("invalid_regex");
});

test("placeholder task references are told apart from AFT task IDs", () => {
  for (const value of [
    "placeholder",
    "bash-latest",
    "pending",
    "task_id",
    "TASK-ID",
    "<task_id>",
    "${task_id}",
    "bash-...",
    "x",
    "none",
    "bash-0",
    "`placeholder`",
    "your-task-id",
    "task-id-here",
  ]) {
    expect(isPlaceholderTaskId(value)).toBe(true);
  }
  for (const value of [
    "bash-6b454047a1c39ded",
    "bash-0000000000000000",
    "bash-fedcba98765432",
    "bash-fedcba98765432g",
    "0192a64a-1234-7000-8000-000000000001",
    "",
  ]) {
    expect(isPlaceholderTaskId(value)).toBe(false);
  }
});

test("a long reference is shown short and on one line", async () => {
  beginMessageCall("bash", at("m"))();
  noteMessageTask(at("m"), { taskId: "bash-real", command: "make" });
  const text = await withMessageTask("bash_status", `a\n\`b\`${"c".repeat(200)}`, at("m"), unknown);
  const [first, second] = text.split("\n");
  expect(first).toStartWith("`a b c");
  expect(first!.length).toBeLessThan(180);
  expect(second).toBe("result");
});

test("the wait ends while a shell call stays in progress", async () => {
  beginMessageCall("bash", at("m"));
  const startedAt = performance.now();
  await expect(withMessageTask("bash_watch", "x", at("m"), unknown)).rejects.toThrow("not found");
  const elapsed = performance.now() - startedAt;
  expect(elapsed).toBeGreaterThan(9_900);
  expect(elapsed).toBeLessThan(14_000);
}, 20_000);

test("does not take the only task while a further shell call is in progress", async () => {
  beginMessageCall("bash", at("m"))();
  noteMessageTask(at("m"), { taskId: "bash-real", command: "make" });
  beginMessageCall("bash", at("m"));
  expect(await withMessageTask("bash_watch", "x", at("m"), unknown)).toBe(
    "`x` is not a task ID that this session knows, and the same message started 1 task:\n- bash-real: `make`\nA further command of the message is still starting.\nCall bash_watch with this ID.",
  );
}, 20_000);

test("names ten tasks and counts the others", async () => {
  for (let index = 0; index < 13; index++) {
    beginMessageCall("bash", at("m"))();
    noteMessageTask(at("m"), { taskId: `bash-${index}`, command: "make" });
  }
  const lines = (await withMessageTask("bash_watch", "x", at("m"), unknown)).split("\n");
  expect(lines[0]).toEndWith("the same message started 13 tasks:");
  expect(lines).toHaveLength(13);
  expect(lines.at(-3)).toBe("- bash-9: `make`");
  expect(lines.at(-2)).toBe("- and 3 more");
});

test("a stop of the turn ends the wait of a read while the command still runs", async () => {
  const endCommand = beginMessageCall("bash", at("m"));
  const turn = new AbortController();
  const wait = waitForEarlierWrites("read", at("m"), turn.signal).then(
    () => "reads",
    (error: Error) => error.message,
  );
  turn.abort(new Error("stopped"));
  expect(await Promise.race([wait, Bun.sleep(200).then(() => "still waits")])).toBe("stopped");
  endCommand();
});

test("a read waits for a replacement and a restore, not for their previews", async () => {
  const signal = new AbortController().signal;
  const waits = async (tool: string, input: unknown): Promise<boolean> => {
    const end = beginMessageCall(tool, at("m"), input);
    let read = false;
    const wait = waitForEarlierWrites("read", at("m"), signal).then(() => {
      read = true;
    });
    await Bun.sleep(5);
    const waited = !read;
    end();
    await wait;
    return waited;
  };
  expect(await waits("ast_grep_replace", { pattern: "a", rewrite: "b" })).toBe(true);
  expect(await waits("ast_grep_replace", { dryRun: true })).toBe(false);
  expect(await waits("aft_safety", { op: "restore", name: "before" })).toBe(true);
  expect(await waits("aft_safety", { op: "list" })).toBe(false);
  expect(await waits("aft_move", { path: "a", destination: "b" })).toBe(true);
});
