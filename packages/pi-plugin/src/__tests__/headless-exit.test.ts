/// <reference path="../bun-test.d.ts" />

/**
 * A headless `pi -p` run must exit once Pi has fired `session_shutdown`.
 *
 * GitHub issue #336: with aft-pi loaded, `pi -p` printed its answer within a
 * few seconds but the process lived on for another minute (and forever with a
 * second extension installed). These tests run the real extension in a child
 * process (see fixtures/headless-exit-harness.ts), shut the session down while
 * eager warmup is waiting for ONNX Runtime, and check that the host exits.
 * A second suite sends SIGTERM to a host that has another SIGTERM listener
 * which never exits, and checks the plugin still ends the process. A last
 * suite loads the extension with no session at all, the way `omp plugin
 * install` and `omp plugin upgrade` validate it (issue #389), and checks the
 * process still ends on its own.
 */

import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { __test__ } from "../index.js";

/** How long the process may live after its shutdown hook returned. */
const EXIT_BOUND_MS = 5_000;
/** When to stop waiting and kill a child that is evidently not going to exit. */
const HANG_KILL_MS = 15_000;
// Each notification test spawns a harness process; on a loaded runner it can take
// longer than bun's 5 s default to finish, so allow more than the 15 s rescue kill.
const SUBPROCESS_TEST_MS = 30_000;

interface HarnessRun {
  events: Array<{ name: string; detail: string; at: number }>;
  exitedAfterShutdownMs: number | null;
  killedAsHung: boolean;
  stderr: string;
}

const tempDirs: string[] = [];
let runPromise: Promise<HarnessRun> | undefined;

/** Build a throwaway HOME/XDG/project sandbox and start the harness in it. */
function spawnHarness(
  mode:
    | "session-shutdown"
    | "sigterm"
    | "subagent"
    | "plugin-validate"
    | "session-warmup"
    | "session-repeat"
    | "notification-upgrade"
    | "notification-headless"
    | "notification-retry"
    | "notification-log-retry",
) {
  const tempDir = mkdtempSync(join(tmpdir(), "aft-pi-headless-exit-"));
  tempDirs.push(tempDir);
  const projectDir = join(tempDir, "project");
  const configDir = join(tempDir, "config");
  mkdirSync(projectDir, { recursive: true });
  mkdirSync(join(configDir, "cortexkit"), { recursive: true });
  writeFileSync(join(projectDir, "a.ts"), "export const a = 1;\n");
  writeFileSync(join(configDir, "cortexkit", "aft.jsonc"), '{ "indexes": { "semantic": true } }');

  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) env[key] = value;
  }
  delete env.AFT_CACHE_DIR;
  Object.assign(env, {
    HOME: join(tempDir, "home"),
    XDG_CONFIG_HOME: configDir,
    XDG_CACHE_HOME: join(tempDir, "cache"),
    XDG_DATA_HOME: join(tempDir, "data"),
    XDG_STATE_HOME: join(tempDir, "state"),
    HARNESS_PLUGIN: resolve(import.meta.dir, "../index.ts"),
    HARNESS_MODE: mode,
  });
  if (mode.startsWith("notification-")) {
    const storage = join(tempDir, "storage");
    mkdirSync(join(storage, "pi"), { recursive: true });
    writeFileSync(join(storage, "pi", "last_announced_version"), "0.1.0");
    env.AFT_STORAGE_DIR = storage;
    writeFileSync(
      join(configDir, "cortexkit", "aft.jsonc"),
      '{ "indexes": { "semantic": false }, "lsp": { "auto_install": false } }',
    );
  }
  if (mode === "subagent") env.MAGIC_CONTEXT_PI_SUBAGENT = "1";
  else delete env.MAGIC_CONTEXT_PI_SUBAGENT;
  if (mode === "notification-log-retry") env.AFT_LOG_STDERR = "1";

  const child = spawn(
    process.execPath,
    ["run", resolve(import.meta.dir, "fixtures/headless-exit-harness.ts")],
    { cwd: projectDir, env, stdio: ["ignore", "pipe", "pipe"] },
  );
  return { child };
}

function runHarness(): Promise<HarnessRun> {
  runPromise ??= new Promise<HarnessRun>((resolveRun, rejectRun) => {
    const { child } = spawnHarness("session-shutdown");
    const run: HarnessRun = {
      events: [],
      exitedAfterShutdownMs: null,
      killedAsHung: false,
      stderr: "",
    };
    let shutdownAt: number | null = null;
    let hangTimer: ReturnType<typeof setTimeout> | undefined;
    let stdoutBuf = "";
    child.stdout.on("data", (chunk) => {
      stdoutBuf += String(chunk);
      let newline = stdoutBuf.indexOf("\n");
      while (newline >= 0) {
        const line = stdoutBuf.slice(0, newline);
        stdoutBuf = stdoutBuf.slice(newline + 1);
        newline = stdoutBuf.indexOf("\n");
        const match = /^EVENT (\S+) ?(.*)$/.exec(line);
        if (!match) continue;
        const event = { name: match[1] ?? "", detail: match[2] ?? "", at: Date.now() };
        run.events.push(event);
        if (event.name === "shutdown-done") {
          shutdownAt = event.at;
          hangTimer = setTimeout(() => {
            run.killedAsHung = true;
            child.kill("SIGKILL");
          }, HANG_KILL_MS);
        }
      }
    });
    child.stderr.on("data", (chunk) => {
      run.stderr = (run.stderr + String(chunk)).slice(-4_000);
    });
    // Covers a harness that never reaches shutdown at all.
    const overallTimer = setTimeout(() => {
      run.killedAsHung = true;
      child.kill("SIGKILL");
    }, 60_000);
    child.on("error", rejectRun);
    child.on("exit", () => {
      clearTimeout(overallTimer);
      clearTimeout(hangTimer);
      if (shutdownAt !== null && !run.killedAsHung) {
        run.exitedAfterShutdownMs = Date.now() - shutdownAt;
      }
      resolveRun(run);
    });
  });
  return runPromise;
}

interface SigtermRun {
  events: string[];
  exitCode: number | null;
  exitSignal: NodeJS.Signals | null;
  exitedAfterSignalMs: number | null;
  killedAsHung: boolean;
  stderr: string;
}

/** Longest the process may live after SIGTERM: the plugin's bound plus slack. */
const SIGTERM_EXIT_BOUND_MS = 8_000;
function runSigtermHarness(): Promise<SigtermRun> {
  return new Promise<SigtermRun>((resolveRun, rejectRun) => {
    const { child } = spawnHarness("sigterm");
    const run: SigtermRun = {
      events: [],
      exitCode: null,
      exitSignal: null,
      exitedAfterSignalMs: null,
      killedAsHung: false,
      stderr: "",
    };
    let signalledAt: number | null = null;
    let hangTimer: ReturnType<typeof setTimeout> | undefined;
    let stdoutBuf = "";
    child.stdout.on("data", (chunk) => {
      stdoutBuf += String(chunk);
      let newline = stdoutBuf.indexOf("\n");
      while (newline >= 0) {
        const line = stdoutBuf.slice(0, newline);
        stdoutBuf = stdoutBuf.slice(newline + 1);
        newline = stdoutBuf.indexOf("\n");
        const match = /^EVENT (\S+)/.exec(line);
        if (!match) continue;
        run.events.push(match[1] ?? "");
        if (match[1] === "awaiting-signal") {
          signalledAt = Date.now();
          child.kill("SIGTERM");
          hangTimer = setTimeout(() => {
            run.killedAsHung = true;
            child.kill("SIGKILL");
          }, HANG_KILL_MS);
        }
      }
    });
    child.stderr.on("data", (chunk) => {
      run.stderr = (run.stderr + String(chunk)).slice(-4_000);
    });
    const overallTimer = setTimeout(() => {
      run.killedAsHung = true;
      child.kill("SIGKILL");
    }, 60_000);
    child.on("error", rejectRun);
    child.on("exit", (code, signal) => {
      clearTimeout(overallTimer);
      clearTimeout(hangTimer);
      run.exitCode = code;
      run.exitSignal = signal;
      if (signalledAt !== null && !run.killedAsHung) {
        run.exitedAfterSignalMs = Date.now() - signalledAt;
      }
      resolveRun(run);
    });
  });
}

// Removing the sandboxes can be slow on a loaded machine (the full workspace
// suite runs packages in parallel), so allow more than the default hook time.
afterAll(() => {
  for (const dir of tempDirs) rmSync(dir, { recursive: true, force: true });
}, 30_000);

const eventsAfterShutdown = (run: HarnessRun) => {
  const index = run.events.findIndex((event) => event.name === "shutdown-done");
  return index < 0 ? [] : run.events.slice(index + 1);
};

describe.skipIf(process.platform === "win32")(
  "headless Pi run exits after session_shutdown",
  () => {
    test("the process exits promptly once session_shutdown returns with eager warmup pending", async () => {
      const run = await runHarness();
      const names = run.events.map((event) => event.name);
      expect(names.indexOf("onnx-prepare")).toBeGreaterThan(-1);
      expect(names.indexOf("shutdown-done")).toBeGreaterThan(names.indexOf("onnx-prepare"));
      expect(names).toContain("shutdown-done");
      if (run.killedAsHung) console.error(`harness stderr tail:\n${run.stderr}`);
      expect(run.killedAsHung).toBe(false);
      expect(run.exitedAfterShutdownMs).not.toBeNull();
      expect(run.exitedAfterShutdownMs ?? Number.POSITIVE_INFINITY).toBeLessThan(EXIT_BOUND_MS);
    }, 70_000);

    test("nothing revives the bridge pool or spawns a bridge after session_shutdown", async () => {
      const run = await runHarness();
      const late = eventsAfterShutdown(run).filter(
        (event) => event.name === "pool-revived" || event.name === "bridge-spawn",
      );
      expect(late).toEqual([]);
    }, 70_000);
  },
);

describe.skipIf(process.platform === "win32")("SIGTERM ends a Pi host running the plugin", () => {
  // Pi's signal-exit listener only re-raises when it is the only listener, so
  // with AFT's handler present nobody else exits the process: AFT must.
  test("exits with 143 within the bound even when another SIGTERM listener never exits", async () => {
    const run = await runSigtermHarness();
    expect(run.events).toContain("awaiting-signal");
    expect(run.events).toContain("host-listener-called");
    if (run.killedAsHung) console.error(`harness stderr tail:\n${run.stderr}`);
    expect(run.killedAsHung).toBe(false);
    expect({ code: run.exitCode, signal: run.exitSignal }).toEqual({ code: 143, signal: null });
    expect(run.exitedAfterSignalMs ?? Number.POSITIVE_INFINITY).toBeLessThan(SIGTERM_EXIT_BOUND_MS);
  }, 70_000);
});

interface SubagentRun {
  events: Array<{ name: string; detail: string }>;
  exitCode: number | null;
  killedAsHung: boolean;
  stderr: string;
}

function runSubagentHarness(): Promise<SubagentRun> {
  return new Promise<SubagentRun>((resolveRun, rejectRun) => {
    const { child } = spawnHarness("subagent");
    const run: SubagentRun = {
      events: [],
      exitCode: null,
      killedAsHung: false,
      npmPid: null,
    };
    let stdoutBuf = "";
    child.stdout.on("data", (chunk) => {
      stdoutBuf += String(chunk);
      let newline = stdoutBuf.indexOf("\n");
      while (newline >= 0) {
        const line = stdoutBuf.slice(0, newline);
        stdoutBuf = stdoutBuf.slice(newline + 1);
        newline = stdoutBuf.indexOf("\n");
        const match = /^EVENT (\S+) ?(.*)$/.exec(line);
        if (match) run.events.push({ name: match[1] ?? "", detail: match[2] ?? "" });
      }
    });
    child.stderr.on("data", (chunk) => {
      run.stderr = (run.stderr + String(chunk)).slice(-4_000);
    });
    const overallTimer = setTimeout(() => {
      run.killedAsHung = true;
      child.kill("SIGKILL");
    }, 45_000);
    child.on("error", rejectRun);
    child.on("exit", (code) => {
      clearTimeout(overallTimer);
      run.exitCode = code;
      resolveRun(run);
    });
  });
}

let subagentRunPromise: Promise<SubagentRun> | undefined;
const subagentRun = () => {
  subagentRunPromise ??= runSubagentHarness();
  return subagentRunPromise;
};
const eventsBefore = (run: SubagentRun, marker: string) => {
  const index = run.events.findIndex((event) => event.name === marker);
  return index < 0 ? run.events : run.events.slice(0, index);
};

describe.skipIf(process.platform === "win32")(
  "pi-magic-context subagent (MAGIC_CONTEXT_PI_SUBAGENT=1)",
  () => {
    test("startup runs no warmup or ONNX Runtime preparation", async () => {
      const run = await subagentRun();
      if (run.killedAsHung || run.exitCode !== 0) console.error(`harness stderr:\n${run.stderr}`);
      expect(run.events.map((event) => event.name)).toContain("startup-quiet");
      const startup = eventsBefore(run, "startup-quiet").map((event) => event.name);
      expect(startup).not.toContain("bridge-spawn");
      expect(startup).not.toContain("onnx-prepare");
    }, 60_000);

    test("an AFT tool call still reaches a lazily spawned bridge", async () => {
      const run = await subagentRun();
      const afterStartup = run.events.slice(
        run.events.findIndex((event) => event.name === "startup-quiet") + 1,
      );
      expect(afterStartup.map((event) => [event.name, event.detail.split(" ")[1] ?? ""])).toEqual(
        expect.arrayContaining([
          ["bridge-spawn", "tool=outline"],
          ["bridge-tool-call", ""],
        ]),
      );
      expect(run.events.find((event) => event.name === "bridge-tool-call")?.detail).toBe("outline");
      expect(run.events.find((event) => event.name === "tool-result")?.detail).toContain(
        "outline ok",
      );
      expect(run.killedAsHung).toBe(false);
      expect(run.exitCode).toBe(0);
    }, 60_000);
  },
);

interface ValidateRun {
  events: Array<{ name: string; detail: string }>;
  exitCode: number | null;
  exitedAfterValidateMs: number | null;
  killedAsHung: boolean;
  stderr: string;
}

/**
 * Load the extension the way `omp plugin install` / `omp plugin upgrade`
 * validates it (GitHub issue #389): the factory runs, no session event ever
 * fires, and the command's main() returns. Times how long the process lives
 * after the factory returned.
 */
function runValidateHarness(
  mode: "plugin-validate" | "session-warmup" | "session-repeat" = "plugin-validate",
): Promise<ValidateRun> {
  return new Promise<ValidateRun>((resolveRun, rejectRun) => {
    const { child } = spawnHarness(mode);
    const run: ValidateRun = {
      events: [],
      exitCode: null,
      exitedAfterValidateMs: null,
      killedAsHung: false,
      stderr: "",
    };
    let validatedAt: number | null = null;
    let hangTimer: ReturnType<typeof setTimeout> | undefined;
    let stdoutBuf = "";
    child.stdout.on("data", (chunk) => {
      stdoutBuf += String(chunk);
      let newline = stdoutBuf.indexOf("\n");
      while (newline >= 0) {
        const line = stdoutBuf.slice(0, newline);
        stdoutBuf = stdoutBuf.slice(newline + 1);
        newline = stdoutBuf.indexOf("\n");
        const match = /^EVENT (\S+) ?(.*)$/.exec(line);
        if (!match) continue;
        run.events.push({ name: match[1] ?? "", detail: match[2] ?? "" });
        if (match[1] === "validate-done") {
          validatedAt = Date.now();
          hangTimer = setTimeout(() => {
            run.killedAsHung = true;
            child.kill("SIGKILL");
          }, HANG_KILL_MS);
        }
      }
    });
    child.stderr.on("data", (chunk) => {
      run.stderr = (run.stderr + String(chunk)).slice(-4_000);
    });
    const overallTimer = setTimeout(() => {
      run.killedAsHung = true;
      child.kill("SIGKILL");
    }, 45_000);
    child.on("error", rejectRun);
    child.on("exit", (code) => {
      clearTimeout(overallTimer);
      clearTimeout(hangTimer);
      run.exitCode = code;
      if (validatedAt !== null && !run.killedAsHung) {
        run.exitedAfterValidateMs = Date.now() - validatedAt;
      }
      resolveRun(run);
    });
  });
}

let validateRunPromise: Promise<ValidateRun> | undefined;
const validateRun = () => {
  validateRunPromise ??= runValidateHarness();
  return validateRunPromise;
};

describe.skipIf(process.platform === "win32")(
  "loading the extension with no session (omp plugin install / upgrade)",
  () => {
    test("the process exits on its own within the bound once the factory returned", async () => {
      const run = await validateRun();
      if (run.killedAsHung || run.exitCode !== 0) console.error(`harness stderr:\n${run.stderr}`);
      expect(run.events.map((event) => event.name)).toContain("validate-done");
      expect(run.killedAsHung).toBe(false);
      expect(run.exitCode).toBe(0);
      expect(run.exitedAfterValidateMs ?? Number.POSITIVE_INFINITY).toBeLessThan(EXIT_BOUND_MS);
    }, 60_000);

    test("no bridge or ONNX Runtime preparation starts without a session", async () => {
      const run = await validateRun();
      const names = run.events.map((event) => event.name);
      expect(names).not.toContain("bridge-spawn");
      expect(names).not.toContain("onnx-prepare");
    }, 60_000);
  },
);

describe.skipIf(process.platform === "win32")("a real session still warms its bridge", () => {
  test("session_start spawns the warmup bridge before any tool call", async () => {
    const run = await runValidateHarness("session-warmup");
    if (run.killedAsHung || run.exitCode !== 0) console.error(`harness stderr:\n${run.stderr}`);
    const names = run.events.map((event) => event.name);
    const sessionStarted = names.indexOf("session-start-fired");
    const warmupSpawn = run.events.findIndex(
      (event) => event.name === "bridge-spawn" && event.detail.endsWith("command=status"),
    );
    // Nothing spawns while the factory runs; the warmup follows session_start.
    expect(names.indexOf("bridge-spawn")).toBe(warmupSpawn);
    expect(sessionStarted).toBeGreaterThan(names.indexOf("plugin-ready"));
    expect(warmupSpawn).toBeGreaterThan(sessionStarted);
    expect(names).not.toContain("bridge-tool-call");
    const overrides = run.events.find((event) => event.name === "configure-override-keys");
    expect(overrides).toBeDefined();
    const keys = JSON.parse(overrides?.detail ?? "[]") as string[];
    expect(keys).toContain("config");
    for (const key of ["lsp_paths_extra", "lsp_auto_install_binaries", "lsp_inflight_installs"]) {
      expect(keys).not.toContain(key);
    }
    expect(run.killedAsHung).toBe(false);
    expect(run.exitCode).toBe(0);
  }, 60_000);
});

describe.skipIf(process.platform === "win32")("session startup runs once per process", () => {
  test("later session_start and before_agent_start events start no second warmup", async () => {
    const run = await runValidateHarness("session-repeat");
    if (run.killedAsHung || run.exitCode !== 0) console.error(`harness stderr:\n${run.stderr}`);
    const names = run.events.map((event) => event.name);
    // The later signals really were delivered, after the first warmup.
    expect(names.indexOf("second-session-start-fired")).toBeGreaterThan(
      names.indexOf("warmup-observed"),
    );
    expect(names.indexOf("shutdown-done")).toBeGreaterThan(
      names.indexOf("second-session-start-fired"),
    );
    const statusSends = run.events.filter(
      (event) => event.name === "bridge-send" && event.detail === "command=status",
    );
    expect(statusSends).toHaveLength(1);
    expect(names.filter((name) => name === "onnx-prepare")).toHaveLength(1);
    expect(run.killedAsHung).toBe(false);
    expect(run.exitCode).toBe(0);
  }, 60_000);
});

describe.skipIf(process.platform === "win32")("approved session UI binding", () => {
  async function notifications(
    mode:
      | "notification-upgrade"
      | "notification-headless"
      | "notification-retry"
      | "notification-log-retry",
  ) {
    const { child } = spawnHarness(mode);
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += String(chunk);
    });
    child.stderr.on("data", (chunk) => {
      stderr += String(chunk);
    });
    const rescue = setTimeout(() => child.kill("SIGKILL"), HANG_KILL_MS);
    const code = await new Promise<number | null>((resolve) => child.on("close", resolve));
    clearTimeout(rescue);
    return { code, stdout, stderr };
  }

  test(
    "factory without UI delivers the release announcement through session context",
    async () => {
      const run = await notifications("notification-upgrade");
      expect(run.code).toBe(0);
      const toasts = run.stdout.split("\n").filter((line) => line.startsWith("EVENT ui-toast "));
      expect(toasts).toHaveLength(1);
      const toast = JSON.parse(toasts[0]?.slice("EVENT ui-toast ".length) ?? "null") as {
        sessionId: string;
        message: string;
        type: string;
      };
      // The dialog names the announcement release, not the package version:
      // a patch release keeps the last minor's announcement.
      const version = __test__.announcementVersion;
      expect(toast.sessionId).toBe("harness-session");
      expect(toast.type).toBe("info");
      expect(toast.message).toContain(`v${version}:`);
      expect(run.stdout).toContain(`EVENT announcement-marker ${version}`);
    },
    SUBPROCESS_TEST_MS,
  );

  test(
    "real headless context with callable UI preserves pending upgrade",
    async () => {
      const run = await notifications("notification-headless");
      expect(run.code).toBe(0);
      expect(run.stdout).not.toContain("EVENT ui-toast ");
      expect(run.stdout).toContain("EVENT announcement-marker 0.1.0");
    },
    SUBPROCESS_TEST_MS,
  );

  test(
    "pending announcements retry once on a later UI context",
    async () => {
      const run = await notifications("notification-retry");
      expect(run.code).toBe(0);
      expect(run.stdout).toContain("EVENT pending-marker 0.1.0");
      const toasts = run.stdout
        .split("\n")
        .filter((line) => line.startsWith("EVENT ui-toast "))
        .map((line) => JSON.parse(line.slice("EVENT ui-toast ".length)));
      expect(toasts.map((toast) => [toast.sessionId, toast.type])).toEqual([
        ["retry-session", "info"],
      ]);
    },
    SUBPROCESS_TEST_MS,
  );

  test(
    "headless announcement retries log once and deliver once when UI becomes available",
    async () => {
      const run = await notifications("notification-log-retry");
      expect(run.code).toBe(0);
      expect(run.stdout).toContain("EVENT headless-turns-done");
      expect(run.stdout).toContain("EVENT ui-turns-done");
      expect(run.stdout.split("EVENT headless-turns-done")[0]).not.toContain("EVENT ui-toast ");
      const announcementLogs = run.stderr.match(/\] INFO \[aft-pi\] 🔧 AFT: ✨ v[^\r\n]+:/g);
      expect(announcementLogs).toHaveLength(1);
      const announcements = run.stdout
        .split("\n")
        .filter((line) => line.startsWith("EVENT ui-toast "))
        .map((line) => JSON.parse(line.slice("EVENT ui-toast ".length)))
        .filter((toast) => toast.type === "info" && toast.message.startsWith("🔧 AFT: ✨"));
      expect(announcements).toHaveLength(1);
      expect(announcements[0]?.sessionId).toBe("retry-session");
      const version = __test__.announcementVersion;
      expect(announcements[0]?.message).toContain(`v${version}:`);
      expect(run.stdout).toContain(`EVENT announcement-marker ${version}`);
    },
    SUBPROCESS_TEST_MS,
  );
});
