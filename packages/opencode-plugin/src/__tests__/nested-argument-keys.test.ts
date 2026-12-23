/// <reference path="../bun-test.d.ts" />
import { describe, expect, test } from "bun:test";
import { tool } from "@opencode-ai/plugin";
import type { AftConfig } from "../config.js";
import { buildAftToolDefinitions } from "../tool-registration.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import type { PluginContext } from "../types.js";

/**
 * The published JSON Schema does not say that objects nested in an argument are
 * closed, so a model may add a key there. These tests pin what then happens in
 * each tool that takes such objects: OpenCode 1 checks the call and passes it on
 * as sent, OpenCode 2's validator removes the key, and the tool does the rest.
 */

type Json = Record<string, unknown>;
type BridgeCall = { command: string; params: Json };

function setup() {
  const calls: BridgeCall[] = [];
  const answer = (command: string, params: Json) => {
    calls.push({ command, params });
    return Promise.resolve({ success: true, text: "ok", status: "running" });
  };
  const bridge = {
    send: (command: string, params: Json) => answer(command, params),
    toolCall: (_session: string, name: string, args: Json) => answer(name, args),
  };
  const config = { disabled_tools: [] } as unknown as AftConfig;
  const tools = buildAftToolDefinitions(
    {
      pool: { getBridge: () => bridge },
      client: {},
      config,
      storageDir: "/isolated/nested-argument-keys",
    } as unknown as PluginContext,
    config,
  );
  const call = async (name: string, args: Json) => {
    // OpenCode 1 only asks whether the call is valid; it does not use the
    // parsed copy, so the tool receives the extra key.
    expect(tool.schema.object(tools[name].args).safeParse(args).success).toBe(true);
    const context = {
      sessionID: "session",
      messageID: "message",
      agent: "agent",
      directory: process.cwd(),
      worktree: process.cwd(),
      abort: new AbortController().signal,
      metadata: () => {},
      ask: async () => {},
    };
    return tools[name].execute(args as never, context as never);
  };
  const v2Input = async (name: string, args: Json) => {
    const { input } = projectV2Tool(name, tools[name], { directory: process.cwd() });
    return input["~standard"].validate(args);
  };
  return { calls, call, v2Input };
}

describe("an unknown key inside a nested argument object", () => {
  test("edit refuses it before anything reaches the engine", async () => {
    const { calls, call, v2Input } = setup();
    const known = { oldString: "a", newString: "b" };
    const edits = [{ ...known, surprise: 1 }];
    await expect(call("edit", { filePath: "a.txt", edits })).rejects.toThrow(
      'edits[0] contains Unrecognized keys: "surprise"',
    );
    expect(calls).toEqual([]);
    expect(await v2Input("edit", { path: "a.txt", edits })).toEqual({
      value: { path: "a.txt", edits: [known] },
    });
  });

  test("aft_zoom leaves it to the engine", async () => {
    const { calls, call, v2Input } = setup();
    const known = { target: "a.txt", symbols: "x" };
    const batch = [{ ...known, surprise: 1 }];
    // The stub's reply lacks the file list the tool needs; only the request matters.
    await expect(call("aft_zoom", { batch })).rejects.toThrow("content_files");
    expect(calls).toEqual([{ command: "zoom", params: { batch } }]);
    expect(await v2Input("aft_zoom", { batch })).toEqual({ value: { batch: [known] } });
  });

  test("bash_watch drops it", async () => {
    const { calls, call, v2Input } = setup();
    const args = { taskId: "bash-1", background: true, pattern: { regex: "x", surprise: 1 } };
    await call("bash_watch", args);
    expect(calls).toEqual([
      {
        command: "bash_notify",
        params: { task_id: "bash-1", once: true, regex: "x", session_id: "session" },
      },
    ]);
    expect(await v2Input("bash_watch", args)).toEqual({
      value: { ...args, pattern: { regex: "x" } },
    });
  });

  test("bash_write leaves it to the engine", async () => {
    const { calls, call, v2Input } = setup();
    const args = { taskId: "bash-1", input: [{ key: "esc", surprise: 1 }] };
    await call("bash_write", args);
    expect(calls).toEqual([
      {
        command: "bash_write",
        params: { task_id: "bash-1", input: args.input, session_id: "session" },
      },
    ]);
    expect(await v2Input("bash_write", args)).toEqual({
      value: { taskId: "bash-1", input: [{ key: "esc" }] },
    });
  });
});
