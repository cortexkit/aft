/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import type { ChildProcess } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, unlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setActiveLogger } from "../active-logger.js";
import { binaryContentHash, writeBinaryIdentitySidecar } from "../binary-identity.js";
import {
  BinaryBridge,
  BridgeTransportUnavailableError,
  BridgeTransportUnknownOutcomeError,
  externalTerminationSignal,
  isBridgeTransportTimeout,
} from "../bridge.js";
import type { Logger, LogMeta } from "../logger.js";
import { BridgePool } from "../pool.js";
import { findBinarySync } from "../resolver.js";
import { cachedExecutable, linkCachedExecutable } from "./test-utils/cached-executable.js";
import { acquireEnv } from "./test-utils/env-guard.js";
import { ManualClock } from "./test-utils/manual-clock.js";

let workDir: string;

beforeEach(() => {
  workDir = mkdtempSync(join(tmpdir(), "aft-bridge-transport-"));
});

afterEach(() => {
  rmSync(workDir, { recursive: true, force: true });
});

function writeExecutable(_name: string, source: string): string {
  return cachedExecutable(source);
}

describe("BinaryBridge transport regressions", () => {
  test.skipIf(process.platform === "win32")(
    "signal exit releases background work and leaves the replacement idle",
    async () => {
      const script = writeExecutable(
        "signal-background.js",
        `#!/usr/bin/env node
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, command } = JSON.parse(line);
  const task = command === "bash" ? { task_id: "old-task", status: "running" } : {};
  process.stdout.write(JSON.stringify({ id, success: true, ...task }) + "\\n");
});
`,
      );
      const pool = new BridgePool(script, { maxPoolSize: 1, idleTimeoutMs: Infinity });
      const bridge = pool.getBridge(workDir);
      const state = bridge as unknown as { process: ChildProcess; processLoopReferenced: boolean };
      const killWithBackgroundWork = async () => {
        await bridge.send("bash", { session_id: "session" });
        expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);
        const child = state.process;
        const exited = once(child, "exit");
        process.kill(child.pid!, "SIGTERM");
        await exited;
        expect(bridge.isAlive()).toBe(false);
        expect(bridge.restartCount).toBe(0);
        expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
        return child;
      };
      try {
        const old = await killWithBackgroundWork();
        expect((await bridge.send("version")).success).toBe(true);
        expect(state.process).not.toBe(old);
        expect(state.processLoopReferenced).toBe(false);
        await killWithBackgroundWork();
        pool.getBridge(join(workDir, "other"));
        expect(pool.getBridge(workDir)).not.toBe(bridge);
      } finally {
        await pool.shutdown();
      }
    },
  );

  test.skipIf(process.platform === "win32")(
    "caught SIGTERM/SIGINT exiting with 128+signal does not trigger crash auto-restart",
    async () => {
      // Mirrors crates/aft/src/main.rs install_signal_handler, which catches
      // SIGTERM/SIGINT to clean up LSP children and detach bash jobs before
      // exiting with `128 + signal` (so Node sees `code=143/130, signal=null`).
      const script = writeExecutable(
        "caught-signal-exit.js",
        `#!/usr/bin/env node
process.on("SIGTERM", () => process.exit(143));
process.on("SIGINT", () => process.exit(130));
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id } = JSON.parse(line);
  process.stdout.write(JSON.stringify({ id, success: true }) + "\\n");
});
`,
      );
      const bridge = new BinaryBridge(script, workDir, { maxRestarts: 3 });
      const state = bridge as unknown as { process: ChildProcess | null; restartTimer: unknown };
      try {
        for (const [sig, expectedCode] of [
          ["SIGTERM", 143],
          ["SIGINT", 130],
        ] as const) {
          expect((await bridge.send("version")).success).toBe(true);
          const child = state.process!;
          const exited = once(child, "exit");
          process.kill(child.pid!, sig);
          const [exitCode, exitSignal] = await exited;
          expect([exitCode, exitSignal]).toEqual([expectedCode, null]);
          expect(bridge.isAlive()).toBe(false);
          expect(bridge.restartCount).toBe(0);
          expect(state.restartTimer).toBeNull();
          expect(state.process).toBeNull();
        }
        // A later call still recovers on demand after a caught-signal exit.
        expect((await bridge.send("version")).success).toBe(true);
      } finally {
        await bridge.shutdown();
      }
    },
  );

  test("externalTerminationSignal maps raw signals and Unix 128+signal exit codes", () => {
    expect(externalTerminationSignal(null, "SIGTERM", "linux")).toBe("SIGTERM");
    expect(externalTerminationSignal(null, "SIGKILL", "darwin")).toBe("SIGKILL");
    expect(externalTerminationSignal(null, "SIGHUP", "linux")).toBe("SIGHUP");
    expect(externalTerminationSignal(143, null, "darwin")).toBe("SIGTERM");
    expect(externalTerminationSignal(130, null, "linux")).toBe("SIGINT");
    // Uncaught signals (SIGKILL/SIGHUP) arrive with non-null `signal`, not numeric exit codes.
    expect(externalTerminationSignal(129, null, "linux")).toBeNull();
    expect(externalTerminationSignal(137, null, "linux")).toBeNull();
    expect(externalTerminationSignal(1, null, "linux")).toBeNull();
    expect(externalTerminationSignal(101, null, "linux")).toBeNull();
    expect(externalTerminationSignal(0, null, "linux")).toBeNull();
    // On Windows, numeric exit codes are not POSIX 128+signal conventions.
    expect(externalTerminationSignal(143, null, "win32")).toBeNull();
    expect(externalTerminationSignal(null, "SIGTERM", "win32")).toBe("SIGTERM");
  });

  test("new demand waits out crash cooldown even with auto-restarts disabled", async () => {
    const script = writeExecutable(
      "crash-on-demand.js",
      `#!/usr/bin/env node
process.stdin.once("data", () => process.exit(1));
`,
    );
    const clock = new ManualClock();
    const bridge = new BinaryBridge(script, workDir, { maxRestarts: 0, clock });
    const generation = () => (bridge as unknown as { processGeneration: number }).processGeneration;
    try {
      await expect(bridge.send("version")).rejects.toBeInstanceOf(
        BridgeTransportUnknownOutcomeError,
      );
      const firstGeneration = generation();
      clock.advance(99);
      await expect(bridge.send("version")).rejects.toBeInstanceOf(BridgeTransportUnavailableError);
      expect(generation()).toBe(firstGeneration);
      clock.advance(1);
      await expect(bridge.send("version")).rejects.toBeInstanceOf(
        BridgeTransportUnknownOutcomeError,
      );
      expect(generation()).toBe(firstGeneration + 1);
    } finally {
      await bridge.shutdown();
    }
  });

  test("tool_call timeout gives exact guidance for mutations and reads", async () => {
    const script = writeExecutable(
      "tool-timeout.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const req = JSON.parse(buffer.slice(0, newline));
    buffer = buffer.slice(newline + 1);
    if (req.command === "configure") process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });
      const mutations: Array<[string, Record<string, unknown>]> = [
        ...[
          "write",
          "edit",
          "apply_patch",
          "delete",
          "move",
          "ast_replace",
          "ast_grep_replace",
          "bash",
          "future_tool",
        ].map((name): [string, Record<string, unknown>] => [name, {}]),
        ...["add", "remove", "organize"].map((op): [string, Record<string, unknown>] => [
          "import",
          { op },
        ]),
        ...["undo", "restore", "purge", "checkpoint"].map(
          (op): [string, Record<string, unknown>] => ["safety", { op }],
        ),
      ];
      const reads: Array<[string, Record<string, unknown>]> = [
        ["read", {}],
        ["ast_search", {}],
        ["safety", { op: "history" }],
        ["safety", { op: "list" }],
      ];
      const message = async ([name, args]: [string, Record<string, unknown>]) =>
        bridge.toolCall(undefined, name, args, { timeoutMs: 20 }).then(
          () => "resolved",
          (error) => error.message,
        );
      const [mutationMessages, readMessages] = await Promise.all([
        Promise.all(mutations.map(message)),
        Promise.all(reads.map(message)),
      ]);
      for (const text of mutationMessages) {
        expect(text).toBe(
          '[aft-bridge] request "tool_call" timed out after 20ms (bridge busy/under load). The change may still complete; check its result before repeating it.',
        );
      }
      for (const text of readMessages) {
        expect(text).toBe(
          '[aft-bridge] request "tool_call" timed out after 20ms (bridge busy/under load); bridge kept warm — retry. A timed-out mutation may still complete; inspect before repeating it.',
        );
      }
    } finally {
      await bridge.shutdown();
    }
  });

  test("a retiring bridge rejects new work as transport unavailable before dispatch", async () => {
    const bridge = new BinaryBridge(
      writeExecutable("retiring-bridge.js", "#!/usr/bin/env node\n"),
      workDir,
      {
        timeoutMs: 5_000,
        maxRestarts: 0,
      },
    );
    (bridge as unknown as { _retiringDueToBinaryChange: boolean })._retiringDueToBinaryChange =
      true;

    try {
      await expect(bridge.send("ping")).rejects.toBeInstanceOf(BridgeTransportUnavailableError);
      expect(bridge.isAlive()).toBe(false);
    } finally {
      await bridge.shutdown();
    }
  });

  test("binary replacement rejects a request already in flight as outcome unknown", async () => {
    const script = writeExecutable(
      "replacement-pending.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({
        type: "progress",
        request_id: req.id,
        kind: "stdout",
        chunk: "request received",
      }) + "\\n");
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 10_000, maxRestarts: 0 });
    let markStarted: (() => void) | undefined;
    const started = new Promise<void>((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error("stub transport did not receive the call")),
        5_000,
      );
      markStarted = () => {
        clearTimeout(timer);
        resolve();
      };
    });
    const outcome = bridge.send("pending", {}, { onProgress: () => markStarted?.() }).then(
      () => null,
      (error: unknown) => error,
    );

    try {
      await started;
      await (
        bridge as unknown as { replaceCurrentBinary(path: string): Promise<void> }
      ).replaceCurrentBinary("/fixture/replacement-aft");
      expect(await outcome).toBeInstanceOf(BridgeTransportUnknownOutcomeError);
    } finally {
      await bridge.shutdown();
    }
  });

  test("only a successful agent tool rearms the watchdog after a restart", async () => {
    const script = writeExecutable(
      "startup-hang.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", chunk => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const req = JSON.parse(buffer.slice(0, newline));
    buffer = buffer.slice(newline + 1);
    if (["configure", "version", "bash_status", "tool_call"].includes(req.command)) {
      const success = req.name === "fails" ? false : req.name === "no_success" ? undefined : true;
      process.stdout.write(JSON.stringify({id: req.id, success, version: "99.0.0", warnings: []}) + "\\n");
    }
  }
});
`,
    );
    const clock = new ManualClock();
    const bridge = new BinaryBridge(script, workDir, {
      timeoutMs: 1000,
      hangWindowMinMs: 1000,
      hangProbeTimeoutMs: 100,
      maxRestarts: 0,
      clock,
    });
    // An unanswered call, then a second one still waiting when the child has
    // been silent for the 1000 ms window (sent at 700 ms, waiting until 1200).
    // The engine ignores the watchdog's ping, so the probe times out at
    // 1100 ms and the child is killed while the second call waits.
    // Time moves only through the manual clock, so this cannot race the load.
    const silentPair = async (): Promise<string> => {
      const first = bridge.send("silent", {}, { timeoutMs: 100 });
      clock.advance(100);
      await expect(first).rejects.toThrow("timed out");
      clock.advance(600);
      const second = bridge.send("silent", {}, { timeoutMs: 500 }).then(
        () => "resolved",
        (err: unknown) => (err instanceof Error ? err.name : String(err)),
      );
      clock.advance(300);
      clock.advance(200);
      return second;
    };
    try {
      await bridge.send("configure", {}, { timeoutMs: 5000 });
      expect(await silentPair()).toBe("BridgeRestartedError");
      expect(bridge.isAlive()).toBe(false);
      // A successful configure/version on the replacement does not prove that
      // its tools have made it past the same index startup work.
      await bridge.send("configure", {}, { timeoutMs: 5000 });
      await bridge.send("version");
      expect((await bridge.send("bash_status")).success).toBe(true);
      expect(await silentPair()).toBe("Error");
      expect(bridge.isAlive()).toBe(true);
      expect((await bridge.send("tool_call", { name: "fails" })).success).toBe(false);
      expect((await bridge.send("tool_call", { name: "no_success" })).success).toBeUndefined();
      expect(await silentPair()).toBe("Error");
      expect(bridge.isAlive()).toBe(true);
      expect((await bridge.send("tool_call", { name: "outline" })).success).toBe(true);
      expect(await silentPair()).toBe("BridgeRestartedError");
      expect(bridge.isAlive()).toBe(false);
    } finally {
      await bridge.shutdown();
    }
  });

  test("completion drain timeouts never escalate into a startup kill", async () => {
    const script = writeExecutable(
      "drain-hang.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", chunk => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const req = JSON.parse(buffer.slice(0, newline));
    buffer = buffer.slice(newline + 1);
    if (req.command === "configure") process.stdout.write(JSON.stringify({id: req.id, success: true, warnings: []}) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, {
      timeoutMs: 1000,
      maxRestarts: 0,
    });
    try {
      await bridge.send("configure", {}, { timeoutMs: 5000 });
      for (let i = 0; i < 3; i++) {
        await expect(bridge.send("bash_drain_completions", {}, { timeoutMs: 30 })).rejects.toThrow(
          "timed out",
        );
        expect(bridge.isAlive()).toBe(true);
      }
    } finally {
      await bridge.shutdown();
    }
  });
  test("aborting a standalone request sends cancel_request for its wire id", async () => {
    const requestsPath = join(workDir, "abort-requests.ndjson");
    const script = writeExecutable(
      "cancel-request.js",
      `#!/usr/bin/env node
const { appendFileSync } = require("node:fs");
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    appendFileSync(require("node:path").join(process.cwd(), "abort-requests.ndjson"), JSON.stringify(req) + "\\n");
    if (req.command === "tool_call" && req.name === "search" && req.handles_progress === true) {
      process.stdout.write(JSON.stringify({
        type: "progress",
        request_id: req.id,
        kind: "stdout",
        chunk: "embedding-started",
      }) + "\\n");
      continue;
    }
    if (req.command === "cancel_request") {
      const target = req.params && req.params.id;
      process.stdout.write(JSON.stringify({
        id: target,
        success: false,
        code: "request_cancelled",
        message: "Search request cancelled because its route closed.",
      }) + "\\n");
      process.stdout.write(JSON.stringify({ id: req.id, success: true, cancelled: true }) + "\\n");
      continue;
    }
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const controller = new AbortController();
    let markStarted: (() => void) | undefined;
    const started = new Promise<void>((resolve) => {
      markStarted = resolve;
    });

    try {
      const search = bridge.toolCall(
        "abort-session",
        "search",
        { query: "slow embedding" },
        {
          abortSignal: controller.signal,
          onProgress: () => markStarted?.(),
        },
      );
      await started;
      controller.abort();
      const response = await search;
      expect(response).toMatchObject({ success: false, code: "request_cancelled" });

      const requests = readFileSync(requestsPath, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line) as Record<string, unknown>);
      const searchRequest = requests.find(
        (request) => request.command === "tool_call" && request.name === "search",
      );
      const cancelRequest = requests.find((request) => request.command === "cancel_request");
      expect(cancelRequest).toMatchObject({
        params: { id: searchRequest?.id },
      });
      expect(searchRequest?.handles_progress).toBe(true);
      expect(cancelRequest).not.toHaveProperty("handles_progress");
      const registration = { lease: "project-a", format: "hashline" };
      await bridge.send(
        "bash",
        { command: "echo hello", edit_registration: registration },
        { onProgress: () => {} },
      );
      const nativeRequest = readFileSync(requestsPath, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line))
        .at(-1);
      expect(nativeRequest).toMatchObject({
        command: "bash",
        handles_progress: true,
        edit_registration: registration,
        params: { command: "echo hello" },
      });
      expect(nativeRequest.params).not.toHaveProperty("handles_progress");
      expect(nativeRequest.params).not.toHaveProperty("edit_registration");
    } finally {
      await bridge.shutdown();
    }
  });

  test("hashline registration is immutable and session-scoped across concurrent calls", async () => {
    const requestsPath = join(workDir, "requests.ndjson");
    const script = writeExecutable(
      "hashline-registration.js",
      `#!/usr/bin/env node
const { appendFileSync } = require("node:fs");
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    appendFileSync(require("node:path").join(process.cwd(), "requests.ndjson"), JSON.stringify(req) + "\\n");
    process.stdout.write(JSON.stringify({ id: req.id, success: true, text: "ok", warnings: [] }) + "\\n");
  }
});
`,
    );
    const logs: Array<{ message: string; meta?: LogMeta }> = [];
    const logger: Logger = {
      log: (message, meta) => logs.push({ message, meta }),
      warn: () => {},
      error: () => {},
    };
    const pool = new BridgePool(script, {
      idleTimeoutMs: Infinity,
      timeoutMs: 5_000,
      maxRestarts: 0,
      logger,
    });
    pool.setConfigureOverride("harness", "opencode");
    pool.setConfigureOverride("edit_slot_survives", true);

    try {
      await Promise.all([
        pool.toolCall(workDir, { sessionID: "session-a" }, "read", { path: "sample.ts" }),
        pool.toolCall(workDir, { sessionID: "session-b" }, "read", { path: "sample.ts" }),
      ]);

      const requests = readFileSync(requestsPath, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line) as Record<string, unknown>);
      const configure = requests.find((request) => request.command === "configure");
      expect(configure).toMatchObject({ edit_slot_survives: true });
      const toolCalls = requests.filter((request) => request.command === "tool_call");
      expect(toolCalls).toHaveLength(2);
      expect(
        toolCalls
          .map((request) => ({
            session_id: request.session_id,
            edit_slot_survives: request.edit_slot_survives,
          }))
          .sort((left, right) => String(left.session_id).localeCompare(String(right.session_id))),
      ).toEqual([
        { session_id: "session-a", edit_slot_survives: true },
        { session_id: "session-b", edit_slot_survives: true },
      ]);

      const carrierLogs = logs.filter(({ message }) =>
        message.includes(
          "hashline registration carrier transport=ndjson phase=tool_call edit_slot_survives=true",
        ),
      );
      expect(carrierLogs).toHaveLength(2);
      expect(carrierLogs.map(({ meta }) => meta?.sessionId).sort()).toEqual([
        "session-a",
        "session-b",
      ]);
      expect(() => pool.setConfigureOverride("edit_slot_survives", false)).toThrow(
        "edit_slot_survives is write-once",
      );
    } finally {
      await pool.shutdown();
    }
  });

  test("stdout NDJSON decoder preserves multibyte UTF-8 split across chunks", async () => {
    const script = writeExecutable(
      "split-emoji.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let input = "";
process.stdin.on("data", (chunk) => {
  input += chunk;
  const newline = input.indexOf("\\n");
  if (newline === -1) return;
  const line = input.slice(0, newline);
  const req = JSON.parse(line);
  const out = Buffer.from(JSON.stringify({ id: req.id, success: true, version: "1.2.3 🚀" }) + "\\n");
  const emoji = Buffer.from("🚀");
  const splitAt = out.indexOf(emoji) + 1;
  process.stdout.write(out.subarray(0, splitAt));
  setTimeout(() => process.stdout.write(out.subarray(splitAt)), 5);
});
`,
    );
    // Generous transport budget: node spawn alone can take ~300ms on a cold
    // cache, and we have a 5ms intentional delay inside the fixture before
    // the second chunk arrives. Anything under 1s is flaky on shared runners.
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });

    try {
      const response = await bridge.send("version");
      expect(response.version).toBe("1.2.3 🚀");
    } finally {
      await bridge.shutdown();
    }
  });

  test("respawns when child stdin closes before process exit", async () => {
    const script = writeExecutable(
      "closed-stdin.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
setInterval(() => {}, 1_000);
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [], pid: process.pid }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { process: ChildProcess | null };

    try {
      const first = await bridge.send("ping");
      const firstPid = first.pid;
      const staleChild = testBridge.process;
      if (!staleChild?.stdin) throw new Error("bridge child stdin is unavailable");

      const closed = new Promise<void>((resolve) => staleChild.stdin?.once("close", resolve));
      staleChild.stdin.destroy();
      await closed;

      expect(staleChild.exitCode).toBeNull();
      const second = await bridge.send("ping");
      expect(second.pid).not.toBe(firstPid);
    } finally {
      await bridge.shutdown();
    }
  });

  test("invalidates the child after an asynchronous stdin write failure", async () => {
    const script = writeExecutable(
      "write-error.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [], pid: process.pid }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { process: ChildProcess | null };

    try {
      const first = await bridge.send("ping");
      const staleChild = testBridge.process;
      if (!staleChild?.stdin) throw new Error("bridge child stdin is unavailable");

      staleChild.stdin.write = ((_chunk: unknown, callback?: (error?: Error | null) => void) => {
        queueMicrotask(() => callback?.(new Error("simulated EPIPE")));
        return false;
      }) as typeof staleChild.stdin.write;

      await expect(bridge.send("mutate")).rejects.toThrow("simulated EPIPE");
      const second = await bridge.send("ping");
      expect(second.pid).not.toBe(first.pid);
    } finally {
      await bridge.shutdown();
    }
  });

  test("ignores stale child stdout end after replacement owns the buffer", async () => {
    const script = writeExecutable(
      "stale-stdout.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
setInterval(() => {}, 1_000);
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [], pid: process.pid }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as {
      process: ChildProcess | null;
      stdoutPending: string[];
    };

    try {
      await bridge.send("ping");
      const staleChild = testBridge.process;
      if (!staleChild?.stdin) throw new Error("bridge child stdin is unavailable");

      const closed = new Promise<void>((resolve) => staleChild.stdin?.once("close", resolve));
      staleChild.stdin.destroy();
      await closed;
      await bridge.send("ping");

      testBridge.stdoutPending = ['{"id":"replacement"'];
      staleChild.stdout?.emit("end");
      expect(testBridge.stdoutPending).toEqual(['{"id":"replacement"']);
    } finally {
      await bridge.shutdown();
    }
  });

  test("does not carry configure completion across child generations", async () => {
    const script = writeExecutable(
      "configure-generation.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
let configured = false;
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") configured = true;
    process.stdout.write(JSON.stringify({
      id: req.id,
      success: true,
      warnings: [],
      configured,
      pid: process.pid,
    }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as {
      process: ChildProcess | null;
      deliverConfigureWarnings: () => Promise<void>;
    };
    let releaseWarnings: (() => void) | undefined;
    let warningsEntered: (() => void) | undefined;
    const warningGate = new Promise<void>((resolve) => {
      releaseWarnings = resolve;
    });
    const entered = new Promise<void>((resolve) => {
      warningsEntered = resolve;
    });
    testBridge.deliverConfigureWarnings = async () => {
      warningsEntered?.();
      await warningGate;
    };

    try {
      const first = bridge.send("ping");
      await entered;
      const staleChild = testBridge.process;
      if (!staleChild?.stdin) throw new Error("bridge child stdin is unavailable");

      const closed = new Promise<void>((resolve) => staleChild.stdin?.once("close", resolve));
      staleChild.stdin.destroy();
      await closed;
      const second = bridge.send("ping");
      releaseWarnings?.();
      await Promise.allSettled([first, second]);

      const third = await bridge.send("ping");
      expect(third.configured).toBe(true);
    } finally {
      releaseWarnings?.();
      await bridge.shutdown();
    }
  });

  test("invalidates the child when stdin write throws synchronously", async () => {
    const script = writeExecutable(
      "sync-write-error.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [], pid: process.pid }) + "\\n");
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as {
      process: ChildProcess | null;
      pending: Map<string, unknown>;
    };

    try {
      const first = await bridge.send("ping");
      const staleChild = testBridge.process;
      if (!staleChild?.stdin) throw new Error("bridge child stdin is unavailable");
      staleChild.stdin.write = (() => {
        throw new Error("synchronous write failure");
      }) as typeof staleChild.stdin.write;

      await expect(bridge.send("mutate")).rejects.toThrow("synchronous write failure");
      expect(testBridge.pending.size).toBe(0);
      const second = await bridge.send("ping");
      expect(second.pid).not.toBe(first.pid);
    } finally {
      await bridge.shutdown();
    }
  });

  test("single timeout with child stdout activity keeps bridge warm and sibling alive", async () => {
    const script = writeExecutable(
      "alive-starvation.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ type: "status_changed", snapshot: { source: "sibling" } }), 5);
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 80);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { configured: boolean };

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      const timedOutResult = bridge.send("slow", {}, { timeoutMs: 40 }).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      const siblingResult = bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (response) => String(response.command),
        (err) => String(err instanceof Error ? err.message : err),
      );

      const [timedOut, sibling] = await Promise.all([timedOutResult, siblingResult]);

      expect(timedOut).toContain("bridge kept warm");
      expect(sibling).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
      expect(testBridge.configured).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("single silent timeout below hang threshold keeps bridge warm and sibling alive", async () => {
    const script = writeExecutable(
      "single-silent-timeout.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 80);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { configured: boolean };

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      const timedOutResult = bridge.send("slow", {}, { timeoutMs: 30 }).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      const siblingResult = bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (response) => String(response.command),
        (err) => String(err instanceof Error ? err.message : err),
      );

      const [timedOut, sibling] = await Promise.all([timedOutResult, siblingResult]);

      expect(timedOut).toContain("bridge kept warm");
      expect(sibling).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
      expect(testBridge.configured).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  // The hang watchdog's restart and its kill attribution log are covered in
  // bridge-hang-watchdog.test.ts.
  //
  // The same scenario as issue #646's measurement (two silent timeouts from one
  // session, a read from another session and a keep-warm shell call pending),
  // which used to kill the shared bridge and abort both. Each call now settles
  // on its own timer, and nothing is killed.
  test("repeated silent timeouts abort neither siblings nor a keep-warm shell call", async () => {
    const script = writeExecutable(
      "silent-hang.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    }
  }
});
`,
    );
    const logs: Array<{ level: string; message: string; meta?: LogMeta }> = [];
    const logger: Logger = {
      log: (message, meta) => logs.push({ level: "info", message, meta }),
      warn: (message, meta) => logs.push({ level: "warn", message, meta }),
      error: (message, meta) => logs.push({ level: "error", message, meta }),
    };
    const bridge = new BinaryBridge(script, workDir, {
      timeoutMs: 1_000,
      maxRestarts: 0,
      // The shell call's own timeout should settle at its deadline here.
      lateShellReplyGraceMs: 0,
      logger,
    });
    const testBridge = bridge as unknown as { configured: boolean };

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      const first = await bridge
        .toolCall("timeout-session", "first-timeout", {}, { timeoutMs: 20 })
        .then(
          () => "resolved",
          (err) => String(err instanceof Error ? err.message : err),
        );
      expect(first).toContain(
        "The change may still complete; check its result before repeating it.",
      );

      const secondResult = bridge
        .toolCall("timeout-session", "aft_inspect", {}, { timeoutMs: 20 })
        .then(
          () => "resolved",
          (err) => String(err instanceof Error ? err.message : err),
        );
      const siblingResult = bridge
        .toolCall("sibling-session", "read", {}, { timeoutMs: 400 })
        .then<unknown>(
          () => "resolved",
          (err) => err,
        );
      const shellResult = bridge
        .send("bash", { command: "long-running" }, { timeoutMs: 400, keepBridgeOnTimeout: true })
        .then<unknown>(
          () => "resolved",
          (error) => error,
        );
      const [second, sibling, shell] = await Promise.all([
        secondResult,
        siblingResult,
        shellResult,
      ]);

      expect(second).toContain("timed out after 20ms");
      // Each sibling ran out its own budget; neither was cut off by a kill.
      expect(sibling).not.toBeInstanceOf(BridgeTransportUnknownOutcomeError);
      expect(String(sibling instanceof Error ? sibling.message : sibling)).toContain(
        "timed out after 400ms",
      );
      expect(isBridgeTransportTimeout(shell)).toBe(true);
      expect(shell).not.toBeInstanceOf(BridgeTransportUnknownOutcomeError);
      expect(logs.some(({ message }) => message.includes("Bridge killed"))).toBe(false);
      expect(bridge.isAlive()).toBe(true);
      expect(testBridge.configured).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("many silent timeouts in a row keep the bridge warm", async () => {
    const script = writeExecutable(
      "hang-threshold-five.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 80);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, {
      timeoutMs: 1_000,
      maxRestarts: 0,
    });

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      for (let i = 0; i < 4; i++) {
        const msg = await bridge.send(`silent-${i}`, {}, { timeoutMs: 25 }).then(
          () => "resolved",
          (err) => String(err instanceof Error ? err.message : err),
        );
        expect(msg).toContain("bridge kept warm");
        expect(bridge.isAlive()).toBe(true);
      }

      const siblingResult = bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (response) => String(response.command),
        (err) => String(err instanceof Error ? err.message : err),
      );
      expect(await siblingResult).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("passive status polls never kill the bridge, even past the hang threshold (#117)", async () => {
    // Mock a busy bridge: it answers `sibling` but NEVER answers `status`
    // (status queues behind real work and times out). With the DEFAULT hang
    // threshold of 2, two un-flagged timeouts would normally SIGKILL the bridge
    // — issue #117, where sidebar status polls killed the bridge mid-Edit and
    // aborted the user's queued request. `status` is now bridge-side passive:
    // it must keep the bridge warm no matter how many polls time out, and never
    // need an explicit keepBridgeOnTimeout from the caller.
    const script = writeExecutable(
      "busy-status.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 30);
    }
    // status: deliberately never answered (simulates a busy bridge).
  }
});
`,
    );
    // Default threshold (2) + small timeout so the test is fast. Passive caps
    // status at min(80, 5000) = 80ms.
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 80, maxRestarts: 0 });

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      // Five consecutive status timeouts — far past the threshold of 2. None
      // may kill the bridge, and the caller passes NO keepBridgeOnTimeout.
      for (let i = 0; i < 5; i++) {
        const msg = await bridge.send("status", { session_id: "s" }).then(
          () => "resolved",
          (err) => String(err instanceof Error ? err.message : err),
        );
        expect(msg).toContain("timed out");
        expect(msg).not.toContain("restarting");
        expect(bridge.isAlive()).toBe(true);
      }

      // The bridge is still the SAME live process and serves real work.
      const sibling = await bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (r) => String(r.command),
        (err) => String(err instanceof Error ? err.message : err),
      );
      expect(sibling).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("custom timeoutMs is used as default per-request transport budget", async () => {
    const script = writeExecutable(
      "slow-ping.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "ping") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: "ping" }), 120);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 80, maxRestarts: 0 });

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });
      const fastFail = await bridge.send("ping", {}).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      expect(fastFail).toMatch(/timed out after 80ms/);
      expect(bridge.isAlive()).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("successful response between timeouts resets hang escalation", async () => {
    const script = writeExecutable(
      "timeout-reset.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "ok") {
      writeFrame({ id: req.id, success: true, command: req.command });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 80);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { configured: boolean };

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      const first = await bridge.send("first-timeout", {}, { timeoutMs: 20 }).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      expect(first).toContain("bridge kept warm");

      const ok = await bridge.send("ok", {}, { timeoutMs: 500 });
      expect(ok).toMatchObject({ success: true, command: "ok" });

      const timedOutResult = bridge.send("second-timeout", {}, { timeoutMs: 30 }).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      const siblingResult = bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (response) => String(response.command),
        (err) => String(err instanceof Error ? err.message : err),
      );

      const [timedOut, sibling] = await Promise.all([timedOutResult, siblingResult]);

      expect(timedOut).toContain("bridge kept warm");
      expect(sibling).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
      expect(testBridge.configured).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("keepBridgeOnTimeout timeout does not advance hang escalation", async () => {
    const script = writeExecutable(
      "keep-timeout.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "sibling") {
      setTimeout(() => writeFrame({ id: req.id, success: true, command: req.command }), 80);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    const testBridge = bridge as unknown as { configured: boolean };

    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      const keepResult = await bridge
        .send("keep", {}, { timeoutMs: 20, keepBridgeOnTimeout: true })
        .then(
          () => "resolved",
          (err) => String(err instanceof Error ? err.message : err),
        );
      expect(keepResult).toContain('Request "keep"');
      expect(bridge.isAlive()).toBe(true);

      const timedOutResult = bridge.send("ordinary", {}, { timeoutMs: 30 }).then(
        () => "resolved",
        (err) => String(err instanceof Error ? err.message : err),
      );
      const siblingResult = bridge.send("sibling", {}, { timeoutMs: 500 }).then(
        (response) => String(response.command),
        (err) => String(err instanceof Error ? err.message : err),
      );

      const [timedOut, sibling] = await Promise.all([timedOutResult, siblingResult]);

      expect(timedOut).toContain("bridge kept warm");
      expect(sibling).toBe("sibling");
      expect(bridge.isAlive()).toBe(true);
      expect(testBridge.configured).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("keepBridgeOnTimeout rejection is a typed transport-timeout error", async () => {
    // The bash_watch poll loop must distinguish "bridge busy, retry" from a
    // genuine command failure WITHOUT string-matching the message. A keep-warm
    // timeout rejects with BridgeTransportTimeoutError (code transport_timeout);
    // a non-timeout error does not.
    const script = writeExecutable(
      "typed-timeout.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function writeFrame(frame) {
  process.stdout.write(JSON.stringify(frame) + "\\n");
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      writeFrame({ id: req.id, success: true, warnings: [] });
    } else if (req.command === "boom") {
      writeFrame({ id: req.id, success: false, code: "explode", message: "kaboom" });
    }
    // "slow" gets no response → transport timeout.
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 1_000, maxRestarts: 0 });
    try {
      await bridge.send("configure", { project_root: workDir }, { timeoutMs: 5_000 });

      // Keep-warm transport timeout → typed, code transport_timeout.
      const timeoutErr = await bridge
        .send("slow", {}, { timeoutMs: 20, keepBridgeOnTimeout: true })
        .then(
          () => undefined,
          (err) => err,
        );
      expect(isBridgeTransportTimeout(timeoutErr)).toBe(true);
      expect((timeoutErr as { code?: string }).code).toBe("transport_timeout");
      expect(bridge.isAlive()).toBe(true);

      // A genuine command-failure response is NOT a transport timeout — the
      // poll loop must let this propagate, not retry it away.
      const boom = await bridge.send("boom", {}, { keepBridgeOnTimeout: true }).then(
        (response) => response,
        (err) => err,
      );
      expect(isBridgeTransportTimeout(boom)).toBe(false);
    } finally {
      await bridge.shutdown();
    }
  });

  test("caller transport timeout applies to implicit configure and version RPCs", async () => {
    const script = writeExecutable(
      "slow-cold-start.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
function reply(req, body, delay) {
  setTimeout(() => {
    process.stdout.write(JSON.stringify({ id: req.id, ...body }) + "\\n");
  }, delay);
}
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      reply(req, { success: true, warnings: [] }, 120);
    } else if (req.command === "version") {
      reply(req, { success: true, version: "1.0.0" }, 120);
    } else {
      reply(req, { success: true, command: req.command }, 0);
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, {
      timeoutMs: 50,
      maxRestarts: 0,
      minVersion: "1.0.0",
    });

    try {
      // 5s budget proves the same contract (caller's transportTimeoutMs is
      // used for implicit configure + version RPCs instead of the bridge's
      // default 50ms) while tolerating CI/Mac load. Node startup + 2x 120ms
      // server delays could exceed the previous 1s under load.
      const response = await bridge.send("ping", {}, { transportTimeoutMs: 5_000 });
      expect(response).toMatchObject({ success: true, command: "ping" });
    } finally {
      await bridge.shutdown();
    }
  });

  test("explicit configure success marks bridge configured", async () => {
    const script = writeExecutable(
      "explicit-configure.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
let configureCount = 0;
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      configureCount += 1;
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, command: req.command, configureCount }) + "\\n");
    }
  }
});
`,
    );
    const bridge = new BinaryBridge(script, workDir, { timeoutMs: 5_000, maxRestarts: 0 });

    try {
      await bridge.send("configure", { project_root: workDir });
      const response = await bridge.send("ping");
      expect(response).toMatchObject({ success: true, command: "ping", configureCount: 1 });
    } finally {
      await bridge.shutdown();
    }
  });

  test("version RPC success:false rejects when minVersion is set", async () => {
    const bridge = new BinaryBridge("/fake/aft", workDir, { minVersion: "1.0.0" });
    const testBridge = bridge as unknown as {
      send(command: string): Promise<Record<string, unknown>>;
      checkVersion(): Promise<void>;
    };
    testBridge.send = async () => ({ success: false, code: "unknown-command" });

    await expect(testBridge.checkVersion()).rejects.toThrow(/Binary version check failed/);
  });

  test("version RPC missing version rejects when minVersion is set", async () => {
    const bridge = new BinaryBridge("/fake/aft", workDir, { minVersion: "1.0.0" });
    const testBridge = bridge as unknown as {
      send(command: string): Promise<Record<string, unknown>>;
      checkVersion(): Promise<void>;
    };
    testBridge.send = async () => ({ success: true });

    await expect(testBridge.checkVersion()).rejects.toThrow(/did not report a version/);
  });

  test("version mismatch callback can swap binaries and retry the original request once", async () => {
    const compatible = writeExecutable(
      "compatible.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else if (req.command === "version") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, version: "2.0.0" }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, source: "compatible", command: req.command }) + "\\n");
    }
  }
});
`,
    );
    const stale = writeExecutable(
      "stale.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else if (req.command === "version") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, version: "0.1.0" }) + "\\n");
      setTimeout(() => process.exit(1), 25);
    } else {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, source: "stale", command: req.command }) + "\\n");
    }
  }
});
`,
    );
    let mismatchCalls = 0;
    const bridge = new BinaryBridge(stale, workDir, {
      timeoutMs: 5_000,
      maxRestarts: 0,
      minVersion: "1.0.0",
      onVersionMismatch: async (binaryVersion, minVersion) => {
        mismatchCalls++;
        expect(binaryVersion).toBe("0.1.0");
        expect(minVersion).toBe("1.0.0");
        return compatible;
      },
    });

    try {
      const response = await bridge.send("ping");
      expect(response).toMatchObject({ success: true, source: "compatible", command: "ping" });
      expect(mismatchCalls).toBe(1);
    } finally {
      await bridge.shutdown();
    }
  });

  test("pool replaceBinary does not mark the current mismatch bridge as shutting down", async () => {
    const compatible = writeExecutable(
      "pool-compatible.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else if (req.command === "version") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, version: "2.0.0" }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, source: "compatible", command: req.command }) + "\\n");
    }
  }
});
`,
    );
    const stale = writeExecutable(
      "pool-stale.js",
      `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    const req = JSON.parse(line);
    if (req.command === "configure") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
    } else if (req.command === "version") {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, version: "0.1.0" }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({ id: req.id, success: true, source: "stale", command: req.command }) + "\\n");
    }
  }
});
`,
    );

    let pool: BridgePool;
    pool = new BridgePool(stale, {
      timeoutMs: 5_000,
      maxRestarts: 0,
      minVersion: "1.0.0",
      onVersionMismatch: async () => pool.replaceBinary(compatible),
    });

    try {
      const bridge = pool.getBridge(workDir);
      const response = await bridge.send("ping");
      expect(response).toMatchObject({ success: true, source: "compatible", command: "ping" });
    } finally {
      await pool.shutdown();
    }
  });

  test("a spawned bridge fingerprints its binary off-thread and still retires when the binary changes", async () => {
    const echoSource = (label: string) => `#!/usr/bin/env node
// ${label}
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const req = JSON.parse(buffer.slice(0, newline));
    buffer = buffer.slice(newline + 1);
    process.stdout.write(JSON.stringify({ id: req.id, success: true, warnings: [] }) + "\\n");
  }
});
`;
    const binary = linkCachedExecutable(
      join(workDir, "fingerprinted.js"),
      echoSource("first build"),
    );
    const bridge = new BinaryBridge(binary, workDir, { timeoutMs: 5_000, maxRestarts: 0 });
    const internals = bridge as unknown as { spawnedBinaryFingerprint: string | null };
    try {
      await bridge.send("ping");
      // No sidecar: the spawn does not hash synchronously; the fingerprint
      // arrives from the background hash of the spawned file.
      const spawnedHash = createHash("sha256").update(readFileSync(binary)).digest("hex");
      const deadline = Date.now() + 5_000;
      while (internals.spawnedBinaryFingerprint === null && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      expect(internals.spawnedBinaryFingerprint).toBe(spawnedHash);
      expect(bridge.maybeScheduleRespawnForUpdatedBinary(0)).toBe(false);

      // A rebuild replaces the binary at the same path with different bytes.
      unlinkSync(binary);
      symlinkSync(cachedExecutable(echoSource("second build with different bytes")), binary);
      // The first check after the change only starts hashing the new bytes.
      expect(bridge.maybeScheduleRespawnForUpdatedBinary(0)).toBe(false);
      await binaryContentHash(binary);
      expect(bridge.maybeScheduleRespawnForUpdatedBinary(0)).toBe(true);
    } finally {
      await bridge.shutdown();
    }
  });

  test("the handshake still catches a stale binary whose identity sidecar vouches for it", async () => {
    // Resolution trusts a cached binary by its sidecar without running it, so
    // a sidecar that is wrong about the version (hand-edited, or written by a
    // buggy installer) must not let a stale binary serve requests: the
    // bridge's own version handshake is the authoritative check.
    const releaseEnv = await acquireEnv({
      AFT_BINARY_PATH: undefined,
      AFT_CACHE_DIR: join(workDir, "cache"),
      PATH: process.env.PATH,
    });
    let pool: BridgePool | undefined;
    try {
      mkdirSync(join(workDir, "cache", "bin", "v1.0.0"), { recursive: true });
      const cached = join(workDir, "cache", "bin", "v1.0.0", "aft");
      linkCachedExecutable(
        cached,
        `#!/usr/bin/env node
process.stdin.setEncoding("utf8");
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\\n")) !== -1) {
    const req = JSON.parse(buffer.slice(0, newline));
    buffer = buffer.slice(newline + 1);
    const body = req.command === "version" ? { version: "0.1.0" } : req.command === "configure" ? { warnings: [] } : { source: "stale" };
    process.stdout.write(JSON.stringify({ id: req.id, success: true, ...body }) + "\\n");
  }
});
`,
      );
      writeBinaryIdentitySidecar(cached, "1.0.0", "0".repeat(64));

      const resolved = findBinarySync("1.0.0");
      expect(resolved).toBe(cached);

      const mismatches: Array<[string, string]> = [];
      pool = new BridgePool(resolved as string, {
        timeoutMs: 5_000,
        maxRestarts: 0,
        minVersion: "1.0.0",
        onVersionMismatch: async (binaryVersion, minVersion) => {
          mismatches.push([binaryVersion, minVersion]);
          return null;
        },
      });
      await pool
        .getBridge(workDir)
        .send("ping")
        .catch(() => undefined);

      expect(mismatches).toEqual([["0.1.0", "1.0.0"]]);
    } finally {
      await pool?.shutdown();
      releaseEnv();
    }
  });

  test("stderr tail buffers split chunks as logical lines", () => {
    const bridge = new BinaryBridge("/fake/aft", workDir, { maxRestarts: 0 });
    const testBridge = bridge as unknown as {
      onStderrData(data: string): void;
      flushStderrBuffer(): void;
      stderrTail: string[];
    };

    testBridge.onStderrData("first half");
    expect(testBridge.stderrTail).toEqual([]);
    testBridge.onStderrData(" second half\nnext");
    expect(testBridge.stderrTail).toEqual(["[aft] first half second half"]);
    testBridge.flushStderrBuffer();
    expect(testBridge.stderrTail).toEqual(["[aft] first half second half", "[aft] next"]);
  });

  test("configureWarningClients evicts entries after delivery and clears on shutdown", async () => {
    const delivered: unknown[] = [];
    const bridge = new BinaryBridge("/fake/aft", workDir, {
      onConfigureWarnings: (context) => {
        delivered.push(context.client);
      },
    });
    const testBridge = bridge as unknown as {
      configureWarningClients: Map<string, unknown>;
      handleConfigureWarningsFrame(frame: Record<string, unknown>): Promise<void>;
      shutdown(): Promise<void>;
    };
    testBridge.configureWarningClients.set("s1", { name: "client-1" });
    testBridge.configureWarningClients.set("s2", { name: "client-2" });
    testBridge.configureWarningClients.set("s3", { name: "client-3" });

    for (const session_id of ["s1", "s2", "s3"]) {
      await testBridge.handleConfigureWarningsFrame({
        type: "configure_warnings",
        session_id,
        warnings: [{ code: "large_repo", message: session_id }],
      });
    }

    expect(delivered).toHaveLength(3);
    expect(testBridge.configureWarningClients.size).toBe(0);

    testBridge.configureWarningClients.set("stale", { name: "stale-client" });
    await testBridge.shutdown();
    expect(testBridge.configureWarningClients.size).toBe(0);
  });

  test("constructor logger overrides active singleton (Oracle F9 — D2 deferral)", () => {
    type LogCall = { level: string; message: string; meta?: LogMeta };
    const makeLogger = (label: string): Logger & { calls: LogCall[] } => {
      const calls: LogCall[] = [];
      const logger = {
        log(message: string, meta?: LogMeta) {
          calls.push({ level: `log:${label}`, message, meta });
        },
        warn(message: string, meta?: LogMeta) {
          calls.push({ level: `warn:${label}`, message, meta });
        },
        error(message: string, meta?: LogMeta) {
          calls.push({ level: `error:${label}`, message, meta });
        },
        getLogFilePath: () => undefined,
        calls,
      };
      return logger;
    };
    const custom = makeLogger("custom");
    const active = makeLogger("active");
    setActiveLogger(active);

    const bridge = new BinaryBridge("/fake/aft", workDir, {
      maxRestarts: 0,
      logger: custom,
    });
    const testBridge = bridge as unknown as {
      logVia(message: string, meta?: LogMeta): void;
      warnVia(message: string, meta?: LogMeta): void;
      errorVia(message: string, meta?: LogMeta): void;
    };

    testBridge.logVia("hello", { kind: "log" });
    testBridge.warnVia("careful", { kind: "warn" });
    testBridge.errorVia("boom", { kind: "error" });

    // Custom logger receives all three; active singleton receives none.
    expect(custom.calls.map((c) => c.level)).toEqual(["log:custom", "warn:custom", "error:custom"]);
    expect(active.calls).toEqual([]);
  });
});
