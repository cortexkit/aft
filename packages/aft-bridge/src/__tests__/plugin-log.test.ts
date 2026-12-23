import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { RotatingLogSink } from "../durable-log.js";
import { createPluginLog, type PluginLog } from "../plugin-log.js";
import { withEnv } from "./test-utils/env-guard.js";

const roots: string[] = [];
const spies: { mockRestore(): void }[] = [];
afterEach(() => {
  for (const spy of spies.splice(0)) spy.mockRestore();
  for (const root of roots.splice(0)) rmSync(root, { force: true, recursive: true });
});

function makeRoot(): string {
  const root = mkdtempSync(join(tmpdir(), "aft-plugin-log-"));
  roots.push(root);
  return root;
}

/** Run `body` with a log in a folder of its own, away from the test runner's log. */
async function withLog(
  body: (log: PluginLog, root: string) => void | Promise<void>,
  env: Record<string, string> = {},
): Promise<void> {
  const root = makeRoot();
  await withEnv(
    {
      BUN_TEST: undefined,
      NODE_ENV: undefined,
      AFT_LOG_STDERR: undefined,
      AFT_STORAGE_DIR: join(root, "storage"),
      ...env,
    },
    () => body(createPluginLog("[test-tag]"), root),
  );
}

/** Collects what goes to the sink instead of writing it. */
function collectBatches(): string[] {
  const batches: string[] = [];
  spies.push(
    spyOn(RotatingLogSink.prototype, "append").mockImplementation((data) => {
      if (data.length > 0) batches.push(data);
    }),
  );
  return batches;
}

const lineCount = (text: string) => text.split("\n").length - 1;

describe("plugin log lines", () => {
  test("have a fixed format", async () => {
    await withLog(async (log) => {
      log.write("INFO", "started");
      log.write("WARN", "slow call", { ms: 12, tool: "read" }, "ses_1");
      log.write("ERROR", "failed", null);
      log.write("DEBUG", "session only", undefined, "ses_2");
      await log.flush();

      const lines = readFileSync(log.path, "utf8").split("\n");
      const stamp = /^\[\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z\] /;
      expect(lines.slice(0, -1).every((line) => stamp.test(line))).toBe(true);
      expect(lines.map((line) => line.replace(stamp, ""))).toEqual([
        "INFO [test-tag] started",
        'WARN [test-tag] [ses_1] slow call {"ms":12,"tool":"read"}',
        "ERROR [test-tag] failed null",
        "DEBUG [test-tag] [ses_2] session only",
        "",
      ]);
    });
  });

  test("are written even when their data cannot be turned into JSON", async () => {
    await withLog(async (log) => {
      const cycle: Record<string, unknown> = {};
      cycle.self = cycle;
      const throwing = {
        toJSON() {
          throw "no";
        },
      };
      for (const data of [cycle, { big: 1n }, throwing, () => {}]) {
        log.write("WARN", "odd data", data);
      }
      await log.flush();

      const lines = readFileSync(log.path, "utf8").trimEnd().split("\n");
      expect(lines).toHaveLength(4);
      for (const line of lines) expect(line).toContain("WARN [test-tag] odd data");
      expect(lines[1]).toEndWith('"data left out, it cannot be written as JSON (TypeError)"');
    });
  });
});

describe("plugin log batches", () => {
  test("go to the file together once a few dozen lines wait", async () => {
    const batches = collectBatches();
    await withLog((log) => {
      for (let i = 0; i < 39; i++) log.write("INFO", `line ${i}`);
      expect(batches).toEqual([]);
      log.write("INFO", "line 39");
      expect(batches.map(lineCount)).toEqual([40]);
    });
  });

  test("wait for at most half a second and never hold the process", async () => {
    const batches = collectBatches();
    const timers: { fire: () => void; delay: number; held: boolean }[] = [];
    spies.push(
      spyOn(globalThis, "clearTimeout").mockImplementation(() => {}),
      spyOn(globalThis, "setTimeout").mockImplementation(((fire: () => void, delay: number) => {
        const timer = { fire, delay, held: true };
        timers.push(timer);
        return {
          unref() {
            timer.held = false;
          },
        };
      }) as never),
    );
    await withLog((log) => {
      log.write("INFO", "first");
      log.write("INFO", "second");
      // The second line did not start the wait again.
      expect(timers).toHaveLength(1);
      expect(timers[0].delay).toBeLessThanOrEqual(500);
      expect(timers[0].held).toBe(false);
      expect(batches).toEqual([]);

      timers[0].fire();
      expect(batches.map(lineCount)).toEqual([2]);
      log.write("INFO", "third");
      expect(timers).toHaveLength(2);
    });
  });

  test("lose only the huge line that the sink refuses", async () => {
    await withLog(async (log) => {
      log.write("INFO", "before");
      log.write("INFO", "x".repeat(2 * 1024 * 1024));
      log.write("INFO", "after");
      await log.flush();
      const text = readFileSync(log.path, "utf8");
      expect(text).toContain("[test-tag] before\n");
      expect(text).toContain("[test-tag] after\n");
    });
  });
});

describe("plugin log flush", () => {
  test("a second call during a flush waits for the file, too", async () => {
    await withLog(async (log) => {
      log.write("INFO", "one");
      void log.flush();
      // Nothing new waits here, but the first line is not in the file yet.
      expect(existsSync(log.path)).toBe(false);
      await log.flush();
      expect(readFileSync(log.path, "utf8")).toContain("[test-tag] one\n");

      log.write("INFO", "two");
      void log.flush();
      log.write("INFO", "three");
      await log.flush();
      expect(lineCount(readFileSync(log.path, "utf8"))).toBe(3);
    });
  });

  test("resolves when the file cannot be written", async () => {
    spies.push(spyOn(process.stderr, "write").mockImplementation(() => true));
    await withLog(async (log, root) => {
      writeFileSync(join(root, "storage"), "a file where the log folder should be");
      log.write("ERROR", "nowhere to go");
      await log.flush();
      log.write("ERROR", "still nowhere to go");
      await log.flush();
      expect(existsSync(log.path)).toBe(false);
    });
  });
});

describe("AFT_LOG_STDERR=1", () => {
  test("sends each line to stderr at once and not to the file", async () => {
    const lines: string[] = [];
    spies.push(
      spyOn(process.stderr, "write").mockImplementation((text) => {
        lines.push(String(text));
        return true;
      }),
    );
    await withLog(
      async (log) => {
        log.write("WARN", "to stderr", { a: 1 }, "ses_1");
        expect(lines).toHaveLength(1);
        expect(lines[0]).toEndWith('Z] WARN [test-tag] [ses_1] to stderr {"a":1}\n');
        await log.flush();
        expect(existsSync(log.path)).toBe(false);
      },
      { AFT_LOG_STDERR: "1" },
    );
  });

  test("survives a stderr that throws", async () => {
    const write = spyOn(process.stderr, "write").mockImplementation(() => {
      throw new Error("closed");
    });
    spies.push(write);
    await withLog((log) => log.write("ERROR", "lost"), { AFT_LOG_STDERR: "1" });
    expect(write).toHaveBeenCalledTimes(1);
  });
});

describe("a stderr whose reader is gone does not end the process", () => {
  /** Log and flush in a process whose stderr was closed at the other end. */
  async function logWithoutReader(env: Record<string, string>) {
    const child = spawn(
      process.execPath,
      [
        "-e",
        `
        import { createPluginLog } from "./src/plugin-log.ts";
        const log = createPluginLog("[test-tag]");
        process.stdin.once("data", async () => {
          for (let i = 0; i < 3; i++) log.write("ERROR", "nobody reads this");
          await log.flush();
          setTimeout(() => { console.log("alive"); process.exit(0); }, 50);
        });
      `,
      ],
      {
        cwd: join(import.meta.dir, "../.."),
        env: { ...process.env, BUN_TEST: "1", ...env },
        stdio: "pipe",
      },
    );
    let output = "";
    child.stdout.on("data", (chunk) => {
      output += chunk;
    });
    child.stderr.destroy();
    await once(child.stderr, "close");
    child.stdin.end("go\n");
    const [code] = await once(child, "close");
    return { code, output };
  }

  test("when the lines go to stderr", async () => {
    const result = await logWithoutReader({ TMPDIR: makeRoot(), AFT_LOG_STDERR: "1" });
    expect(result).toEqual({ code: 0, output: "alive\n" });
  });

  test("when the log file cannot be written and that is reported on stderr", async () => {
    const obstacle = join(makeRoot(), "a-file");
    writeFileSync(obstacle, "");
    const result = await logWithoutReader({ TMPDIR: obstacle, AFT_LOG_STDERR: "0" });
    expect(result).toEqual({ code: 0, output: "alive\n" });
  });
});
