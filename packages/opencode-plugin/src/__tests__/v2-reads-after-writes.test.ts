import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import type { ToolDefinition } from "@opencode-ai/plugin";
import { Effect } from "effect";

import { __resetMessageCallsForTests } from "../message-calls.js";
import { projectV2Tool } from "../tools/definitions/v2.js";

const WRITERS = ["bash", "aft_bash", "write", "edit", "apply_patch", "aft_write"];
const READERS = ["read", "grep", "glob", "aft_search", "aft_outline", "aft_zoom", "aft_read"];

// Other test files of the same process leave notes too.
beforeEach(__resetMessageCallsForTests);
afterEach(__resetMessageCallsForTests);

/** Longer than one poll and the start of a call, so a call that does not wait has run. */
const settle = () => Bun.sleep(80);

/** Start a call of `name` whose tool runs `run`, as OpenCode 2 starts it. */
function start(
  name: string,
  run: () => Promise<string> | string,
  options: { messageID?: string; sessionID?: string; signal?: AbortSignal } = {},
): Promise<string> {
  const definition = {
    description: "A tool",
    args: {},
    execute: async () => await run(),
  } as unknown as ToolDefinition;
  return Effect.runPromise(
    projectV2Tool(name, definition, { directory: "/project" }).execute(
      {},
      {
        sessionID: options.sessionID ?? "ses_order",
        messageID: options.messageID ?? "msg_order",
        id: `call_${name}`,
        agent: "build",
        progress: () => Effect.void,
      },
    ),
    options.signal ? { signal: options.signal } : undefined,
  ).then((result) => String(result.content));
}

/** A call that changes `file` when `finish` runs. */
function writer(name: string, file: { text: string }, options?: Parameters<typeof start>[2]) {
  let finish!: () => void;
  const released = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const done = start(
    name,
    async () => {
      await released;
      file.text = "new";
      return "done";
    },
    options,
  );
  return { finish, done };
}

describe("a call that only reads files", () => {
  test.each(READERS)("%s waits for the earlier command of its message", async (name) => {
    const file = { text: "old" };
    const write = writer("bash", file);
    const read = start(name, () => file.text);
    await settle();
    write.finish();
    expect(await read).toBe("new");
    await write.done;
  });

  test.each(WRITERS)("waits for an earlier %s call", async (name) => {
    const file = { text: "old" };
    const write = writer(name, file);
    const read = start("read", () => file.text);
    await settle();
    write.finish();
    expect(await read).toBe("new");
    await write.done;
  });

  test("waits for all of them", async () => {
    const file = { text: "old" };
    const other = { text: "old" };
    const command = writer("bash", file);
    const edit = writer("edit", other);
    let ran = false;
    const read = start("grep", () => {
      ran = true;
      return `${file.text} ${other.text}`;
    });
    edit.finish();
    await edit.done;
    await settle();
    expect(ran).toBe(false);
    command.finish();
    expect(await read).toBe("new new");
    await command.done;
  });

  test("waits for a call that fails, and then reads", async () => {
    let fail!: (error: Error) => void;
    const failed = new Promise<string>((_resolve, reject) => {
      fail = reject;
    });
    const command = start("bash", () => failed);
    command.catch(() => {});
    let ran = false;
    const read = start("read", () => {
      ran = true;
      return "text";
    });
    await settle();
    expect(ran).toBe(false);
    fail(new Error("refused"));
    expect(await read).toBe("text");
    await expect(command).rejects.toThrow();
  });

  test("does not wait for a command that starts after it", async () => {
    const file = { text: "old" };
    const read = start("read", async () => {
      await settle();
      return file.text;
    });
    const write = writer("bash", file);
    expect(await read).toBe("old");
    write.finish();
    await write.done;
  });

  test("goes on when the command moves to the background", async () => {
    const file = { text: "old" };
    let handOff!: () => void;
    const handedOff = new Promise<string>((resolve) => {
      handOff = () => resolve("went on as a background task");
    });
    // The shell call ends with the task ID, and the command changes the file later.
    const command = start("bash", () => handedOff);
    let ran = false;
    const read = start("read", () => {
      ran = true;
      return file.text;
    });
    await settle();
    expect(ran).toBe(false);
    handOff();
    expect(await read).toBe("old");
    await command;
  });

  test("waits with more than 256 messages in progress", async () => {
    const file = { text: "old" };
    const write = writer("write", file);
    const others = Array.from({ length: 300 }, (_, index) =>
      writer("bash", { text: "" }, { sessionID: `ses_${index}` }),
    );
    const read = start("read", () => file.text);
    await settle();
    write.finish();
    expect(await read).toBe("new");
    for (const other of others) other.finish();
    await Promise.all(others.map((other) => other.done));
  });

  test.each([
    ["a different message", { messageID: "msg_other" }],
    ["a different session with the same message ID", { sessionID: "ses_other" }],
  ])("does not wait for a command of %s", async (_label, options) => {
    const file = { text: "old" };
    const write = writer("bash", file, options);
    expect(await start("read", () => file.text)).toBe("old");
    write.finish();
    await write.done;
  });

  test("does not wait for a watch or a different read", async () => {
    const file = { text: "old" };
    const watch = writer("bash_watch", file);
    const slowRead = writer("grep", file);
    expect(await start("read", () => file.text)).toBe("old");
    watch.finish();
    slowRead.finish();
    await Promise.all([watch.done, slowRead.done]);
  });

  test("stops its wait when the user stops the turn, and reads nothing", async () => {
    const file = { text: "old" };
    const write = writer("bash", file);
    const stop = new AbortController();
    let ran = false;
    const read = start(
      "read",
      () => {
        ran = true;
        return file.text;
      },
      { signal: stop.signal },
    );
    await settle();
    stop.abort();
    await expect(read).rejects.toThrow();
    write.finish();
    await write.done;
    await settle();
    expect(ran).toBe(false);
  });
});

test.each([
  "bash",
  "write",
  "edit",
  "apply_patch",
  "bash_watch",
  "aft_inspect",
])("%s still runs beside an earlier command of its message", async (name) => {
  const file = { text: "old" };
  const command = writer("bash", file);
  expect(await start(name, () => "ran")).toBe("ran");
  command.finish();
  await command.done;
});
