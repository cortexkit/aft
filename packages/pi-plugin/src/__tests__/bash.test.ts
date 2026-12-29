/**
 * Unit tests for the Pi bash tool adapter.
 *
 * Covers:
 * - Schema validation (required command, optional fields)
 * - BashSpawnHook invocation
 * - Progress callback handling
 * - background task metadata tracking
 */

import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { appendFile, mkdir, mkdtemp, readFile, rm, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import {
  BASH_HOST_FALLBACK_BANNER,
  BASH_RUNON_DESCRIPTION,
  type BinaryBridge,
  BridgeTransportTimeoutError,
  BridgeTransportUnavailableError,
  OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT,
  REGEX_WINDOW_SCAN_INCOMPLETE_TEXT,
  watchClock,
} from "@cortexkit/aft-bridge";
import { validateToolArguments } from "@earendil-works/pi-ai/utils/validation";
import type { ExtensionAPI, Theme } from "@earendil-works/pi-coding-agent";
import { Container, Text } from "@earendil-works/pi-tui";
import {
  __resetBgNotificationStateForTests,
  appendToolResultBgCompletions,
  handlePushedBgCompletion,
  handlePushedPatternMatch,
  sessionBgStates,
} from "../bg-notifications.js";
import * as syncWatchAbort from "../sync-watch-abort.js";
import {
  __resetSyncWatchAbortForTests,
  clearSyncWatchAbort,
  signalSyncWatchAbort,
} from "../sync-watch-abort.js";
import { BridgeError } from "../tools/_shared.js";
import { createBashStatusTool, createBashWatchTool, registerBashTool } from "../tools/bash.js";
import type { PluginContext } from "../types.js";
import { useFakeWatchClock } from "./tool-test-utils.js";

let projectRoot: string;

async function addArtifactBytes(
  command: string,
  params: Record<string, unknown>,
  response: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  if (command !== "bash_status" || response.success === false) return response;
  const data = { ...response };
  const attach = async (
    pathKey: string,
    offsetKey: string,
    chunkKey: string,
    nextKey: string,
    rawKey?: string,
  ) => {
    const path = data[pathKey];
    if (typeof path !== "string") return;
    const bytes = await readFile(path);
    const offset = Math.max(0, Number(params[offsetKey] ?? 0));
    data[chunkKey] = bytes.subarray(offset).toString("base64");
    data[nextKey] = bytes.length;
    if (rawKey && (params.output_mode === "raw" || params.output_mode === "both")) {
      data[rawKey] = bytes.toString("utf8");
    }
  };
  if (data.mode === "pty") {
    await attach(
      "output_path",
      "output_offset",
      "output_chunk_base64",
      "output_next_offset",
      "pty_raw",
    );
  } else {
    await attach("output_path", "output_offset", "output_chunk_base64", "output_next_offset");
    await attach("stderr_path", "stderr_offset", "stderr_chunk_base64", "stderr_next_offset");
  }
  return data;
}

beforeAll(() => {
  projectRoot = mkdtempSync(join(tmpdir(), "aft-test-repo-"));
});

for (const outcome of ["remote_job", "remote_no_job", "local"]) {
  for (const suffix of ["", "_status"]) {
    test(`unknown outcome parity: ${outcome}${suffix}`, async () => {
      const fixture = join(
        import.meta.dir,
        "../../../../crates/aft/tests/fixtures/subc_parity/format",
        `bash_unknown_${outcome}${suffix}`,
      );
      const input = JSON.parse(await readFile(join(fixture, "input.json"), "utf8"));
      const expected = await readFile(join(fixture, "expected.txt"), "utf8");
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const bridge = { send: async () => input.native_response_json } as unknown as BinaryBridge;
      const ctx = makeMockContext(bridge);
      registerBashTool(api, ctx);
      const def = suffix === "" ? tools.get("bash")! : createBashStatusTool(ctx);
      const args = suffix === "" ? input.ctx.agent_args : { task_id: input.ctx.agent_args.taskId };
      const result = await def.execute("test-call", args, undefined, undefined, {
        cwd: projectRoot,
      });
      expect(result.content[0].text).toBe(expected);
    });
  }
}

afterAll(() => {
  rmSync(projectRoot, { recursive: true, force: true });
});

test("running raw preview displays only the masked Rust text", async () => {
  const calls: unknown[] = [];
  const bridge = {
    send: async (_command: string, params: { output_mode?: string }) => {
      calls.push(params.output_mode);
      return {
        success: true,
        status: "running",
        mode: "pipes",
        duration_ms: 3000,
        output_preview: "unmasked legacy preview",
        running_output_preview: "...<truncated 12 bytes>...\nlatest [masked]",
      };
    },
  } as unknown as BinaryBridge;
  const tool = createBashStatusTool(makeMockContext(bridge));
  const header = "Task bash-abc123: running 3s";
  const reminder = "A completion reminder will be delivered automatically; don't poll.";
  for (const output_mode of ["raw", undefined, "screen", "both"] as const) {
    const result = await tool.execute(
      "status-call",
      { task_id: "bash-abc123", output_mode },
      undefined,
      undefined,
      { cwd: projectRoot },
    );
    const preview = output_mode === "raw" ? "\n...<truncated 12 bytes>...\nlatest [masked]" : "";
    expect(result.content[0].text).toBe(`${header}${preview}\n${reminder}`);
  }
  expect(calls).toContain("raw");
});

// Minimal mock types
interface MockToolDef {
  name: string;
  label: string;
  description: string;
  parameters: unknown;
  execute: (
    toolCallId: string,
    params: unknown,
    signal: AbortSignal | undefined,
    onUpdate: ((update: unknown) => void) | undefined,
    ctx: { cwd: string },
  ) => Promise<unknown>;
  renderCall?: (args: unknown, theme: Theme, context: unknown) => unknown;
  renderResult?: (result: unknown, options: unknown, theme: Theme, context: unknown) => unknown;
}

interface MockExtensionContext {
  cwd: string;
  hasUI: boolean;
  signal?: AbortSignal;
  ui?: {
    confirm: (
      title: string,
      message: string,
      options?: { signal?: AbortSignal },
    ) => Promise<boolean>;
  };
}

// Mock theme for renderer tests
const mockTheme: Theme = {
  fg: (color: string, text: string) => `[${color}]${text}[/${color}]`,
  bold: (text: string) => `**${text}**`,
} as unknown as Theme;

// Build a minimal mock ExtensionAPI that captures registered tools
function makeMockApi(tools: Map<string, MockToolDef>): ExtensionAPI {
  return {
    registerTool: (tool: MockToolDef) => {
      tools.set(tool.name, tool);
    },
  } as unknown as ExtensionAPI;
}

// Mock bridge that captures calls and returns configurable responses
function makeMockBridge(response: Record<string, unknown> = {}): BinaryBridge {
  const sendFn = async () => ({ success: true, ...response });
  return {
    send: sendFn,
  } as unknown as BinaryBridge;
}

// Trackable mock bridge for verifying calls
function makeTrackableMockBridge(response: Record<string, unknown> = {}): {
  bridge: BinaryBridge;
  calls: unknown[];
} {
  const calls: unknown[] = [];
  const bridge = {
    send: async (...args: unknown[]) => {
      calls.push(args);
      const [command, params = {}] = args as [string, Record<string, unknown>];
      return addArtifactBytes(command, params, { success: true, ...response });
    },
  } as unknown as BinaryBridge;
  return { bridge, calls };
}

// Mock plugin context
function makeMockContext(
  bridge: BinaryBridge,
  config: PluginContext["config"] = {} as PluginContext["config"],
): PluginContext {
  return {
    pool: {
      getBridge: () => bridge,
    } as unknown as PluginContext["pool"],
    config,
    storageDir: "/tmp/test",
  };
}

test("local-secret sudo metadata reaches the engine even on a stale off surface", async () => {
  const sudo = { purpose: "Install", expects: "Installed", undoable: "unknown" };
  for (const enabled of [false, true]) {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({ output: "" });
    const ctx = makeMockContext(bridge, {
      secrets: { local: { enabled } },
    } as PluginContext["config"]);
    registerBashTool(makeMockApi(tools), ctx);
    await tools
      .get("bash")!
      .execute("sudo", { command: "sudo apt install x", sudo }, undefined, undefined, {
        cwd: process.cwd(),
      });
    expect(
      calls.some(
        (call) =>
          (call as [string, Record<string, unknown>])[0] === "bash" &&
          JSON.stringify((call as [string, Record<string, unknown>])[1].sudo) ===
            JSON.stringify(sudo),
      ),
    ).toBe(true);
  }
});

async function spill(contents: string): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), "aft-pi-bash-status-test-"));
  const file = join(dir, "task.out");
  await writeFile(file, contents);
  return file;
}

async function spillPair(
  stdout: string,
  stderr: string,
): Promise<{ dir: string; stdoutPath: string; stderrPath: string }> {
  const dir = await mkdtemp(join(tmpdir(), "aft-pi-bash-status-test-"));
  const stdoutPath = join(dir, "task.out");
  const stderrPath = join(dir, "task.err");
  await writeFile(stdoutPath, stdout);
  await writeFile(stderrPath, stderr);
  return { dir, stdoutPath, stderrPath };
}

function toolText(result: unknown): string {
  return (result as { content: Array<{ type: string; text: string }> }).content[0].text;
}

describe("bash tool adapter", () => {
  test("schema has comprehensive descriptions", () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge();
    // `sandbox` is only offered while the native sandbox is enabled.
    const ctx = makeMockContext(mockBridge, {
      sandbox: { profile: { head: "strict" } },
    } as PluginContext["config"]);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash");
    expect(bashTool).toBeDefined();

    // Tool description mentions compressed and background options, and the
    // background-management mechanism the agent actually uses to wait.
    expect(bashTool!.description).toContain("compressed");
    expect(bashTool!.description).toContain("Don't pipe a test or build runner");
    expect(bashTool!.description).toContain("background");
    expect(bashTool!.description).toContain("wait: true");
    expect(bashTool!.description).toContain("bash_watch");
    const properties = (bashTool!.parameters as { properties?: Record<string, unknown> })
      .properties;
    expect(properties?.wait).toMatchObject({
      description:
        "Use only when you need the result before doing anything else. If the command is still running when this call returns, watch the returned task.",
    });
    expect(properties?.timeout).toMatchObject({
      description:
        "Hard kill limit in milliseconds. A background task without one is stopped after 30 minutes, so pass a longer timeout for long jobs.",
    });
    expect(properties?.sandbox).toBeUndefined();
  });

  test("pty param mentions the worker refusal only when subagent_background is off", () => {
    const describePty = (config: PluginContext["config"]): string => {
      const tools = new Map<string, MockToolDef>();
      registerBashTool(makeMockApi(tools), makeMockContext(makeMockBridge(), config));
      const properties = (
        tools.get("bash")!.parameters as {
          properties?: Record<string, { description?: string }>;
        }
      ).properties;
      return properties?.pty?.description ?? "";
    };
    expect(describePty({} as PluginContext["config"])).not.toContain(
      "Unavailable to delegated sessions here",
    );
    expect(
      describePty({ bash: { subagent_background: false } } as PluginContext["config"]),
    ).toContain("Unavailable to delegated sessions here; run the command without a PTY.");
  });

  test("schema omits wait, background and PTY params when bash.background is disabled", () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge();
    const ctx = makeMockContext(mockBridge, {
      bash: { background: false },
    } as PluginContext["config"]);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash");
    expect(bashTool).toBeDefined();
    const properties = (bashTool!.parameters as { properties?: Record<string, unknown> })
      .properties;
    // `wait` only changes whether a command may auto-promote to the
    // background, so it leaves with the other background parameters.
    // `sandbox` is absent too: this config does not enable the native sandbox.
    expect(Object.keys(properties ?? {})).toEqual([
      "command",
      "timeout",
      "workdir",
      "description",
      "compressed",
    ]);
    expect(properties?.wait).toBeUndefined();
    expect(properties?.background).toBeUndefined();
    expect(properties?.pty).toBeUndefined();
    expect(properties?.ptyRows).toBeUndefined();
    expect(properties?.ptyCols).toBeUndefined();
    expect(bashTool!.description).toContain("Commands run in the foreground and return inline.");
    expect(properties?.timeout).toMatchObject({ description: "Hard kill timeout in milliseconds" });
    expect(bashTool!.description).not.toContain("bash_status");
    expect(bashTool!.description).not.toContain("bash_kill");
    expect(bashTool!.description).not.toContain("bash_watch");
    expect(bashTool!.description).not.toContain("pty: true");
  });

  const remoteConfiguredBash = (config: Record<string, unknown>) => {
    const tools = new Map<string, MockToolDef>();
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(makeMockBridge(), config as PluginContext["config"]),
    );
    return tools.get("bash")!;
  };

  test("live runon safety switch updates the schema and refuses a stale call", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({ output: "" });
    const ctx = makeMockContext(bridge, {
      subc: { connection_file: "/run/subc-connection.json" },
      remote_exec: { enabled: false },
    } as PluginContext["config"]);
    registerBashTool(makeMockApi(tools), ctx);
    const bash = tools.get("bash")!;
    const offered = () =>
      (bash.parameters as { properties: Record<string, unknown> }).properties.runon;
    expect(offered()).toBeUndefined();
    ctx.config = { ...ctx.config, remote_exec: { enabled: true } };
    expect(offered()).toBeDefined();
    ctx.config = { ...ctx.config, remote_exec: { enabled: false } };
    expect(offered()).toBeUndefined();
    expect(bash.description).not.toContain("runon");
    await expect(
      bash.execute("stale", { command: "echo never", runon: "linux" }, undefined, undefined, {
        cwd: projectRoot,
        hasUI: false,
      }),
    ).rejects.toThrow(
      "Remote execution is unavailable for this session. Run locally if appropriate, or ask the person to provide remote build access.",
    );
    expect(calls).toHaveLength(0);
  });

  test("bash runon schema and guidance are absent without available remote execution", () => {
    for (const config of [
      {},
      { subc: { connection_file: "/run/subc-connection.json" } },
      { remote_exec: { enabled: true } },
      {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true, project_off: true },
      },
    ]) {
      const bash = remoteConfiguredBash(config);
      expect(
        (bash.parameters as { properties: Record<string, unknown> }).properties.runon,
      ).toBeUndefined();
      expect(bash.description).not.toContain("runon");
    }
  });

  test("bash runon schema and guidance are present with available remote execution", () => {
    const bash = remoteConfiguredBash({
      subc: { connection_file: "/run/subc-connection.json" },
      remote_exec: { enabled: true },
    });
    expect(
      (bash.parameters as { properties: Record<string, unknown> }).properties.runon,
    ).toMatchObject({ type: "string" });
    expect(bash.description.split("\n\n")[2]).toBe(
      "When remote runs are available, put builds and tests on a build server with runon. Only output, the exit code and return_paths files come back, so edit locally first. Keep git, gh, file edits and anything that needs this machine itself (its sandbox, signing, services, prompts or windows) local. Ask for the CPUs and memory the command will actually use.",
    );
  });

  test("runon is offered to bash only in subc mode with remote runs enabled in the user config", () => {
    const properties = (config: Record<string, unknown>, shell: "bash" | "powershell" = "bash") => {
      const tools = new Map<string, MockToolDef>();
      registerBashTool(
        makeMockApi(tools),
        makeMockContext(makeMockBridge(), config as PluginContext["config"]),
        false,
        shell,
        false,
        shell,
      );
      return (tools.get(shell)!.parameters as { properties: Record<string, unknown> }).properties;
    };
    const subc = {
      subc: { connection_file: "/run/subc-connection.json" },
    };
    expect(properties({ ...subc, remote_exec: { enabled: true } }).runon).toMatchObject({
      type: "string",
      description: BASH_RUNON_DESCRIPTION,
    });
    expect(properties({ ...subc }).runon).toBeUndefined();
    expect(properties({ remote_exec: { enabled: true } }).runon).toBeUndefined();
    expect(
      properties({ ...subc, remote_exec: { enabled: false, project_off: true } }).runon,
    ).toBeUndefined();
    // The remote runner runs bash, so PowerShell never offers it.
    expect(
      properties({ ...subc, remote_exec: { enabled: true } }, "powershell").runon,
    ).toBeUndefined();
  });

  test("runon is forwarded to the engine as the call wrote it", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({ output: "ok", exit_code: 0 });
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true },
      } as PluginContext["config"]),
    );
    for (const runon of ["linux", "linux,net", "linux,4c,net", "linux,net,4c"]) {
      await tools
        .get("bash")!
        .execute("test-call", { command: "FOO=1 make | tail -1", runon }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: false,
        });
      const call = calls.at(-1) as [string, Record<string, unknown>];
      expect(call[1]).toMatchObject({ command: "FOO=1 make | tail -1", runon });
    }
  });

  test("return_paths is forwarded unchanged beside runon, and absent when not given", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({ output: "ok", exit_code: 0 });
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true },
      } as PluginContext["config"]),
    );
    const bash = tools.get("bash")!;
    const returnPaths = ["dist/app.bin", "out/report.json"];
    await bash.execute(
      "with-paths",
      { command: "make dist", runon: "linux", return_paths: returnPaths },
      undefined,
      undefined,
      { cwd: projectRoot, hasUI: false },
    );
    const withPaths = calls.at(-1) as [string, Record<string, unknown>];
    expect(withPaths[1].runon).toBe("linux");
    expect(withPaths[1].return_paths).toEqual(["dist/app.bin", "out/report.json"]);
    await bash.execute(
      "without-paths",
      { command: "make dist", runon: "linux" },
      undefined,
      undefined,
      {
        cwd: projectRoot,
        hasUI: false,
      },
    );
    const withoutPaths = calls.at(-1) as [string, Record<string, unknown>];
    expect(withoutPaths[1].runon).toBe("linux");
    expect("return_paths" in withoutPaths[1]).toBe(false);
  });

  test("runon refuses a module-down transport without host fallback", async () => {
    const tools = new Map<string, MockToolDef>();
    let sends = 0;
    const bridge = {
      send: async () => {
        sends += 1;
        throw new BridgeTransportUnavailableError("transport down");
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true },
        bash: { host_fallback: true },
      } as PluginContext["config"]),
    );

    let refusal: unknown;
    try {
      await tools
        .get("bash")!
        .execute("test-call", { command: "uname -m", runon: "linux" }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: false,
        });
    } catch (error) {
      refusal = error;
    }

    expect(sends).toBe(1);
    expect(refusal).toMatchObject({ code: "aft_module_unavailable", kind: "not_sent" });
    expect((refusal as Error).message).toContain("AFT module connection is down");
    expect((refusal as Error).message).toContain("runon has no host fallback");
    expect((refusal as Error).message).toContain("safe to retry");
  });

  test("runon launch transport covers capture without extending local budgets", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({
      output: "queued",
      status: "running",
      task_id: "bash-capture",
    });
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true },
      } as PluginContext["config"]),
    );
    for (const [runon, timeout, expected] of [
      ["linux", undefined, 70_000],
      ["linux", 20_000, 30_000],
      [undefined, undefined, 25_000],
    ] as const) {
      await tools
        .get("bash")!
        .execute(
          "test-call",
          { command: "uname -s", background: true, runon, timeout },
          undefined,
          undefined,
          { cwd: projectRoot, hasUI: false },
        );
      const call = calls.at(-1) as [
        string,
        Record<string, unknown>,
        { transportTimeoutMs?: number },
      ];
      expect(call[2].transportTimeoutMs).toBe(expected);
    }
  });

  test("blocking runon transport outlasts the engine's remote hand-back at the timeout or wait cap", async () => {
    // The engine hands a blocking runon call back after its `timeout` (or the
    // worker wait limit, at most 30 minutes) even while the job is still
    // queued on the runner, so the transport must wait that long plus its
    // margin, exactly as for a local command.
    const transportFor = async (hasUI: boolean, timeout: number) => {
      const tools = new Map<string, MockToolDef>();
      const { bridge, calls } = makeTrackableMockBridge({
        status: "running",
        task_id: "bash-runon",
        output: "queued",
      });
      registerBashTool(
        makeMockApi(tools),
        makeMockContext(bridge, {
          subc: { connection_file: "/run/subc-connection.json" },
          remote_exec: { enabled: true },
        } as PluginContext["config"]),
      );
      await tools
        .get("bash")!
        .execute(
          "test-call",
          { command: "uname -s", runon: "linux", wait: true, timeout },
          undefined,
          undefined,
          { cwd: projectRoot, hasUI },
        );
      const call = calls[0] as [string, Record<string, unknown>, { transportTimeoutMs?: number }];
      expect(call[1]).toMatchObject({ runon: "linux", wait: true });
      return call[2]?.transportTimeoutMs;
    };
    // A primary session: the call's own timeout plus the margin.
    expect(await transportFor(true, 180_000)).toBe(180_000 + 10_000);
    // A worker whose timeout is longer than the worker wait limit (30 minutes
    // by default) is handed back at the limit.
    expect(await transportFor(false, 3_600_000)).toBe(1_800_000 + 10_000);
  });

  test("starting runon hand-back tracks its later completion for reminder delivery", async () => {
    const sessionID = "ses_starting_runon";
    const taskId = "bash-starting-runon";
    __resetBgNotificationStateForTests();
    const tools = new Map<string, MockToolDef>();
    const { bridge } = makeTrackableMockBridge({
      output: "submitting",
      status: "starting",
      task_id: taskId,
    });
    const config = {
      subc: { connection_file: "/run/subc-connection.json" },
      remote_exec: { enabled: true },
    } as PluginContext["config"];
    const ctx = makeMockContext(bridge, config);
    registerBashTool(makeMockApi(tools), ctx);
    const extCtx = {
      cwd: projectRoot,
      hasUI: false,
      sessionManager: { getSessionId: () => sessionID },
    };

    await tools
      .get("bash")!
      .execute(
        "test-call",
        { command: "cargo test", runon: "linux", wait: true },
        undefined,
        undefined,
        extCtx,
      );
    const state = sessionBgStates.get(sessionID);
    expect(state?.outstandingTaskIds.has(taskId)).toBe(true);

    await handlePushedBgCompletion(
      {
        ctx,
        directory: projectRoot,
        sessionID,
        runtime: { sendUserMessage: () => {} },
      },
      { task_id: taskId, status: "completed", exit_code: 0, command: "cargo test" },
    );
    expect(state?.unknownCompletions).toEqual([]);
    const content = await appendToolResultBgCompletions(
      { ctx, directory: projectRoot, sessionID },
      [{ type: "text", text: "next tool result" }],
    );
    expect(JSON.stringify(content)).toContain("<system-reminder>");
    expect(JSON.stringify(content)).toContain(`- task ${taskId} (exit 0)`);
  });

  test("terminal bash replies do not track their task id", async () => {
    const sessionID = "ses_terminal_runon";
    const taskId = "bash-terminal-runon";
    __resetBgNotificationStateForTests();
    const tools = new Map<string, MockToolDef>();
    const { bridge } = makeTrackableMockBridge({
      output: "finished",
      status: "completed",
      task_id: taskId,
      exit_code: 0,
    });
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const extCtx = {
      cwd: projectRoot,
      hasUI: false,
      sessionManager: { getSessionId: () => sessionID },
    };

    await tools
      .get("bash")!
      .execute("test-call", { command: "true", wait: true }, undefined, undefined, extCtx);

    expect(Boolean(sessionBgStates.get(sessionID)?.outstandingTaskIds.has(taskId))).toBe(false);
  });

  test("head and worker runon transport budgets cover a short configured blocking cap", async () => {
    for (const hasUI of [true, false]) {
      for (const timeout of [100, 5_000]) {
        const tools = new Map<string, MockToolDef>();
        const { bridge, calls } = makeTrackableMockBridge({
          status: "running",
          task_id: "bash-runon",
          output: "queued",
        });
        registerBashTool(
          makeMockApi(tools),
          makeMockContext(bridge, {
            subc: { connection_file: "/run/subc-connection.json" },
            remote_exec: { enabled: true },
            bash: { worker_wait_max_ms: 250 },
          } as PluginContext["config"]),
        );
        await tools
          .get("bash")!
          .execute(
            "test-call",
            { command: "uname -s", runon: "linux", wait: true, timeout },
            undefined,
            undefined,
            { cwd: projectRoot, hasUI },
          );
        const call = calls[0] as [string, Record<string, unknown>, { transportTimeoutMs?: number }];
        expect(call[1].timeout).toBe(timeout);
        expect(call[2]?.transportTimeoutMs).toBe(Math.min(timeout, 250) + 10_000);
      }
    }
  });

  test("PowerShell registration routes through the unified bash command family", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ output: "ok", exit_code: 0 });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx, false, "powershell", false, "powershell");
    await tools
      .get("powershell")!
      .execute("test-call", { command: "Get-ChildItem" }, undefined, undefined, {
        cwd: projectRoot,
        hasUI: false,
      });

    const call = calls[0] as [string, Record<string, unknown>];
    expect(call[0]).toBe("powershell");
    expect(call[1]).toMatchObject({ command: "Get-ChildItem", shell: "powershell" });
  });

  test("forwards escape requests to the daemon only for Bash with a native sandbox", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ output: "ok", exit_code: 0 });
    const ctx = makeMockContext(bridge, {
      sandbox: { profile: { head: "strict" } },
      subc: { connection_file: "/run/subc-connection.json" },
    });
    registerBashTool(api, ctx);
    registerBashTool(api, ctx, false, "powershell", false, "powershell");
    const bash = tools.get("bash")!;
    const powershell = tools.get("powershell")!;
    const properties = (tool: MockToolDef) =>
      (tool.parameters as { properties: Record<string, unknown> }).properties;
    const escapeArgs = { command: "pwd", escape_sandbox: "Use the saved login once" };
    const extCtx = { cwd: projectRoot, hasUI: true };

    if (process.platform === "win32") {
      expect(properties(bash).escape_sandbox).toBeUndefined();
      await expect(
        bash.execute("windows", escapeArgs, undefined, undefined, extCtx),
      ).rejects.toThrow("Sandbox escape is unavailable; the command did not run.");
    } else {
      expect(properties(bash).escape_sandbox).toMatchObject({ type: "string" });
      await bash.execute("enabled", escapeArgs, undefined, undefined, extCtx);
      const [command, params] = calls[0] as [string, Record<string, unknown>];
      expect(command).toBe("bash");
      expect(params).toMatchObject(escapeArgs);
    }

    expect(properties(powershell).escape_sandbox).toBeUndefined();
    await expect(
      powershell.execute("powershell", escapeArgs, undefined, undefined, extCtx),
    ).rejects.toThrow("Sandbox escape is unavailable; the command did not run.");

    await expect(
      bash.execute("worker", escapeArgs, undefined, undefined, { ...extCtx, hasUI: false }),
    ).rejects.toThrow(
      "Sandbox escape needs the person's approval, but this session can't show an approval card. The command did not run.",
    );
    const originallyOffered = properties(bash).escape_sandbox;
    ctx.config = { ...ctx.config, sandbox: { profile: { head: "off" } } };
    expect(properties(bash).sandbox).toBeUndefined();
    expect(properties(bash).escape_sandbox).toEqual(originallyOffered);
    registerBashTool(api, ctx);
    expect(properties(tools.get("bash")!).escape_sandbox).toEqual(originallyOffered);
    registerBashTool(api, { ...ctx });
    expect(properties(tools.get("bash")!).escape_sandbox).toBeUndefined();
    await expect(bash.execute("off", escapeArgs, undefined, undefined, extCtx)).rejects.toThrow(
      "Sandbox escape is unavailable; the command did not run.",
    );
    expect(calls).toHaveLength(process.platform === "win32" ? 0 : 1);
  });

  for (const [mode, subc] of [
    ["missing connection file", undefined],
    ["blank connection file", { connection_file: "  " }],
  ] as const) {
    test(`hides escape_sandbox and refuses a stale call in standalone mode (${mode})`, async () => {
      const tools = new Map<string, MockToolDef>();
      const { bridge, calls } = makeTrackableMockBridge({ output: "ok", exit_code: 0 });
      registerBashTool(
        makeMockApi(tools),
        makeMockContext(bridge, { sandbox: { profile: { head: "strict" } }, subc }),
      );
      const bash = tools.get("bash")!;
      const { properties } = bash.parameters as { properties: Record<string, unknown> };

      expect(properties.escape_sandbox).toBeUndefined();
      const args = {
        command: "pwd",
        description: "Show working directory",
        escape_sandbox: "Use the saved login once",
      };
      const validated = validateToolArguments(
        { ...bash, parameters: bash.parameters as object },
        { type: "toolCall", id: "standalone", name: bash.name, arguments: args },
      );
      expect(validated).toMatchObject(args);
      await expect(
        bash.execute("standalone", validated, undefined, undefined, {
          cwd: projectRoot,
          hasUI: true,
        }),
      ).rejects.toThrow("Sandbox escape is unavailable; the command did not run.");
      expect(calls).toHaveLength(0);
    });
  }

  test("execute calls bridge with correct parameters", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({
      output: "hello world",
      exit_code: 0,
      duration_ms: 100,
    });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    const result = (await bashTool.execute(
      "test-call",
      { command: "echo hello" },
      undefined,
      undefined,
      extCtx,
    )) as { content: Array<{ type: string; text: string }>; details: Record<string, unknown> };

    // Verify bridge was called
    expect(calls.length).toBe(1);

    // Check the command parameter
    const callArgs = calls[0] as [string, Record<string, unknown>];
    expect(callArgs[0]).toBe("bash");
    expect(callArgs[1].command).toBe("echo hello");

    // Verify result structure
    expect(result.content[0].text).toBe("hello world");
    expect(result.details.exit_code).toBe(0);
    expect(result.details.duration_ms).toBe(100);
  });

  test("forwards piped commands unchanged and does not append strip notes", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({
      output: "failure details",
      exit_code: 1,
      duration_ms: 100,
    });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const commands = [
      "bun test | grep fail",
      "cargo test | grep -v '^'",
      "cargo test | awk 'END{exit 1}'",
      "pytest -q | grep SENTINEL || exit 1",
    ];

    for (const command of commands) {
      const result = (await bashTool.execute("test-call", { command }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ type: string; text: string }> };

      const callArgs = calls.at(-1) as [string, Record<string, unknown>];
      expect(callArgs[1].command).toBe(command);
      expect(result.content[0].text).toContain("failure details");
      expect(result.content[0].text).not.toContain("AFT dropped");
    }
  });

  test("keeps filter pipes when compressed:false", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ output: "raw", exit_code: 0 });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const result = (await bashTool.execute(
      "test-call",
      { command: "bun test | grep fail", compressed: false },
      undefined,
      undefined,
      { cwd: projectRoot },
    )) as { content: Array<{ type: string; text: string }> };

    const callArgs = calls[0] as [string, Record<string, unknown>];
    expect(callArgs[1].command).toBe("bun test | grep fail");
    expect(result.content[0].text).not.toContain("AFT dropped");
  });

  test('forwards string compressed "false" as boolean false', async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ output: "raw", exit_code: 0 });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    await tools
      .get("bash")!
      .execute("test-call", { command: "printf raw", compressed: "false" }, undefined, undefined, {
        cwd: projectRoot,
      });

    const callArgs = calls[0] as [string, Record<string, unknown>];
    expect(callArgs[1].compressed).toBe(false);
  });

  test("background bash forwards user kill cap and uses wait-aware transport budget", async () => {
    // The main bash call is handled through server orchestration, so the
    // transport budget comes from the foreground wait window plus margin even
    // when an explicit background call returns immediately. The user-supplied
    // 40s timeout is still sent as the child-process kill cap.
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({
      status: "running",
      task_id: "bash-123",
      duration_ms: 5,
      output:
        "Background task started: bash-123. A completion reminder will be delivered automatically; don't poll bash_status.",
    });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const result = (await bashTool.execute(
      "test-call",
      { command: "bun test", timeout: 40_000, background: true, compressed: false },
      undefined,
      undefined,
      { cwd: projectRoot },
    )) as { content: Array<{ text: string }>; details: Record<string, unknown> };

    const callArgs = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
    expect(callArgs[0]).toBe("bash");
    expect(callArgs[1]).toMatchObject({
      command: "bun test",
      timeout: 40_000,
      background: true,
      notify_on_completion: true,
      compressed: false,
    });
    // The transport timeout is the default foreground wait window (15s) plus a
    // 10s margin for transport finalization.
    expect(callArgs[2].transportTimeoutMs).toBe(25_000);
    expect(callArgs[2].keepBridgeOnTimeout).toBe(true);
    expect(result.content[0].text).toContain("Background task started: bash-123");
    expect(result.details.task_id).toBe("bash-123");
  });

  test("foreground bash forwards a timeout shorter than the wait window as the kill cap", async () => {
    // `timeout` is a hard kill cap in every mode. A cap below the foreground
    // wait window used to be dropped here, so the engine applied its
    // 30-minute default and the command ran to completion.
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({
      status: "timed_out",
      task_id: "bash-capped",
      exit_code: 124,
      duration_ms: 1_000,
      output: "[command timed out]\n[exit code: 124]",
    });
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    await tools
      .get("bash")!
      .execute("test-call", { command: "sleep 5", timeout: 1_000 }, undefined, undefined, {
        cwd: projectRoot,
      });

    const callArgs = calls[0] as [string, Record<string, unknown>];
    expect(callArgs[0]).toBe("bash");
    expect(callArgs[1]).toMatchObject({
      timeout: 1_000,
      background: false,
      wait: false,
    });
  });

  test("foreground command returns server-orchestrated inline output without client polling", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const calls: unknown[] = [];
    const bridge = {
      send: async (
        command: string,
        params: Record<string, unknown>,
        options?: Record<string, unknown>,
      ) => {
        calls.push([command, params, options]);
        return {
          success: true,
          status: "completed",
          task_id: "task-inline",
          exit_code: 0,
          duration_ms: 100,
          output: "done",
          truncated: false,
        };
      },
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const result = (await bashTool.execute(
      "test-call",
      { command: "printf done" },
      undefined,
      undefined,
      { cwd: projectRoot },
    )) as { content: Array<{ text: string }> };

    expect(result.content[0].text).toBe("done");
    expect(calls.map((call) => (call as [string])[0])).toEqual(["bash"]);
    const bashCall = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
    expect(bashCall[1]).toMatchObject({
      notify_on_completion: false,
      foreground_orchestrate: true,
      block_to_completion: false,
    });
    expect(bashCall[2].keepBridgeOnTimeout).toBe(true);
    expect(bashCall[2].transportTimeoutMs).toBe(25_000);
  });

  test("wait true forwards foreground wait mode and scales transport timeout", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const calls: unknown[] = [];
    const bridge = {
      send: async (
        command: string,
        params: Record<string, unknown>,
        options?: Record<string, unknown>,
      ) => {
        calls.push([command, params, options]);
        return {
          success: true,
          status: "completed",
          task_id: "task-wait",
          exit_code: 0,
          duration_ms: 100,
          output: "waited",
          truncated: false,
        };
      },
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const result = (await tools
      .get("bash")!
      .execute(
        "test-call",
        { command: "sleep 2", wait: "true", timeout: 250 },
        undefined,
        undefined,
        { cwd: projectRoot },
      )) as { content: Array<{ text: string }> };

    expect(result.content[0].text).toBe("waited");
    expect(calls.map((call) => (call as [string])[0])).toEqual(["bash"]);
    const bashCall = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
    expect(bashCall[1]).toMatchObject({
      wait: true,
      block_to_completion: true,
      timeout: 250,
      background: false,
      notify_on_completion: false,
    });
    expect(bashCall[2].transportTimeoutMs).toBe(10_250);
  });

  test("wait true rejects background and pty contradictions", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    registerBashTool(api, makeMockContext(makeMockBridge()));
    const bashTool = tools.get("bash")!;

    await expect(
      bashTool.execute(
        "test-call",
        { command: "sleep 2", wait: true, background: true },
        undefined,
        undefined,
        { cwd: projectRoot },
      ),
    ).rejects.toThrow("wait:true cannot be used with background:true");
    await expect(
      bashTool.execute(
        "test-call",
        { command: "python", wait: true, pty: true },
        undefined,
        undefined,
        { cwd: projectRoot },
      ),
    ).rejects.toThrow("wait:true cannot be used with pty:true");
  });

  test("foreground leading grep appends aft_search hint", async () => {
    const src = join(projectRoot, "src");
    await mkdir(src, { recursive: true });
    await writeFile(join(src, "file.ts"), "x\n");
    const old = new Date(Date.now() - 61_000);
    await utimes(src, old, old);
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const bridge = {
      send: async () => ({
        success: true,
        status: "completed",
        task_id: "task-grep",
        exit_code: 0,
        duration_ms: 100,
        output: "src/file.ts:1:x",
        truncated: false,
      }),
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx, true);

    const result = (await tools
      .get("bash")!
      .execute("test-call", { command: 'grep -nE "x" src/' }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ text: string }> };

    expect(result.content[0].text).toContain("src/file.ts:1:x");
    expect(result.content[0].text).toContain("DO NOT search code by running grep/rg in bash");
    expect(result.content[0].text).toContain("Use the `aft_search` tool instead");
  });

  test.each([
    "relative",
    "absolute",
    "hook",
    "outside",
  ])("foreground grep hints use the %s workdir without changing the project boundary", async (mode) => {
    const workdir = await mkdtemp(
      join(mode === "outside" ? tmpdir() : projectRoot, "aft-grep-workdir-"),
    );
    try {
      const target = join(workdir, "hint-target");
      await mkdir(target);
      await writeFile(join(target, "file.ts"), "x\n");
      const old = new Date(Date.now() - 61_000);
      await utimes(target, old, old);
      const workdirArg = mode === "relative" ? relative(projectRoot, workdir) : workdir;
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      if (mode === "hook") {
        Object.assign(api, {
          getHook: (name: string) =>
            name === "bashSpawn"
              ? async (spawn: { command: string }) => ({ ...spawn, cwd: workdir })
              : undefined,
        });
      }
      const { bridge, calls } = makeTrackableMockBridge({
        status: "completed",
        output: "hint-target/file.ts:1:x",
      });
      registerBashTool(api, makeMockContext(bridge), true);
      const result = (await tools.get("bash")!.execute(
        "test-call",
        {
          command: 'grep -nE "x" hint-target/',
          workdir: mode === "hook" ? "unused-before-hook" : workdirArg,
        },
        undefined,
        undefined,
        { cwd: projectRoot },
      )) as { content: Array<{ text: string }> };
      expect((calls[0] as [string, Record<string, unknown>])[1].workdir).toBe(workdirArg);
      expect(result.content[0].text).toContain("hint-target/file.ts:1:x");
      if (mode === "outside") {
        expect(result.content[0].text).not.toContain("Use the `aft_search` tool instead");
      } else {
        expect(result.content[0].text).toContain("Use the `aft_search` tool instead");
      }
    } finally {
      await rm(workdir, { recursive: true, force: true });
    }
  });

  test("foreground filtering grep does not append code-search hint", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const bridge = {
      send: async () => ({
        success: true,
        status: "completed",
        task_id: "task-filter",
        exit_code: 0,
        duration_ms: 100,
        output: "failure details",
        truncated: false,
      }),
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx, true);

    const result = (await tools
      .get("bash")!
      .execute("test-call", { command: "bun test | grep fail" }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ text: string }> };

    expect(result.content[0].text).toContain("failure details");
    expect(result.content[0].text).not.toContain("DO NOT search code by running grep/rg in bash");
  });

  test("foreground promotion returns server message without client poll/promote calls", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const calls: unknown[] = [];
    const bridge = {
      send: async (
        command: string,
        params: Record<string, unknown>,
        options?: Record<string, unknown>,
      ) => {
        calls.push([command, params, options]);
        return {
          success: true,
          status: "running",
          task_id: "task-promote",
          output: `Foreground bash didn't finish within 0.1s and was promoted to background: task-promote. A completion reminder will be delivered automatically; use bash_status({ taskId: "task-promote" }) to inspect output or bash_kill({ taskId: "task-promote" }) to terminate.`,
        };
      },
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    process.env.AFT_TEST_FOREGROUND_WAIT_MS = "50";
    let result: { content: Array<{ text: string }> };
    try {
      result = (await bashTool.execute("test-call", { command: "sleep 2" }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ text: string }> };
    } finally {
      delete process.env.AFT_TEST_FOREGROUND_WAIT_MS;
    }

    expect(result.content[0].text).toContain("promoted to background: task-promote");
    expect(calls.map((call) => (call as [string])[0])).toEqual(["bash"]);
    const bashCall = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
    expect(bashCall[1].foreground_orchestrate).toBe(true);
    expect(bashCall[1].block_to_completion).toBe(false);
    expect(bashCall[2].keepBridgeOnTimeout).toBe(true);
    expect(bashCall[2].transportTimeoutMs).toBe(10_050);
  });

  test("background disabled foreground command is block-to-completion on the server", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const calls: unknown[] = [];
    const bridge = {
      send: async (
        command: string,
        params: Record<string, unknown>,
        options?: Record<string, unknown>,
      ) => {
        calls.push([command, params, options]);
        return {
          success: true,
          status: "completed",
          task_id: "task-no-bg",
          exit_code: 0,
          duration_ms: 125,
          output: "finished without background",
          truncated: false,
        };
      },
    } as unknown as BinaryBridge;
    const ctx = makeMockContext(bridge, { bash: { background: false } } as PluginContext["config"]);

    registerBashTool(api, ctx);

    const result = (await tools
      .get("bash")!
      .execute(
        "test-call",
        { command: "sleep 2", background: true, pty: true, timeout: 25 },
        undefined,
        undefined,
        { cwd: projectRoot },
      )) as { content: Array<{ text: string }> };

    expect(result.content[0].text).toBe("finished without background");
    expect(calls.map((call) => (call as [string])[0])).toEqual(["bash"]);
    expect(calls.find((call) => (call as [string])[0] === "bash_promote")).toBeUndefined();
    const bashCall = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
    const bashParams = bashCall[1];
    expect(bashParams.background).toBe(false);
    expect(bashParams.notify_on_completion).toBe(false);
    expect(bashParams.pty).toBe(false);
    expect(bashParams.timeout).toBe(25);
    expect(bashParams.block_to_completion).toBe(true);
    expect(bashCall[2].transportTimeoutMs).toBe(10_025);
  });

  test("stale wait, background and pty params are ignored, never rejected, when background is off", async () => {
    // These params are not in the schema with background off, but a model
    // replaying an older call can still send them. Paired, they would trip the
    // wait/background contradiction checks; alone, `wait: true` would make the
    // call detachable into a background task.
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({
      status: "completed",
      exit_code: 0,
      output: "done",
    });
    const ctx = makeMockContext(bridge, { bash: { background: false } } as PluginContext["config"]);
    registerBashTool(api, ctx);

    for (const stale of [
      { wait: true, background: true },
      { wait: true, pty: true },
      { wait: true },
    ]) {
      const result = (await tools
        .get("bash")!
        .execute("stale-call", { command: "true", ...stale }, undefined, undefined, {
          cwd: projectRoot,
        })) as { content: Array<{ text: string }> };
      expect(result.content[0].text).toBe("done");
      const params = (calls.at(-1) as [string, Record<string, unknown>])[1];
      expect(params.wait).toBe(false);
      expect(params.background).toBe(false);
      expect(params.pty).toBe(false);
      expect(params.block_to_completion).toBe(true);
    }
  });

  test("async bash_watch resolves a remote job ID before notification registration", async () => {
    const job = "01234567-89ab-cdef-0123-456789abcdef";
    const task = "bash-0123456789abcdef";
    const calls: Array<{ command: string; params: Record<string, unknown> }> = [];
    const bridge = {
      send: async (command: string, params: Record<string, unknown>) => {
        calls.push({ command, params });
        return command === "bash_status"
          ? { success: true, task_id: task, status: "running" }
          : { success: true, watch_id: "watch-job" };
      },
    } as unknown as BinaryBridge;
    const tools = new Map<string, MockToolDef>();
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const result = await tools
      .get("bash_watch")!
      .execute("call", { task_id: job, pattern: "READY", background: true }, undefined, undefined, {
        cwd: projectRoot,
        sessionManager: { getSessionId: () => "s-job-watch" },
      });
    expect(calls.filter(({ command }) => command === "bash_status")).toHaveLength(1);
    expect(calls.find(({ command }) => command === "bash_status")?.params.task_id).toBe(job);
    expect(calls.find(({ command }) => command === "bash_notify")?.params.task_id).toBe(task);
    expect(result.content).toEqual([
      { type: "text", text: expect.stringContaining(`on task ${task}`) },
    ]);
  });

  test("async bash_watch registration does not add synthetic outstanding task", async () => {
    __resetBgNotificationStateForTests();
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const bridge = {
      send: async (command: string) =>
        command === "bash_notify"
          ? { success: true, watch_id: "watch-1" }
          : { success: true, status: "completed", exit_code: 0 },
    } as unknown as BinaryBridge;
    registerBashTool(api, makeMockContext(bridge));

    await tools
      .get("bash_watch")!
      .execute(
        "call",
        { task_id: "bash-finished", pattern: "READY", background: true },
        undefined,
        undefined,
        { cwd: projectRoot, sessionManager: { getSessionId: () => "s-watch" } },
      );

    expect(sessionBgStates.get("s-watch")?.outstandingTaskIds.has("bash-finished")).toBe(false);
  });

  test("each_line recovery pages forward byte offsets and show only masked text", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({
      status: "running",
      output_page_text: "masked output",
      output_chunk_base64: "RAW-SECRET",
      output_next_offset: 48,
      output_has_more: false,
    });
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const result = (await tools
      .get("bash_status")!
      .execute(
        "call",
        { task_id: "bash-lines", output_offset: 16, stderr_offset: 10 },
        undefined,
        undefined,
        { cwd: projectRoot },
      )) as { content: { text: string }[] };
    const status = calls.find((call) => (call as [string])[0] === "bash_status") as [
      string,
      Record<string, unknown>,
    ];
    expect(status[1]).toMatchObject({ output_offset: 16, stderr_offset: 10 });
    expect(result.content[0].text).toContain("masked output");
    expect(result.content[0].text).toContain("next output_offset: 48");
    expect(result.content[0].text).not.toContain("RAW-SECRET");
  });

  test("each_line forwards async delivery and refuses sync delivery", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge, calls } = makeTrackableMockBridge({ watch_id: "watch-lines" });
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const tool = tools.get("bash_watch")!;
    await tool.execute(
      "call",
      { task_id: "bash-lines", pattern: "ERROR", background: true, deliver: "each_line" },
      undefined,
      undefined,
      { cwd: projectRoot },
    );
    const notify = calls.find((call) => (call as [string])[0] === "bash_notify") as [
      string,
      Record<string, unknown>,
    ];
    expect(notify[1].deliver).toBe("each_line");
    await expect(
      tool.execute(
        "call",
        { task_id: "bash-lines", pattern: "ERROR", deliver: "each_line" },
        undefined,
        undefined,
        { cwd: projectRoot },
      ),
    ).rejects.toThrow('bash_watch: deliver: "each_line" needs background: true.');
  });

  test('async bash_watch forwards string once "false" as boolean false', async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ watch_id: "watch-sticky" });
    registerBashTool(api, makeMockContext(bridge));

    await tools
      .get("bash_watch")!
      .execute(
        "call",
        { task_id: "bash-sticky", pattern: "READY", background: true, once: "false" },
        undefined,
        undefined,
        { cwd: projectRoot },
      );

    const notifyCall = calls.find((call) => (call as [string])[0] === "bash_notify") as [
      string,
      Record<string, unknown>,
    ];
    expect(notifyCall[1].once).toBe(false);
  });

  test("BashSpawnHook modifies command before bridge call", async () => {
    const tools = new Map<string, MockToolDef>();

    // Create API with a BashSpawnHook
    const hookCalls: Array<{ command: string; cwd?: string }> = [];
    const apiWithHook = {
      registerTool: (tool: MockToolDef) => {
        tools.set(tool.name, tool);
      },
      getHook: (name: string) => {
        if (name === "bashSpawn") {
          return async (ctx: { command: string; cwd?: string }) => {
            hookCalls.push(ctx);
            return {
              command: `modified: ${ctx.command}`,
              cwd: "/modified/cwd",
              env: { TEST_VAR: "value" },
            };
          };
        }
        return undefined;
      },
    } as unknown as ExtensionAPI;

    const { bridge, calls } = makeTrackableMockBridge({ output: "result" });
    const ctx = makeMockContext(bridge);

    registerBashTool(apiWithHook, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    await bashTool.execute(
      "test-call",
      { command: "original command", workdir: "/original" },
      undefined,
      undefined,
      extCtx,
    );

    // Verify hook was called with original params
    expect(hookCalls.length).toBe(1);
    expect(hookCalls[0].command).toBe("original command");
    expect(hookCalls[0].cwd).toBe("/original");

    // Verify bridge received modified params
    const callArgs = calls[0] as [string, Record<string, unknown>];
    expect(callArgs[1].command).toBe("modified: original command");
    expect(callArgs[1].workdir).toBe("/modified/cwd");
    expect(callArgs[1].env).toEqual({ TEST_VAR: "value" });
  });

  test("BashSpawnHook errors are surfaced", async () => {
    const tools = new Map<string, MockToolDef>();

    const apiWithFailingHook = {
      registerTool: (tool: MockToolDef) => {
        tools.set(tool.name, tool);
      },
      getHook: () => {
        return async () => {
          throw new Error("Hook failed: permission denied");
        };
      },
    } as unknown as ExtensionAPI;

    const mockBridge = makeMockBridge();
    const ctx = makeMockContext(mockBridge);

    registerBashTool(apiWithFailingHook, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    await expect(
      bashTool.execute("test-call", { command: "echo test" }, undefined, undefined, extCtx),
    ).rejects.toThrow("Hook failed: permission denied");
  });

  test("gate-off preserves a transport-dead error unchanged", async () => {
    const tools = new Map<string, MockToolDef>();
    const original = new BridgeTransportUnavailableError("byte-identical transport error");
    const bridge = {
      send: async () => {
        throw original;
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, { bash: { host_fallback: false } } as PluginContext["config"]),
    );

    let captured: unknown;
    try {
      await tools
        .get("bash")!
        .execute("call", { command: "printf should-not-run" }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: false,
        });
    } catch (error) {
      captured = error;
    }

    expect(captured).toBe(original);
    expect((captured as Error).message).toBe("byte-identical transport error");
  });

  test("runon cd refusal message is surfaced unchanged without host fallback", async () => {
    const message =
      "runon refused: the command changes into /Users/agent/other, which is outside the checkout the build server copies (/Users/agent/project); the command did not run. Set the bash tool's workdir to that folder instead of using cd.";
    const tools = new Map<string, MockToolDef>();
    const calls: Array<[string, Record<string, unknown>]> = [];
    const confirmations: unknown[] = [];
    const bridge = {
      send: async (command: string, params: Record<string, unknown>) => {
        calls.push([command, params]);
        return { success: false, code: "runon_cd_outside_checkout", message };
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        subc: { connection_file: "/run/subc-connection.json" },
        remote_exec: { enabled: true },
        bash: { host_fallback: true },
      } as PluginContext["config"]),
    );
    let captured: unknown;
    try {
      await tools
        .get("bash")!
        .execute(
          "call",
          { command: "cd /Users/agent/other", runon: "linux" },
          undefined,
          undefined,
          {
            cwd: projectRoot,
            hasUI: true,
            ui: {
              confirm: async (...args) => {
                confirmations.push(args);
                return true;
              },
            },
          },
        );
    } catch (error) {
      captured = error;
    }
    expect(captured).toBeInstanceOf(BridgeError);
    expect((captured as BridgeError).message).toBe(message);
    expect((captured as BridgeError).code).toBe("runon_cd_outside_checkout");
    expect((captured as BridgeError).response).toMatchObject({
      success: false,
      code: "runon_cd_outside_checkout",
      message,
    });
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[1]).toMatchObject({ runon: "linux" });
    expect(confirmations).toHaveLength(0);
  });

  test("engine-alive errors never engage host fallback", async () => {
    const tools = new Map<string, MockToolDef>();
    const confirmations: unknown[] = [];
    const bridge = {
      send: async () => ({
        success: false,
        code: "invalid_request",
        message: "invalid request from engine",
      }),
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, { bash: { host_fallback: true } } as PluginContext["config"]),
    );

    await expect(
      tools
        .get("bash")!
        .execute("call", { command: "printf should-not-run" }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: true,
          ui: {
            confirm: async (...args) => {
              confirmations.push(args);
              return true;
            },
          },
        }),
    ).rejects.toThrow("invalid request from engine");
    expect(confirmations).toHaveLength(0);
  });

  test("a memory cap refuses uncontained host fallback before asking", async () => {
    const tools = new Map<string, MockToolDef>();
    const bridge = {
      send: async () => {
        throw new BridgeTransportUnavailableError("offline");
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, {
        bash: { host_fallback: true, memory_limit_mib: 64 },
      } as PluginContext["config"]),
    );
    await expect(
      tools
        .get("bash")!
        .execute("call", { command: "printf should-not-run" }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: false,
        }),
    ).rejects.toThrow(
      "The fallback shell cannot enforce the configured memory limit. Nothing started. Retry when the AFT shell is available again.",
    );
  });

  test("secret placeholders refuse host fallback before confirmation", async () => {
    for (const [command, effective] of [
      ["printf '{{ck-secret:test}}'", undefined],
      ["printf '{{ck-secret:unfinished'", undefined],
      ["printf clean", "printf '{{ck-secret:test}}'"],
      ["printf '{{ck-secret:test}}'", "printf clean"],
    ] as const) {
      const tools = new Map<string, MockToolDef>();
      let confirmations = 0;
      const bridge = {
        send: async () => {
          throw new BridgeTransportUnavailableError("offline");
        },
      } as unknown as BinaryBridge;
      const api =
        effective === undefined
          ? makeMockApi(tools)
          : ({
              registerTool: (tool: MockToolDef) => tools.set(tool.name, tool),
              getHook: (name: string) =>
                name === "bashSpawn" ? async () => ({ command: effective }) : undefined,
            } as unknown as ExtensionAPI);
      registerBashTool(
        api,
        makeMockContext(bridge, { bash: { host_fallback: true } } as PluginContext["config"]),
      );
      await expect(
        tools.get("bash")!.execute("call", { command }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: true,
          ui: {
            confirm: async () => {
              confirmations++;
              return false;
            },
          },
        }),
      ).rejects.toThrow(
        "Secret placeholder commands need AFT's shell; Pi's built-in shell cannot run them.",
      );
      expect(confirmations).toBe(0);
    }
  });

  test("a bash call that timed out at the bridge names the task AFT started (issue #577)", async () => {
    const tools = new Map<string, MockToolDef>();
    const confirmations: unknown[] = [];
    const bridge = {
      send: async () => {
        throw new BridgeTransportTimeoutError(
          "bash",
          70_000,
          '[aft-bridge] Request "bash" (id=7) timed out after 70000ms',
          { kind: "task_started", taskId: "bash-late1" },
        );
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, { bash: { host_fallback: true } } as PluginContext["config"]),
    );

    let captured: unknown;
    try {
      await tools.get("bash")!.execute("call", { command: "sleep 600" }, undefined, undefined, {
        cwd: projectRoot,
        hasUI: true,
        ui: {
          confirm: async (...args) => {
            confirmations.push(args);
            return true;
          },
        },
      });
    } catch (error) {
      captured = error;
    }

    const message = (captured as Error).message;
    expect(message).toContain("timed out after 70000ms");
    expect(message).toContain("Use bash_status or bash_watch with task ID bash-late1");
    expect(message).not.toContain("no task");
    // A command that may be running must never be re-run on the host.
    expect(confirmations).toHaveLength(0);
  });

  // Spawns a real host process through the fallback executor; the first shell
  // exec on a cold CI runner takes seconds, so this budget is explicit rather
  // than Bun's 5s default.
  test("transport-dead fallback recovers on the next successful module call", async () => {
    const tools = new Map<string, MockToolDef>();
    const command =
      process.platform === "win32"
        ? `${JSON.stringify(process.execPath)} -e "process.stdout.write('pi-fallback')"`
        : "printf pi-fallback";
    let attempts = 0;
    const bridge = {
      send: async () => {
        attempts += 1;
        if (attempts === 1) throw new BridgeTransportUnavailableError("bridge spawn failed");
        return { success: true, output: "module-recovered", exit_code: 0, truncated: false };
      },
    } as unknown as BinaryBridge;
    registerBashTool(
      makeMockApi(tools),
      makeMockContext(bridge, { bash: { host_fallback: true } } as PluginContext["config"]),
    );
    const confirmations: Array<{ title: string; message: string }> = [];

    const result = await tools.get("bash")!.execute("call", { command }, undefined, undefined, {
      cwd: projectRoot,
      hasUI: true,
      ui: {
        confirm: async (title, message) => {
          confirmations.push({ title, message });
          return true;
        },
      },
    });
    const output = toolText(result);
    const recovered = toolText(
      await tools
        .get("bash")!
        .execute("recovery-call", { command: "printf module-recovered" }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: true,
        }),
    );

    expect(output).toStartWith(`${BASH_HOST_FALLBACK_BANNER}\n`);
    expect(output).toContain("pi-fallback");
    expect(output).toEndWith("[exit code: 0]");
    expect(recovered).toBe("module-recovered");
    expect(recovered).not.toContain(BASH_HOST_FALLBACK_BANNER);
    expect(attempts).toBe(2);
    expect(confirmations).toEqual([
      {
        title: "AFT unavailable — run command on host?",
        message: `AFT UNAVAILABLE (transport down) - host fallback execution:\n\nExact command:\n${command}\n\nWorking directory:\n${projectRoot}`,
      },
    ]);
  }, 20_000);

  test("execute throws Rust-side bash error responses", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge({
      success: false,
      code: "execution_failed",
      message: "kaboom",
    });
    const ctx = makeMockContext(mockBridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    await expect(
      bashTool.execute("test-call", { command: "boom" }, undefined, undefined, extCtx),
    ).rejects.toThrow("kaboom");
  });

  test("progress callback streams output", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);

    // Track progress callbacks
    const progressCallbacks: Array<{ text: string }> = [];

    // Bridge that simulates progress callbacks
    // callBridge passes options as 3rd argument to bridge.send
    const mockBridge = {
      send: async (
        _cmd: string,
        _params: unknown,
        options?: { onProgress?: (chunk: { kind: string; text: string }) => void },
      ) => {
        // Simulate progress
        if (options?.onProgress) {
          options.onProgress({ kind: "stdout", text: "line1\n" });
          options.onProgress({ kind: "stdout", text: "line2\n" });
          progressCallbacks.push({ text: "line1\n" }, { text: "line2\n" });
        }
        return { success: true, output: "final output", exit_code: 0 };
      },
    } as unknown as BinaryBridge;

    const ctx = makeMockContext(mockBridge);
    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    const updates: unknown[] = [];
    const result = await bashTool.execute(
      "test-call",
      { command: "long running" },
      undefined,
      (update) => updates.push(update),
      extCtx,
    );

    // Verify progress callbacks were invoked
    expect(progressCallbacks.length).toBe(2);
    expect(updates).toEqual([
      expect.objectContaining({
        content: [{ type: "text", text: "line1\n" }],
      }),
      expect.objectContaining({
        content: [{ type: "text", text: "line1\nline2\n" }],
      }),
    ]);

    // Verify final result has the output
    const finalResult = result as { content: Array<{ text: string }> };
    expect(finalResult.content[0].text).toContain("final output");
  });

  test("bg_completions metadata is not appended by bash adapter", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge({
      output: "Main output",
      exit_code: 0,
      bg_completions: [
        { task_id: "bg-1", status: "completed", exit_code: 0, command: "npm install" },
        { task_id: "bg-2", status: "failed", exit_code: 1, command: "npm run build" },
      ],
    });
    const ctx = makeMockContext(mockBridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    const result = (await bashTool.execute(
      "test-call",
      { command: "main command" },
      undefined,
      undefined,
      extCtx,
    )) as {
      content: Array<{ type: string; text: string }>;
      details: { bg_completions?: Array<{ task_id: string }> };
    };

    expect(result.details.bg_completions).toBeUndefined();
    expect(result.content[0].text).toBe("Main output");
  });

  test("permission_required error throws clear message", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);

    const mockBridge = {
      send: async () => {
        throw new Error("permission_required: bash command requires permission");
      },
    } as unknown as BinaryBridge;

    const ctx = makeMockContext(mockBridge);
    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    await expect(
      bashTool.execute("test-call", { command: "rm -rf /" }, undefined, undefined, extCtx),
    ).rejects.toThrow("Permission ask reached Pi adapter");
  });

  test("default sync cap clamps 600000 to the session wait limit instead of refusing", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({ status: "completed", exit_code: 0 });
    registerBashTool(api, makeMockContext(bridge));

    const result = (await tools
      .get("bash_watch")!
      .execute("call", { task_id: "bash-cap-default", timeout_ms: 600_000 }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ text: string }>; details: { effectiveWaitMs: number } };
    expect(toolText(result)).toContain("task exited");
    expect(result.details.effectiveWaitMs).toBe(120_000);
    await expect(
      tools
        .get("bash_watch")!
        .execute(
          "call",
          { task_id: "bash-cap-default", timeout_ms: 2_000_000 },
          undefined,
          undefined,
          { cwd: projectRoot },
        ),
    ).rejects.toThrow(
      "`timeout_ms` must be a whole number from 1 to 1800000 milliseconds. Omit it if you do not need a specific duration.",
    );
  });

  test("worker watch timeout errors name timeout_ms", async () => {
    const tools = new Map<string, MockToolDef>();
    const { bridge } = makeTrackableMockBridge({ status: "completed", exit_code: 0 });
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));

    await expect(
      tools
        .get("bash_watch")!
        .execute("call", { task_id: "bash-cap", timeout_ms: 2_000_000 }, undefined, undefined, {
          cwd: projectRoot,
          hasUI: false,
        }),
    ).rejects.toThrow("timeout_ms must be between 1 and 1800000");
  });

  test("configured 30-minute sync cap accepts 1800000", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({ status: "completed", exit_code: 0 });
    registerBashTool(
      api,
      makeMockContext(bridge, {
        bash: { watch_sync_max_ms: 1_800_000 },
      } as PluginContext["config"]),
    );

    await expect(
      tools
        .get("bash_watch")!
        .execute("call", { task_id: "bash-cap-old", timeout_ms: 1_800_000 }, undefined, undefined, {
          cwd: projectRoot,
        }),
    ).resolves.toMatchObject({
      content: expect.arrayContaining([
        expect.objectContaining({ text: expect.stringContaining("task exited") }),
      ]),
    });
  });

  test("project-resolved sync cap clamps to the cap at runtime", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ status: "completed", exit_code: 0 });
    registerBashTool(
      api,
      makeMockContext(bridge, { bash: { watch_sync_max_ms: 1_000 } } as PluginContext["config"]),
    );

    const result = (await tools
      .get("bash_watch")!
      .execute("call", { task_id: "bash-cap-project", timeout_ms: 600_000 }, undefined, undefined, {
        cwd: projectRoot,
      })) as { content: Array<{ text: string }>; details: { effectiveWaitMs: number } };
    expect(toolText(result)).toContain("task exited");
    expect(result.details.effectiveWaitMs).toBe(1_000);
    expect(calls).toHaveLength(1);
  });

  test("bash-family control RPCs keep the bridge on transport timeout", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const calls: unknown[] = [];
    const bridge = {
      send: async (...args: unknown[]) => {
        calls.push(args);
        const command = args[0];
        if (command === "bash_notify") return { success: true, watch_id: "watch-1" };
        if (command === "bash_write") return { success: true, bytes_written: 3 };
        if (command === "bash_kill") return { success: true, status: "killed" };
        return { success: true, status: "running", duration_ms: 0 };
      },
    } as unknown as BinaryBridge;
    registerBashTool(api, makeMockContext(bridge));
    const extCtx = { cwd: projectRoot };

    await tools
      .get("bash_status")!
      .execute("call", { task_id: "bash-control" }, undefined, undefined, extCtx);
    await tools
      .get("bash_watch")!
      .execute(
        "call",
        { task_id: "bash-control", pattern: "ready", background: true },
        undefined,
        undefined,
        extCtx,
      );
    await tools
      .get("bash_write")!
      .execute("call", { task_id: "bash-control", input: "abc" }, undefined, undefined, extCtx);
    await tools
      .get("bash_kill")!
      .execute("call", { task_id: "bash-control" }, undefined, undefined, extCtx);

    expect(calls.map((call) => (call as [string])[0])).toEqual([
      "bash_status",
      "bash_notify",
      "bash_write",
      "bash_kill",
    ]);
    for (const call of calls as Array<[string, Record<string, unknown>, Record<string, unknown>]>) {
      expect(call[2].keepBridgeOnTimeout).toBe(true);
      expect(call[2].transportTimeoutMs).toBe(30_000);
    }
  });

  test("bash_kill shows a stop that the build server hasn't confirmed as a reply", async () => {
    const cancelPending =
      "remote cancellation pending for job 1; the job may still run until the build server confirms it stopped; inspect bash_status (never rerun)";
    const tools = new Map<string, MockToolDef>();
    const bridge = {
      send: async () => ({ success: true, status: "running", cancel_pending: cancelPending }),
    } as unknown as BinaryBridge;
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const result = await tools
      .get("bash_kill")!
      .execute("call", { task_id: "bash-1" }, undefined, undefined, { cwd: projectRoot });
    expect((result.content[0] as { text: string }).text).toBe(cancelPending);
  });

  test("bash_kill preserves its outcome and appends each warning", async () => {
    const stateWarning = "The command was stopped, but AFT could not save its state: disk full.";
    const warning =
      "bot_write_revocation_not_durable: the block on this command's bot writes was not saved and lasts only until AFT restarts; check the command's state.";
    const tools = new Map<string, MockToolDef>();
    const bridge = {
      send: async () => ({
        success: true,
        status: "killed",
        kill_state_warning: stateWarning,
        bot_write_revocation_warning: warning,
      }),
    } as unknown as BinaryBridge;
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const result = await tools
      .get("bash_kill")!
      .execute("call", { task_id: "bash-warning" }, undefined, undefined, { cwd: projectRoot });
    expect((result.content[0] as { text: string }).text).toBe(
      `Task bash-warning: killed\n${stateWarning}\n${warning}`,
    );
  });

  test("bash_status text includes a failed task's spawn reason", async () => {
    const reason = "failed to spawn background bash command: No such file or directory";
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({
      status: "failed",
      exit_code: null,
      status_reason: reason,
    });
    registerBashTool(api, makeMockContext(bridge));

    const result = await tools
      .get("bash_status")!
      .execute("call", { task_id: "bash-failed-spawn" }, undefined, undefined, {
        cwd: projectRoot,
      });

    expect(toolText(result)).toContain(reason);
  });

  test("bash_status renders the engine's optional timeout cleanup warning", async () => {
    const warning = "timeout-cleanup-warning-test-payload";
    for (const withWarning of [true, false]) {
      const { bridge } = makeTrackableMockBridge({
        status: "timed_out",
        exit_code: 124,
        output_preview: "captured output",
        output_page_text: "captured page",
        output_next_offset: 13,
        output_has_more: false,
        ...(withWarning ? { timeout_cleanup_warning: warning } : {}),
      });
      const tools = new Map<string, MockToolDef>();
      registerBashTool(makeMockApi(tools), makeMockContext(bridge));
      const status = tools.get("bash_status")!;
      const suffix = withWarning ? `\n${warning}` : "";
      const result = await status.execute(
        "call",
        { task_id: "bash-timeout" },
        undefined,
        undefined,
        { cwd: projectRoot },
      );
      expect(toolText(result)).toBe(
        `Task bash-timeout: timed_out (exit 124)\ncaptured output${suffix}`,
      );
      const paged = await status.execute(
        "call",
        { task_id: "bash-timeout", output_offset: 0 },
        undefined,
        undefined,
        { cwd: projectRoot },
      );
      expect(toolText(paged)).toBe(
        `output page (next output_offset: 13, has_more: false):\ncaptured page${suffix}`,
      );
    }
  });

  test("bash_status forwards extend_timeout with paging and appends the confirmation once", async () => {
    const line =
      "Timeout extended: the task stops at 31 minutes after launch if it is still running.";
    const { bridge, calls } = makeTrackableMockBridge({
      status: "running",
      output_page_text: "captured page",
      output_next_offset: 13,
      output_has_more: false,
      timeout_extension: line,
    });
    const tools = new Map<string, MockToolDef>();
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    const result = await tools
      .get("bash_status")!
      .execute(
        "call",
        { task_id: "bash-running", output_offset: 0, extend_timeout: 60_000 },
        undefined,
        undefined,
        { cwd: projectRoot },
      );
    expect(toolText(result)).toBe(
      `output page (next output_offset: 13, has_more: false):\ncaptured page\n${line}`,
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[1]).toMatchObject({ extend_timeout: 60_000, output_offset: 0 });
  });

  test("PTY lost exit status uses the approved line and real kills stay killed", async () => {
    for (const [status, exitCode, reason, expected] of [
      [
        "fate_unknown",
        null,
        "AFT could not read how it ended",
        "Task bash-lost: exit status unknown (AFT could not read how it ended)",
      ],
      ["killed", 137, "bash_kill", "Task bash-lost: killed (exit 137) 1s"],
    ] as const) {
      const tools = new Map<string, MockToolDef>();
      const { bridge } = makeTrackableMockBridge({
        status,
        mode: "pty",
        exit_code: exitCode,
        duration_ms: 1000,
        status_reason: reason,
      });
      registerBashTool(makeMockApi(tools), makeMockContext(bridge));
      const result = await tools
        .get("bash_status")!
        .execute("call", { task_id: "bash-lost" }, undefined, undefined, { cwd: projectRoot });
      expect(toolText(result)).toBe(expected);
    }
  });

  test("running bash_status shows the full assigned remote job ID", async () => {
    const jobId = "0192a64a-1234-7000-8000-000000000001";
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({
      status: "running",
      remote_job_id: jobId,
      remote_phase_note: "queued on the runner (1 s)",
    });
    registerBashTool(api, makeMockContext(bridge));

    const result = await tools
      .get("bash_status")!
      .execute("call", { task_id: "bash-remote" }, undefined, undefined, { cwd: projectRoot });

    expect(toolText(result)).toContain(`remote job ${jobId}`);
    expect(toolText(result)).toContain("queued on the runner (1 s)");
  });

  test("running bash_status omits the job label before runner acceptance", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({
      status: "running",
      remote_phase_note: "submitting to the runner (capturing inputs; not accepted yet)",
      output_preview: "advice about the files",
      remote_input_advice: "advice about the files",
    });
    registerBashTool(api, makeMockContext(bridge));

    const result = await tools
      .get("bash_status")!
      .execute("call", { task_id: "bash-remote" }, undefined, undefined, { cwd: projectRoot });

    expect(toolText(result)).toContain("Task bash-remote: running");
    expect(toolText(result)).not.toContain("remote job");
    expect(toolText(result).split("\n")[1]).toBe("advice about the files");
  });

  test("bash_status shows AFT's incomplete-listing sentence exactly", async () => {
    const sentence =
      "AFT could not read every process in the task's group, so others may also be running.";
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({
      status: "timed_out",
      exit_code: 124,
      live_descendants: null,
      live_descendants_unavailable: "listing_incomplete",
      live_descendants_summary: sentence,
    });
    registerBashTool(api, makeMockContext(bridge));

    const result = await tools
      .get("bash_status")!
      .execute("call", { task_id: "bash-hidden" }, undefined, undefined, { cwd: projectRoot });

    expect(toolText(result)).toContain(`Task bash-hidden: timed_out (exit 124) · ${sentence}`);
  });

  test("bash_watch pattern substring returns waited matched details", async () => {
    const outputPath = await spill("alpha ready beta\n");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const { bridge, calls } = makeTrackableMockBridge({
        status: "running",
        mode: "pipes",
        output_path: outputPath,
      });
      const ctx = makeMockContext(bridge);
      registerBashTool(api, ctx);
      const result = (await tools
        .get("bash_watch")!
        .execute("call", { task_id: "bash-pi-wait", pattern: "ready" }, undefined, undefined, {
          cwd: projectRoot,
        })) as { details: { waited?: { reason: string; match?: string; match_offset?: number } } };
      expect(toolText(result)).toContain('matched "ready" in stdout at offset 6');
      expect(result.details.waited).toMatchObject({
        reason: "matched",
        match: "ready",
        match_offset: 6,
        match_stream: "stdout",
      });
      expect(calls.some((call) => (call as [string])[0] === "bash_regex_match")).toBe(false);
      const callArgs = calls[0] as [string, Record<string, unknown>, Record<string, unknown>];
      expect(callArgs[2].keepBridgeOnTimeout).toBe(true);
      expect(callArgs[2].transportTimeoutMs).toBe(30_000);
    } finally {
      await rm(join(outputPath, ".."), { recursive: true, force: true });
    }
  });

  test("bash_watch pattern regex routes to bridge and returns waited matched details", async () => {
    const outputPath = await spill("abc ready: 4242\n");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const calls: unknown[] = [];
      const bridge = {
        send: async (...args: unknown[]) => {
          calls.push(args);
          const [command, params] = args as [string, Record<string, unknown>];
          if (command === "bash_regex_match") {
            return {
              success: true,
              matched: params.text === "abc ready: 4242\n",
              match_text: "ready: 4242",
              match_offset: 4,
              match_index_chars: 4,
            };
          }
          return addArtifactBytes(command, params, {
            success: true,
            status: "running",
            mode: "pipes",
            output_path: outputPath,
          });
        },
      } as unknown as BinaryBridge;
      registerBashTool(api, makeMockContext(bridge));

      const result = (await tools
        .get("bash_watch")!
        .execute(
          "call",
          { task_id: "bash-pi-regex", pattern: { regex: "ready: \\d+" } },
          undefined,
          undefined,
          { cwd: projectRoot },
        )) as { details: { waited?: { reason: string; match?: string; match_offset?: number } } };

      expect(toolText(result)).toContain('matched "ready: 4242" in stdout at offset 4');
      expect(result.details.waited).toMatchObject({
        reason: "matched",
        match: "ready: 4242",
        match_offset: 4,
      });
      expect(calls.filter((call) => (call as [string])[0] === "bash_regex_match")).toEqual([
        expect.arrayContaining([
          "bash_regex_match",
          expect.objectContaining({ pattern: "ready: \\d+", text: "" }),
        ]),
        expect.arrayContaining([
          "bash_regex_match",
          expect.objectContaining({ pattern: "ready: \\d+", text: "abc ready: 4242\n" }),
        ]),
      ]);
    } finally {
      await rm(join(outputPath, ".."), { recursive: true, force: true });
    }
  });

  test("bash_watch pattern regex surfaces invalid_regex as invalid_request", async () => {
    const outputPath = await spill("abc ready\n");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const bridge = {
        send: async (command: string) => {
          if (command === "bash_regex_match") {
            return { success: false, code: "invalid_regex", message: "unclosed group" };
          }
          return {
            success: true,
            status: "running",
            mode: "pipes",
            output_path: outputPath,
          };
        },
      } as unknown as BinaryBridge;
      registerBashTool(api, makeMockContext(bridge));

      await expect(
        tools
          .get("bash_watch")!
          .execute(
            "call",
            { task_id: "bash-pi-regex-invalid", pattern: { regex: "(" } },
            undefined,
            undefined,
            { cwd: projectRoot },
          ),
      ).rejects.toThrow("invalid_request: invalid_regex");
    } finally {
      await rm(join(outputPath, ".."), { recursive: true, force: true });
    }
  });

  test("bash_watch scans stderr_path as well as output_path", async () => {
    const spill = await spillPair("stdout\n", "warning: READY on stderr\n");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const { bridge } = makeTrackableMockBridge({
        status: "running",
        mode: "pipes",
        output_path: spill.stdoutPath,
        stderr_path: spill.stderrPath,
      });
      const ctx = makeMockContext(bridge);
      registerBashTool(api, ctx);
      const result = (await tools
        .get("bash_watch")!
        .execute("call", { task_id: "bash-pi-stderr", pattern: "READY" }, undefined, undefined, {
          cwd: projectRoot,
        })) as { details: { waited?: { reason: string; match?: string; match_offset?: number } } };
      expect(toolText(result)).toContain('matched "READY" in stderr at offset 9');
      expect(result.details.waited).toMatchObject({
        reason: "matched",
        match: "READY",
        match_offset: 9,
        match_stream: "stderr",
      });
    } finally {
      await rm(spill.dir, { recursive: true, force: true });
    }
  });

  test("bash_watch does not combine stdout and stderr into a fabricated match", async () => {
    const spill = await spillPair("ERR", "OR");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const { bridge } = makeTrackableMockBridge({
        status: "completed",
        exit_code: 0,
        mode: "pipes",
        output_path: spill.stdoutPath,
        stderr_path: spill.stderrPath,
      });
      registerBashTool(api, makeMockContext(bridge));

      const result = (await tools
        .get("bash_watch")!
        .execute(
          "call",
          { task_id: "bash-pi-stream-boundary", pattern: "ERROR" },
          undefined,
          undefined,
          { cwd: projectRoot },
        )) as { details: { waited?: { reason: string } } };

      expect(toolText(result)).toContain("task exited (completed, exit 0)");
      expect(toolText(result)).not.toContain("matched");
      expect(result.details.waited?.reason).toBe("exited");
    } finally {
      await rm(spill.dir, { recursive: true, force: true });
    }
  });

  test("bash_watch preserves a same-stream match split across poll reads", async () => {
    const spill = await spillPair("RE", "");
    let polls = 0;
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const bridge = {
        send: async (command: string, params: Record<string, unknown> = {}) => {
          if (command === "bash_status") {
            polls += 1;
            if (polls === 2) await appendFile(spill.stdoutPath, "ADY");
          }
          return addArtifactBytes(command, params, {
            success: true,
            status: "running",
            mode: "pipes",
            output_path: spill.stdoutPath,
            stderr_path: spill.stderrPath,
          });
        },
      } as unknown as BinaryBridge;
      registerBashTool(api, makeMockContext(bridge));

      const result = (await tools
        .get("bash_watch")!
        .execute(
          "call",
          { task_id: "bash-pi-same-stream-boundary", pattern: "READY", timeout_ms: 500 },
          undefined,
          undefined,
          { cwd: projectRoot },
        )) as {
        details: {
          waited?: {
            reason: string;
            match?: string;
            match_offset?: number;
            match_stream?: string;
          };
        };
      };

      expect(toolText(result)).toContain('matched "READY" in stdout at offset 0');
      expect(result.details.waited).toMatchObject({
        reason: "matched",
        match: "READY",
        match_offset: 0,
        match_stream: "stdout",
      });
      expect(polls).toBe(2);
    } finally {
      await rm(spill.dir, { recursive: true, force: true });
    }
  });

  test("bash_watch scans terminal output before returning exited", async () => {
    const outputPath = await spill("pattern exists and match wins\n");
    try {
      const tools = new Map<string, MockToolDef>();
      const api = makeMockApi(tools);
      const { bridge } = makeTrackableMockBridge({
        status: "completed",
        exit_code: 0,
        mode: "pipes",
        output_path: outputPath,
      });
      const ctx = makeMockContext(bridge);
      registerBashTool(api, ctx);
      const result = (await tools
        .get("bash_watch")!
        .execute("call", { task_id: "bash-pi-race", pattern: "pattern" }, undefined, undefined, {
          cwd: projectRoot,
        })) as { details: { waited?: { reason: string; match?: string; match_offset?: number } } };
      expect(toolText(result)).toContain('matched "pattern" in stdout at offset 0');
      expect(toolText(result)).not.toContain("task exited");
      expect(result.details.waited).toMatchObject({ reason: "matched", match_offset: 0 });
    } finally {
      await rm(join(outputPath, ".."), { recursive: true, force: true });
    }
  });

  /** A bridge that serves an exited task's stdout the way bash_status pages
   * it: at most 64 KiB per call from the requested offset, with
   * output_has_more. */
  function pagedExitedBridge(
    stdout: Buffer,
    onPage?: () => void,
    regexEngine: (params: Record<string, unknown>) => unknown = regexMatchLikeEngine,
    pageBytes = 64 * 1024,
  ) {
    const offsets: unknown[] = [];
    const bridge = {
      send: async (command: string, params: Record<string, unknown> = {}) => {
        if (command === "bash_regex_match") return regexEngine(params);
        if (command !== "bash_status") return { success: true };
        onPage?.();
        offsets.push(params.output_offset);
        const offset = Number(params.output_offset ?? 0);
        const page = stdout.subarray(offset, offset + pageBytes);
        const next = offset + page.length;
        return {
          success: true,
          status: "completed",
          exit_code: 0,
          mode: "pipes",
          output_chunk_base64: page.toString("base64"),
          output_next_offset: next,
          output_has_more: next < stdout.length,
          stderr_chunk_base64: "",
          stderr_next_offset: 0,
          stderr_has_more: false,
        };
      },
    } as unknown as BinaryBridge;
    return { bridge, offsets };
  }

  async function watchPaged(bridge: BinaryBridge, params: Record<string, unknown>) {
    const tools = new Map<string, MockToolDef>();
    registerBashTool(makeMockApi(tools), makeMockContext(bridge));
    return toolText(
      await tools.get("bash_watch")!.execute("call", params, undefined, undefined, {
        cwd: projectRoot,
      }),
    );
  }

  /** Answers bash_regex_match like the engine: a multi-line regex searched from
   * the optional `start` byte offset with the text before it as context (Rust's
   * find_at), the first match, its byte offset, and `start` echoed back. JS
   * RegExp stands in for Rust regex syntax. */
  function regexMatchLikeEngine(params: Record<string, unknown>) {
    const text = String(params.text ?? "");
    // serde_json refuses a lone surrogate escape, so the engine never sees one.
    if (/[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/.test(text)) {
      return { success: false, code: "invalid_request", message: "lone surrogate in text" };
    }
    const start = Number(params.start ?? 0);
    const bytes = Buffer.from(text);
    if (start > bytes.length || (start < bytes.length && (bytes[start]! & 0xc0) === 0x80)) {
      return { success: false, code: "invalid_request", message: "start is not a char boundary" };
    }
    const regex = new RegExp(String(params.pattern), "gm");
    regex.lastIndex = Buffer.from(text).subarray(0, start).toString().length;
    const found = regex.exec(text);
    const echo = params.start === undefined ? {} : { start };
    if (!found) return { success: true, matched: false, ...echo };
    return {
      success: true,
      matched: true,
      match_text: found[0],
      match_offset: Buffer.byteLength(text.slice(0, found.index)),
      match_index_chars: found.index,
      ...echo,
    };
  }

  /** An engine released before `start` existed: it ignores the field and
   * searches the whole text, which then starts with the context character. */
  function regexMatchLikeOlderEngine(params: Record<string, unknown>) {
    const { start: _ignored, ...rest } = params;
    const { start: _echo, ...reply } = regexMatchLikeEngine(rest) as Record<string, unknown>;
    return reply;
  }

  /** `head` ends exactly at the first 64 KiB page edge and `tail` follows it. */
  function acrossFirstPage(head: string, tail: string): Buffer {
    return Buffer.concat([
      Buffer.alloc(64 * 1024 - Buffer.byteLength(head), "."),
      Buffer.from(head + tail),
    ]);
  }

  async function watchExitedRegex(
    stdout: Buffer,
    regex: string,
    regexEngine?: (params: Record<string, unknown>) => unknown,
  ): Promise<string> {
    const { bridge } = pagedExitedBridge(stdout, undefined, regexEngine);
    return await watchPaged(bridge, { task_id: "bash-paged-regex", pattern: { regex } });
  }

  test("an end anchor at a page edge is not a match when the output continues", async () => {
    const result = await watchExitedRegex(acrossFirstPage("READY", "-NOT\n"), "READY$");
    expect(result).not.toContain("matched");
    expect(result).toContain("task exited (completed, exit 0)");
    // At the true end of the output the same anchor still matches.
    const atEnd = await watchExitedRegex(acrossFirstPage("READY", ""), "READY$");
    expect(atEnd).toContain('matched "READY" in stdout at offset 65531');
  });

  test("an end anchor held at a page edge is found when a full next page starts a line", async () => {
    // The second page is a full 64 KiB, so trimming to the window would drop
    // the held READY unless it is kept until this page settles it.
    const stdout = acrossFirstPage("READY", `\n${"z".repeat(64 * 1024 - 1)}`);
    const result = await watchExitedRegex(stdout, "READY$");
    expect(result).toContain('matched "READY" in stdout at offset 65531');
    expect(result).not.toContain("incomplete");
  });

  test("an open-ended held match cannot grow the scan buffer past its cap", async () => {
    // BEGIN[\s\S]* matches up to the end of every page, so each page would
    // hold it again at the same offset if the hold had no limit.
    const stdout = Buffer.concat([Buffer.from("BEGIN"), Buffer.alloc(8 * 64 * 1024, "x")]);
    let largestScan = 0;
    const result = await watchExitedRegex(stdout, "BEGIN[\\s\\S]*", (params) => {
      largestScan = Math.max(largestScan, Buffer.byteLength(String(params.text ?? "")));
      return regexMatchLikeEngine(params);
    });
    // The window plus one page, plus at most one context character.
    expect(largestScan).toBeLessThanOrEqual(2 * 64 * 1024 + 4);
    expect(result).not.toContain("matched");
    expect(result).toContain(REGEX_WINDOW_SCAN_INCOMPLETE_TEXT);
  });

  test("a word boundary at a page edge is not a match when the word continues", async () => {
    const result = await watchExitedRegex(acrossFirstPage(" READY", "NESS\n"), "\\bREADY\\b");
    expect(result).not.toContain("matched");
    const real = await watchExitedRegex(acrossFirstPage(" READY", " now\n"), "\\bREADY\\b");
    expect(real).toContain('matched "READY" in stdout at offset 65531');
  });

  test("a regex match longer than the scan window reports an incomplete scan", async () => {
    const stdout = Buffer.concat([
      Buffer.from("BEGIN\n"),
      Buffer.alloc(200 * 1024, "x"),
      Buffer.from("\nEND\n"),
    ]);
    const result = await watchExitedRegex(stdout, "BEGIN[\\s\\S]*END");
    expect(result).not.toContain("matched");
    expect(result).toContain(
      `task exited (completed, exit 0). ${REGEX_WINDOW_SCAN_INCOMPLETE_TEXT}`,
    );
  });

  test("a regex match shorter than the window is found across small pages", async () => {
    const stdout = Buffer.alloc(80 * 1024, "x");
    stdout.write("BEGIN", 0);
    stdout.write("END", 61_440);
    const { bridge } = pagedExitedBridge(stdout, undefined, undefined, 20 * 1024);
    const result = await watchPaged(bridge, {
      task_id: "bash-small-pages",
      pattern: { regex: "BEGINx*END" },
    });
    expect(result).toContain("in stdout at offset 0.");
    expect(result).toContain("; matched ");
  });

  test("output removed between two polls neither joins its neighbours nor goes unreported", async () => {
    // The first poll reads the "RE" of "RExxADY". Reading on at the old offset
    // after two bytes were removed would give "ADY". Four removed bytes include
    // the unread "xx".
    for (const [removed, incomplete] of [
      [2, ""],
      [4, ` ${OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT}`],
    ] as const) {
      let polls = 0;
      const bridge = {
        send: async (_command: string, params: Record<string, unknown> = {}) => {
          const first = polls++ === 0;
          const left = Buffer.from(first ? "RE" : "RExxADY".slice(removed));
          return {
            success: true,
            status: first ? "running" : "completed",
            exit_code: first ? undefined : 0,
            mode: "pipes",
            output_chunk_base64: left.subarray(Number(params.output_offset)).toString("base64"),
            output_next_offset: left.length,
            output_has_more: false,
            ...(first ? {} : { output_removed_bytes: removed }),
          };
        },
      } as unknown as BinaryBridge;
      const result = await watchPaged(bridge, { task_id: "bash-cut", pattern: "READY" });
      expect(result).not.toContain("matched");
      expect(result.split("\n")[1]).toEndWith(`task exited (completed, exit 0).${incomplete}`);
    }
  });

  test("an absent regex is incomplete only when the scan window dropped output", async () => {
    const large = Buffer.alloc(200 * 1024, "x");
    expect(await watchExitedRegex(large, "NEVER")).toContain(REGEX_WINDOW_SCAN_INCOMPLETE_TEXT);
    const small = await watchExitedRegex(Buffer.alloc(1024, "x"), "NEVER");
    expect(small).toContain("task exited (completed, exit 0).");
    expect(small).not.toContain("incomplete");
    // A literal keeps an exact tail, so trimming loses nothing.
    const { bridge } = pagedExitedBridge(large);
    const literal = await watchPaged(bridge, { task_id: "bash-paged-literal", pattern: "NEVER" });
    expect(literal).toContain("task exited (completed, exit 0).");
    expect(literal).not.toContain("incomplete");
  });

  /** Two full 64 KiB pages and a tail: `before` ends the first page and the
   * second starts with `head`. Scanning the second page trims the window to
   * start exactly at `head`, with `before` as the only character before it. */
  function trimmedStart(before: string, head: string): Buffer {
    return Buffer.concat([
      Buffer.alloc(64 * 1024 - 1, "x"),
      Buffer.from(before + head),
      Buffer.alloc(64 * 1024 - Buffer.byteLength(head), "y"),
      Buffer.from("tail\n"),
    ]);
  }

  test("a line anchor at a trimmed window start sees the real preceding character", async () => {
    const afterX = await watchExitedRegex(trimmedStart("x", "READY"), "^READY");
    expect(afterX).not.toContain("matched");
    const afterNewline = await watchExitedRegex(trimmedStart("\n", "READY"), "^READY");
    expect(afterNewline).toContain('matched "READY" in stdout at offset 65536');
  });

  test("a word boundary at a trimmed window start sees the real preceding character", async () => {
    const afterX = await watchExitedRegex(trimmedStart("x", "READY"), "\\bREADY");
    expect(afterX).not.toContain("matched");
    const afterSpace = await watchExitedRegex(trimmedStart(" ", "READY"), "\\bREADY");
    expect(afterSpace).toContain('matched "READY" in stdout at offset 65536');
  });

  test("a window trim that lands inside an emoji still finds READY after it", async () => {
    // The emoji ends the first page. After the second page, the 64 KiB byte
    // window would start on the emoji's second UTF-16 unit, a lone surrogate.
    const stdout = Buffer.concat([
      Buffer.alloc(64 * 1024 - 4, "x"),
      Buffer.from("😀"),
      Buffer.from("READY"),
      Buffer.alloc(64 * 1024 - 3 - 5, "y"),
    ]);
    const result = await watchExitedRegex(stdout, "READY");
    expect(result).toContain('matched "READY" in stdout at offset 65536');
  });

  test("an older engine that ignores start cannot match on the context character", async () => {
    // The real output has "x" after 64 KiB of "x", so ^xREADY is no match.
    // An engine that ignores `start` sees the context "x" as the start of input.
    const result = await watchExitedRegex(
      trimmedStart("x", "READY"),
      "^xREADY",
      regexMatchLikeOlderEngine,
    );
    expect(result).not.toContain("matched");
  });

  test("a regex match straddling two pages is found once at its offset", async () => {
    const result = await watchExitedRegex(
      acrossFirstPage("BOUND", "ARY-7\nmore\nBOUNDARY-8\n"),
      "BOUNDARY-\\d",
    );
    expect(result).toContain('matched "BOUNDARY-7" in stdout at offset 65531');
  });

  test("watch drains an exited task's pages and finds a match after 64 KiB", async () => {
    const stdout = Buffer.concat([Buffer.alloc(64 * 1024, "x"), Buffer.from("READY\n")]);
    const { bridge, offsets } = pagedExitedBridge(stdout);
    const text = await watchPaged(bridge, { task_id: "bash-paged-exit", pattern: "READY" });
    expect(text).toContain('matched "READY" in stdout at offset 65536');
    expect(offsets).toEqual([0, 65536]);
  });

  test("watch matches a literal whose UTF-8 character crosses a 64 KiB page edge", async () => {
    // "€" is three bytes; it starts one byte before the first page ends.
    const stdout = Buffer.concat([Buffer.alloc(64 * 1024 - 1, "x"), Buffer.from("€-READY\n")]);
    const { bridge } = pagedExitedBridge(stdout);
    const text = await watchPaged(bridge, { task_id: "bash-paged-utf8", pattern: "€-READY" });
    expect(text).toContain('matched "€-READY" in stdout at offset 65535');
  });

  test("watch that runs out of time mid-drain says the scan is incomplete", async () => {
    const real = { now: watchClock.now, sleep: watchClock.sleep };
    let now = 0;
    watchClock.now = () => now;
    watchClock.sleep = async () => {};
    try {
      // Each page read takes 600 ms of the 1 s watch, so the drain cannot finish.
      const { bridge } = pagedExitedBridge(Buffer.alloc(3 * 64 * 1024, "x"), () => {
        now += 600;
      });
      const text = await watchPaged(bridge, {
        task_id: "bash-paged-expired",
        pattern: "NEVER",
        timeout_ms: 1_000,
      });
      expect(text).toContain("The task already exited; the pattern scan is incomplete.");
      expect(text).not.toContain("still running");
      expect(text).not.toContain("without match");
      expect(text).not.toContain("task exited (");
    } finally {
      watchClock.now = real.now;
      watchClock.sleep = real.sleep;
    }
  });

  test("bash_watch exit-only returns waited exited details", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge } = makeTrackableMockBridge({
      status: "completed",
      exit_code: 0,
      output_preview: "done",
    });
    const ctx = makeMockContext(bridge);
    registerBashTool(api, ctx);
    // bash_watch with no pattern in sync mode waits for exit
    const result = (await tools
      .get("bash_watch")!
      .execute("call", { task_id: "bash-pi-exit" }, undefined, undefined, {
        cwd: projectRoot,
      })) as { details: { waited?: { reason: string } } };
    expect(toolText(result)).toContain("task exited (completed, exit 0)");
    expect(result.details.waited?.reason).toBe("exited");
  });

  // ─── a watch waits for AFT's own report of the end ───

  /** Watch a task of 60 s on simulated time. `at` runs once at that time. */
  async function watchMinute(options: {
    pattern?: string;
    statusEndsAt?: number;
    at?: { ms: number; run: (sessionID: string) => void };
    onStatus?: (sessionID: string, now: number) => void;
  }) {
    __resetBgNotificationStateForTests();
    __resetSyncWatchAbortForTests();
    const sessionID = "s-end-report";
    const { at } = options;
    const clock = useFakeWatchClock(at && { ms: at.ms, run: () => at.run(sessionID) });
    const listeners = { left: 0, most: 0 };
    const { onSyncWatchAbort } = syncWatchAbort;
    const listening = spyOn(syncWatchAbort, "onSyncWatchAbort").mockImplementation(
      (session: string | undefined, listener: () => void) => {
        const remove = onSyncWatchAbort(session, listener);
        listeners.left += 1;
        listeners.most = Math.max(listeners.most, listeners.left);
        return () => {
          listeners.left -= 1;
          remove();
        };
      },
    );
    try {
      let polls = 0;
      let longestGap = 0;
      let lastPoll = 0;
      const bridge = {
        send: async (command: string) => {
          if (command !== "bash_status") return { success: true };
          polls += 1;
          longestGap = Math.max(longestGap, clock.now() - lastPoll);
          lastPoll = clock.now();
          options.onStatus?.(sessionID, lastPoll);
          return clock.now() < (options.statusEndsAt ?? 60_000)
            ? { success: true, status: "running", mode: "pipes" }
            : { success: true, status: "completed", exit_code: 0, mode: "pipes" };
        },
      } as unknown as BinaryBridge;
      const extCtx = {
        cwd: projectRoot,
        hasUI: true,
        sessionManager: { getSessionId: () => sessionID },
      };
      const result = await createBashWatchTool(makeMockContext(bridge)).execute(
        "call",
        { task_id: "bash-minute", pattern: options.pattern, timeout_ms: 600_000 },
        undefined,
        undefined,
        extCtx as never,
      );
      return { polls, longestGap, listeners, result: toolText(result), waited: clock.now() };
    } finally {
      listening.mockRestore();
      clock.restore();
      // A pushed match leaves a wake timer.
      __resetBgNotificationStateForTests();
    }
  }

  const pushContext = (sessionID: string) => ({
    ctx: makeMockContext(makeMockBridge()),
    directory: projectRoot,
    sessionID,
    runtime: { sendUserMessage: () => {} },
  });

  const reportEnd = (sessionID: string) =>
    void handlePushedBgCompletion(pushContext(sessionID), {
      task_id: "bash-minute",
      status: "completed",
      exit_code: 0,
      command: "build",
    });

  /** AFT reports the end of a task that has a background watch as a match. */
  const reportTaskExit = (sessionID: string) =>
    void handlePushedPatternMatch(pushContext(sessionID), {
      task_id: "bash-minute",
      session_id: sessionID,
      watch_id: "watch-minute",
      match_text: "",
      match_offset: 0,
      context: "task exited",
      once: true,
      reason: "task_exit",
    });

  test("a watch without a pattern waits for the end report and seldom asks", async () => {
    const run = await watchMinute({ at: { ms: 60_000, run: reportEnd } });
    expect(run.result).toContain("task exited (completed, exit 0)");
    expect(run.waited).toBe(60_000);
    expect(run.polls).toBeLessThan(30);
  });

  test("the task_exit match of a background watch ends a watch without a pattern", async () => {
    const run = await watchMinute({ at: { ms: 60_000, run: reportTaskExit } });
    expect(run.result).toContain("task exited (completed, exit 0)");
    expect(run.waited).toBe(60_000);
    expect(run.polls).toBeLessThan(30);
  });

  test("a new message ends a watch that waits for the end report at once", async () => {
    const run = await watchMinute({ at: { ms: 40_000, run: signalSyncWatchAbort } });
    expect(run.result).toContain("interrupted because you sent a message");
    expect(run.waited).toBe(40_000);
  });

  test("a watch whose end report never comes still sees the end", async () => {
    const run = await watchMinute({ statusEndsAt: 110_000 });
    expect(run.result).toContain("task exited (completed, exit 0)");
    expect(run.longestGap).toBeLessThanOrEqual(10_000);
    expect(run.polls).toBeLessThan(30);
  });

  test("a message that woke a watch ends it although a second watch cleared the flag", async () => {
    const run = await watchMinute({
      at: { ms: 40_000, run: signalSyncWatchAbort },
      // The second watch starts while the status question of the first is on its way.
      onStatus: (sessionID, now) => {
        if (now >= 40_000) clearSyncWatchAbort(sessionID);
      },
    });
    expect(run.result).toContain("interrupted because you sent a message");
    expect(run.waited).toBe(40_000);
  });

  for (const timesOut of [false, true]) {
    test(`a message during a status question that ${timesOut ? "times out" : "is answered"} ends the watch`, async () => {
      let messageAt: number | undefined;
      const run = await watchMinute({
        onStatus: (sessionID, now) => {
          if (now < 40_000) return;
          messageAt ??= now;
          signalSyncWatchAbort(sessionID);
          // A second watch of the session starts before the reply.
          clearSyncWatchAbort(sessionID);
          if (timesOut) throw new BridgeTransportTimeoutError("bash_status", 5_000, "timed out");
        },
      });
      expect(run.result).toContain("interrupted because you sent a message");
      expect(run.waited).toBe(messageAt);
      expect(run.listeners).toEqual({ left: 0, most: 2 });
    });
  }

  test("a watch with a pattern reads the output at the usual pace", async () => {
    const run = await watchMinute({ pattern: "READY", at: { ms: 60_000, run: reportEnd } });
    expect(run.polls).toBeGreaterThan(200);
  });

  test("renderCall returns Text component", () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge();
    const ctx = makeMockContext(mockBridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    expect(bashTool.renderCall).toBeDefined();

    // With description
    const withDesc = bashTool.renderCall!(
      { command: "echo test", description: "Print greeting" },
      mockTheme,
      { lastComponent: undefined, isError: false },
    );
    expect(withDesc).toBeInstanceOf(Text);

    // With long command (should be shortened)
    const longCmd = "a".repeat(100);
    const withLongCmd = bashTool.renderCall!({ command: longCmd }, mockTheme, {
      lastComponent: undefined,
      isError: false,
    });
    expect(withLongCmd).toBeInstanceOf(Text);
  });

  test("renderResult returns appropriate component types", () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge();
    const ctx = makeMockContext(mockBridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    expect(bashTool.renderResult).toBeDefined();

    // Success result with bg_completions
    const successResult = {
      content: [{ type: "text", text: "output" }],
      details: {
        exit_code: 0,
        duration_ms: 150,
        bg_completions: [
          { task_id: "task-1", status: "completed", exit_code: 0, command: "npm install" },
        ],
      },
    };

    const rendered = bashTool.renderResult!(successResult, { expanded: true }, mockTheme, {
      lastComponent: undefined,
      isError: false,
    });

    expect(rendered).toBeInstanceOf(Container);

    // Error result
    const errorResult = {
      content: [{ type: "text", text: "Command failed" }],
      details: { exit_code: 1 },
    };

    const errorRendered = bashTool.renderResult!(errorResult, {}, mockTheme, {
      lastComponent: undefined,
      isError: true,
    });

    expect(errorRendered).toBeInstanceOf(Text);
  });

  test("renderResult follows Pi's collapsed and expanded result contract", () => {
    const tools = new Map<string, MockToolDef>();
    registerBashTool(makeMockApi(tools), makeMockContext(makeMockBridge()));
    const bashTool = tools.get("bash")!;
    const largeResult = {
      content: [
        {
          type: "text",
          text: ["first output", "second", "third", "fourth", "fifth", "sixth"].join("\n"),
        },
      ],
      details: { exit_code: 0 },
    };
    const renderText = (value: unknown): string =>
      (value as { render: (width: number) => string[] }).render(200).join("\n");

    const collapsed = renderText(
      bashTool.renderResult!(largeResult, { expanded: false }, mockTheme, {
        lastComponent: undefined,
        isError: false,
      }),
    );
    expect(collapsed).toContain("exit 0: first output");
    expect(collapsed).not.toContain("sixth");

    const omitted = renderText(
      bashTool.renderResult!(largeResult, undefined, mockTheme, {
        lastComponent: undefined,
        isError: false,
      }),
    );
    expect(omitted).toContain("exit 0: first output");
    expect(omitted).not.toContain("sixth");

    const expanded = renderText(
      bashTool.renderResult!(largeResult, { expanded: true }, mockTheme, {
        lastComponent: undefined,
        isError: false,
      }),
    );
    expect(expanded).toContain("sixth");

    const tiny = renderText(
      bashTool.renderResult!(
        { content: [{ type: "text", text: "one\ntwo" }], details: { exit_code: 0 } },
        { expanded: false },
        mockTheme,
        { lastComponent: undefined, isError: false },
      ),
    );
    expect(tiny).toContain("one");
    expect(tiny).toContain("two");
  });

  test("handles missing bg_completions gracefully", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const mockBridge = makeMockBridge({
      output: "Simple output",
      exit_code: 0,
      // No bg_completions field
    });
    const ctx = makeMockContext(mockBridge);

    registerBashTool(api, ctx);

    const bashTool = tools.get("bash")!;
    const extCtx: MockExtensionContext = { cwd: projectRoot, hasUI: false };

    const result = (await bashTool.execute(
      "test-call",
      { command: "echo test" },
      undefined,
      undefined,
      extCtx,
    )) as { content: Array<{ text: string }>; details: { bg_completions?: unknown[] } };

    // Should not have bg_completions in details
    expect(result.details.bg_completions).toBeUndefined();

    // Text should not contain background task notifications
    expect(result.content[0].text).toBe("Simple output");
  });
});

/**
 * Standalone `registerBashTool` registers the four background companions
 * exactly when the resolved `bash.background` is on. They only act on
 * background tasks, so with background off they would be tools with nothing
 * to act on. The other runtime gates never remove a registration; the engine
 * reports them when called.
 */
describe("registerBashTool registers companions only while bash.background is on", () => {
  function registerWithConfig(config: PluginContext["config"]) {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const bridge = makeMockBridge();
    const ctx: PluginContext = {
      pool: { getBridge: () => bridge } as unknown as PluginContext["pool"],
      config,
      storageDir: "/tmp/test",
    };
    registerBashTool(api, ctx);
    return tools;
  }

  function expectBackgroundControls(tools: Map<string, MockToolDef>, present: boolean): void {
    for (const name of ["bash_status", "bash_watch", "bash_write", "bash_kill"]) {
      if (present) {
        expect(tools.get(name)).toBeDefined();
      } else {
        expect(tools.get(name)).toBeUndefined();
      }
    }
  }

  test("default resolved config → full bash surface registered", () => {
    const tools = registerWithConfig({} as PluginContext["config"]);
    expect(tools.get("bash")).toBeDefined();
    expectBackgroundControls(tools, true);
  });

  test("bash.background=false → bash registered without companions", () => {
    const tools = registerWithConfig({ bash: { background: false } } as PluginContext["config"]);
    expect(tools.get("bash")).toBeDefined();
    expectBackgroundControls(tools, false);
  });

  test("bash.enabled=false → bash registered with companions", () => {
    const tools = registerWithConfig({ bash: { enabled: false } } as PluginContext["config"]);
    expect(tools.get("bash")).toBeDefined();
    expectBackgroundControls(tools, true);
  });

  test("bash_status and bash_kill execute with task_id request shape", async () => {
    const tools = new Map<string, MockToolDef>();
    const api = makeMockApi(tools);
    const { bridge, calls } = makeTrackableMockBridge({ status: "completed", exit_code: 0 });
    const ctx: PluginContext = {
      pool: { getBridge: () => bridge } as unknown as PluginContext["pool"],
      config: { bash: { background: true } } as PluginContext["config"],
      storageDir: "/tmp/test",
    };
    registerBashTool(api, ctx);

    await tools
      .get("bash_status")!
      .execute("status-call", { task_id: "bash-123" }, undefined, undefined, {
        cwd: projectRoot,
      });
    await tools
      .get("bash_kill")!
      .execute("kill-call", { task_id: "bash-123" }, undefined, undefined, {
        cwd: projectRoot,
      });

    expect((calls[0] as [string, Record<string, unknown>])[0]).toBe("bash_status");
    expect((calls[0] as [string, Record<string, unknown>])[1]).toEqual({ task_id: "bash-123" });
    expect((calls[1] as [string, Record<string, unknown>])[0]).toBe("bash_kill");
    expect((calls[1] as [string, Record<string, unknown>])[1]).toEqual({ task_id: "bash-123" });
  });

  test("bash_kill reports the runner answer without claiming a known task outcome", async () => {
    for (const remote_cancel of [
      "runner confirmed cancellation",
      "runner reports job already ended",
      "remote cancellation unconfirmed; outcome is still unknown: runner unavailable",
    ]) {
      const tools = new Map<string, MockToolDef>();
      const { bridge } = makeTrackableMockBridge({ status: "fate_unknown", remote_cancel });
      const ctx: PluginContext = {
        pool: { getBridge: () => bridge } as unknown as PluginContext["pool"],
        config: { bash: { background: true } } as PluginContext["config"],
        storageDir: "/tmp/test",
      };
      registerBashTool(makeMockApi(tools), ctx);
      const result = await tools
        .get("bash_kill")!
        .execute("kill-call", { task_id: "bash-unknown" }, undefined, undefined, {
          cwd: projectRoot,
        });
      expect(result.content).toEqual([
        { type: "text", text: `Task bash-unknown: fate_unknown · ${remote_cancel}` },
      ]);
    }
  });
});

describe("bash tool description (agent-facing wording)", () => {
  function registeredDescription(
    aftSearchRegistered: boolean,
    configOverride?: Record<string, unknown>,
  ): { description: string } {
    let captured: { description: string } | null = null;
    const api = {
      registerTool: (def: { name: string; description: string }) => {
        // registerBashTool registers bash + bash_status/kill/watch/write —
        // only the bash tool itself carries the code-search prohibition.
        if (def.name !== "bash") return;
        captured = { description: def.description };
      },
    } as unknown as ExtensionAPI;
    const ctx = makeMockContext({} as BinaryBridge);
    if (configOverride) ctx.config = configOverride as PluginContext["config"];
    registerBashTool(api, ctx, aftSearchRegistered);
    if (!captured) throw new Error("registerTool was not called");
    return captured;
  }

  test("prohibits bash code search and steers to aft_search when registered", () => {
    const { description } = registeredDescription(true);
    expect(description).toContain(
      "Don't use bash to search or read code: use aft_search (a question, or a pattern ranked by relevance), grep (every matching line), read, aft_outline or aft_zoom.",
    );
  });

  test("replaces zoom steering with read when zoom is disabled", () => {
    const { description } = registeredDescription(true, { disabled_tools: ["aft_zoom"] });
    expect(description).toContain("aft_search");
    expect(description).toContain("aft_outline");
    expect(description).toContain("read");
    expect(description).not.toContain("aft_zoom");
  });

  test("steers to the grep tool when aft_search is not registered", () => {
    const { description } = registeredDescription(false);
    expect(description).toContain(
      "Don't use bash to search or read code: use grep (every matching line)",
    );
    expect(description).not.toContain("aft_search");
  });

  test("contains no internal vocabulary agents don't care about", () => {
    for (const flag of [true, false]) {
      const { description } = registeredDescription(flag);
      expect(description.toLowerCase()).not.toContain("hoisted");
      expect(description.toLowerCase()).not.toContain("rust bash handler");
      expect(description.toLowerCase()).not.toContain("rewrit");
    }
  });

  test("background on steers long waits to work or the completion reminder", () => {
    const on = registeredDescription(true).description;
    // Lead with foreground-returns-inline and the explicit wait knob for known long commands.
    expect(on).toContain("foreground");
    expect(on).toContain("wait: true");
    expect(on).toContain("Use background: true only when you have other work to do meanwhile.");
    expect(on).toContain(
      "bash_watch is for a short remaining wait; for anything longer, keep working and let the reminder wake you.",
    );
  });

  test("bash_watch and bash_status agent-facing descriptions", () => {
    const ctx = makeMockContext({} as BinaryBridge);
    const watch = createBashWatchTool(ctx);
    expect(watch.description).toContain("short remaining wait on a task");
    expect(watch.description).toContain(
      "In a main session, use a synchronous watch for a short remaining wait. In a delegated session, omit the duration unless you need a shorter wait; if the task is still running when the watch returns, call it again",
    );
    expect(watch.description).toContain(
      "first do the work that doesn't need the result, end the turn only when everything left needs it",
    );
    expect(watch.description).toContain("bash({wait:true})");
    expect(watch.description).toContain("Never loop bash_status");
    const status = createBashStatusTool(ctx);
    expect(status.description).toContain("never loop");
    expect(status.description).toContain("To wait, use bash_watch");
  });

  test("bash background param steers to bash_watch not poll", () => {
    let backgroundDesc = "";
    const api = {
      registerTool: (def: {
        name: string;
        parameters?: { properties?: Record<string, unknown> };
      }) => {
        if (def.name !== "bash") return;
        const bg = def.parameters?.properties?.background as { description?: string } | undefined;
        backgroundDesc = bg?.description ?? "";
      },
    } as unknown as ExtensionAPI;
    registerBashTool(api, makeMockContext({} as BinaryBridge), false);
    expect(backgroundDesc).toContain("bash_watch");
    expect(backgroundDesc).not.toContain("poll completion");
  });

  test("compression and background sentences track the resolved bash config", () => {
    // Default mock config resolves to compress+background on.
    const on = registeredDescription(true).description;
    expect(on).toContain("compressed: false");
    expect(on).toContain("background: true");
    expect(on).toContain("pty: true");
    expect(on).toContain("bash_watch");

    // Both features off: foreground commands block to completion, so do not
    // advertise promotion or any background-control tools.
    const off = registeredDescription(true, {
      bash: { compress: false, background: false },
    }).description;
    expect(off.split("\n\n")[1]).toBe(
      "Commands run in the foreground and return inline. A timeout stops the command and the processes it can track (exit 124).",
    );
    expect(off).not.toContain("compressed: false");
    expect(off).not.toContain("background: true");
    expect(off).not.toContain("pty: true");
    expect(off).not.toContain("promoted");
    expect(off).not.toContain("bash_status");
    expect(off).not.toContain("bash_kill");
    expect(off).not.toContain("bash_watch");
  });
});
