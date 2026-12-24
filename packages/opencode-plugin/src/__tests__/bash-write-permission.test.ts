/// <reference path="../bun-test.d.ts" />
/**
 * Text for a running terminal needs a question when the host has "deny" or
 * "ask" rules for shell commands. The tests run the shipped `bash_write`
 * definition: on OpenCode 2 through `projectV2Tool`, the plugin's real
 * `requestPermission` and its registered `permission.evaluate` hook.
 */
import { describe, expect, test } from "bun:test";
import type { BridgePool } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";
import { Effect } from "effect";

import {
  TERMINAL_TEXT_NEEDS_STRING,
  TERMINAL_TEXT_NOT_ASKABLE,
  terminalText,
} from "../permissions/terminal-text.js";
import { requestPermission, type V2PermissionHostContext } from "../permissions/v2.js";
import { createBashWriteTool } from "../tools/bash_write.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import type { PluginContext } from "../types.js";
import { registerV2ToolHooks } from "../v2-tool-hooks.js";
import { decidePermission, permissionHost, type V2PermissionRule } from "./v2-permission-host.js";

const PROJECT = process.cwd();
const TASK = "bash-abc123";
const TEXT = "git tag written-tag\n";
const RESOURCE = `bash_write ${TASK} ${TEXT}`;
const ALWAYS = `bash_write ${TASK} *`;

type Effect3 = V2PermissionRule["effect"];
const rule = (action: string, resource: string, effect: Effect3): V2PermissionRule => ({
  action,
  resource,
  effect,
});

function plugin(client: unknown = {}) {
  const written: unknown[] = [];
  const bridge = {
    send: async (_command: string, params: Record<string, unknown>) => {
      written.push(params.input);
      return { success: true, bytes_written: 1 };
    },
  };
  const ctx = {
    pool: { getBridge: () => bridge } as unknown as BridgePool,
    client,
    config: {},
    storageDir: "/tmp/aft-test",
  } as unknown as PluginContext;
  return { ctx, written };
}

test("only named keys and control characters are not text", () => {
  for (const input of [
    [{ key: "ctrl-c" }],
    [{ key: "ESC" }, { key: "up" }, { key: "f5" }, { key: "enter" }],
    "\n",
    "\u0003",
    ["", { key: "tab" }],
    [],
  ]) {
    expect(terminalText(input)).toBeUndefined();
  }
  expect(terminalText("ls\n")).toBe("ls\n");
  // An arrow key as raw bytes has printable characters, so it counts as text.
  expect(terminalText("\u001b[A")).toBe("\\u{001b}[A");
  expect(terminalText([":wq", { key: "enter" }])).toBe(":wq<enter>");
  // Nothing in the text can hide a part of it.
  expect(terminalText("rm x\r\u202els")).toBe("rm x\\u{000d}\\u{202e}ls");
});

describe("OpenCode 1", () => {
  async function write(
    rules: V2PermissionRule[] | undefined,
    input: unknown,
    options: { approved?: string[]; answer?: Error; taskId?: string } = {},
  ) {
    const rows = rules?.map(({ action, resource, effect }) => ({
      permission: action,
      pattern: resource,
      action: effect,
    }));
    const { ctx, written } = plugin({
      session: { get: async () => ({ data: { id: "s", directory: PROJECT, agent: "build" } }) },
      app: { agents: async () => ({ data: rows ? [{ name: "build", permission: rows }] : [] }) },
    });
    const asked: Array<Record<string, unknown>> = [];
    const questions: unknown[] = [];
    const ask = async (request: { permission: string; patterns: string[] }) => {
      asked.push(request);
      const { effect } = decidePermission(request, [
        ...(rules ?? []),
        ...(options.approved ?? []).map((resource) => rule("bash", resource, "allow")),
      ]);
      if (effect === "deny") throw new (class DeniedError extends Error {})("host rules");
      if (effect === "allow") return;
      questions.push(request.patterns);
      if (options.answer) throw options.answer;
    };
    const error = await createBashWriteTool(ctx)
      .execute({ taskId: options.taskId ?? TASK, input: input as never }, {
        sessionID: "s",
        messageID: "m",
        agent: "build",
        directory: PROJECT,
        worktree: PROJECT,
        abort: new AbortController().signal,
        metadata: () => {},
        ask,
      } as unknown as ToolContext)
      .then(
        () => undefined,
        (error: Error) => error.message,
      );
    return { asked, questions, written, error };
  }

  const ALLOW = rule("*", "*", "allow");
  const ASK = [ALLOW, rule("bash", "*", "ask")];

  test("asks with the whole text, and offers this terminal for always", async () => {
    const { asked, questions, written } = await write(ASK, TEXT);
    expect(asked).toEqual([
      expect.objectContaining({ permission: "bash", patterns: [RESOURCE], always: [ALWAYS] }),
    ]);
    expect(questions).toHaveLength(1);
    expect(written).toEqual([TEXT]);
  });

  test("an answer for a shell command does not cover the text, one for the terminal does", async () => {
    expect((await write(ASK, TEXT, { approved: ["git tag *", "echo *"] })).questions).toHaveLength(
      1,
    );
    expect((await write(ASK, TEXT, { approved: [ALWAYS] })).questions).toHaveLength(0);
    expect(
      (await write(ASK, TEXT, { approved: [ALWAYS], taskId: "bash-other" })).questions,
    ).toHaveLength(1);
    expect(
      decidePermission({ permission: "bash", patterns: ["git tag x"] }, [
        ...ASK,
        rule("bash", ALWAYS, "allow"),
      ]),
    ).toEqual({ effect: "ask" });
  });

  test("a denial sends nothing", async () => {
    const refused = await write(ASK, TEXT, {
      answer: new Error("The user rejected permission to use this specific tool call."),
    });
    expect(refused.error).toBe("The user rejected permission to use this specific tool call.");
    expect(refused.written).toEqual([]);
    const denied = await write(
      [ALLOW, rule("bash", "*", "ask"), rule("bash", "bash_write *", "deny")],
      TEXT,
    );
    expect(denied.error).toBe(
      "permission_denied: bash is denied by this session's permission rules (not a user choice)",
    );
    expect(denied.written).toEqual([]);
  });

  test("refuses where a general rule would allow the text without a question", async () => {
    const rules = [ALLOW, rule("bash", "git tag *", "deny")];
    const refused = await write(rules, TEXT);
    expect(refused).toMatchObject({ asked: [], written: [], error: TERMINAL_TEXT_NOT_ASKABLE });
    const asked = await write([...rules, rule("bash", "bash_write *", "ask")], TEXT);
    expect(asked.questions).toHaveLength(1);
    expect(asked.written).toEqual([TEXT]);
    const allowed = await write([...rules, rule("bash", "bash_write *", "allow")], TEXT);
    expect(allowed.questions).toHaveLength(0);
    expect(allowed.written).toEqual([TEXT]);
  });

  test("a list with text is refused, because the question can't show it", async () => {
    const { asked, written, error } = await write(ASK, ["ls", { key: "enter" }]);
    expect({ asked, written, error }).toEqual({
      asked: [],
      written: [],
      error: TERMINAL_TEXT_NEEDS_STRING,
    });
  });

  test("keys need no question, and without such rules nothing changes", async () => {
    const keys = [{ key: "ctrl-c" }];
    expect(await write(ASK, keys)).toMatchObject({ asked: [], written: [keys] });
    const list = ["ls", { key: "enter" }];
    expect(await write([ALLOW], list)).toMatchObject({ asked: [], written: [list] });
  });

  test("asks when the rules can't be read", async () => {
    const { questions, written } = await write(undefined, TEXT);
    expect(questions).toHaveLength(1);
    expect(written).toEqual([TEXT]);
  });
});

describe("OpenCode 2", () => {
  type EvaluateEvent = { effect: string } & Record<string, unknown>;

  async function write(
    rules: V2PermissionRule[],
    input: unknown,
    options: { rejection?: Error; unknownRules?: boolean; version?: string } = {},
  ) {
    const hooks: Array<(event: EvaluateEvent) => Effect.Effect<void>> = [];
    await Effect.runPromise(
      registerV2ToolHooks(
        {
          permission: {
            hook: (_name: string, hook: (event: EvaluateEvent) => Effect.Effect<void>) =>
              Effect.sync(() => hooks.push(hook)),
          },
        },
        {},
        new Set(["bash_write"]),
      ),
    );
    const { host, calls, prompts } = permissionHost({
      agentRules: rules,
      rejection: options.rejection,
      evaluate: (input, effect) => {
        const event: EvaluateEvent = { ...input, effect };
        for (const hook of hooks) Effect.runSync(hook(event));
        return event.effect as Effect3;
      },
    });
    const { ctx, written } = plugin();
    const withRules = {
      ...host,
      app: { version: options.version ?? "2.3.0" },
      session: {
        get: ({ sessionID }: { sessionID: string }) =>
          options.unknownRules
            ? Effect.fail("could not read session")
            : Effect.succeed({ id: sessionID, agent: "build", location: { directory: PROJECT } }),
      },
      agent: {
        get: ({ agentID }: { agentID: string }) =>
          Effect.succeed({
            data: { id: agentID, permissions: rules },
            location: { directory: PROJECT },
          }),
      },
    } as unknown as V2PermissionHostContext;
    const projected = projectV2Tool(
      "bash_write",
      createBashWriteTool(ctx),
      { directory: PROJECT },
      {
        requestPermission: (request, context, signal) =>
          requestPermission(withRules, request, context, signal),
      },
    );
    const exit = await Effect.runPromiseExit(
      projected.execute(
        { taskId: TASK, input },
        { sessionID: "s", messageID: "m", id: "call", progress: () => Effect.void },
      ),
    );
    return { exit, calls, prompts, written };
  }

  const ALLOW = rule("*", "*", "allow");
  const DENY_TAG = [ALLOW, rule("shell", "git tag *", "deny")];

  test("asks although a general rule allows the text, with nothing to save", async () => {
    const { prompts, written } = await write(DENY_TAG, TEXT);
    expect(prompts).toEqual([
      expect.objectContaining({ action: "shell", resources: [RESOURCE], save: [] }),
    ]);
    expect(written).toEqual([TEXT]);
  });

  test("offers this terminal for always when the rules ask", async () => {
    const rules = [ALLOW, rule("shell", "*", "ask")];
    const { prompts, written } = await write(rules, ["ls", { key: "enter" }]);
    expect(prompts).toEqual([
      expect.objectContaining({
        action: "shell",
        resources: [`bash_write ${TASK} ls<enter>`],
        save: [ALWAYS],
      }),
    ]);
    expect(written).toHaveLength(1);
    // The saved answer comes after the configured rules.
    const saved = await write([...rules, rule("shell", ALWAYS, "allow")], TEXT);
    expect(saved.prompts).toHaveLength(0);
    expect(saved.written).toEqual([TEXT]);
  });

  test("a rejection or a deny rule sends nothing", async () => {
    const rejected = await write(DENY_TAG, TEXT, { rejection: new Error("declined") });
    expect(rejected.exit._tag).toBe("Failure");
    expect(rejected.prompts).toHaveLength(1);
    expect(rejected.written).toEqual([]);
    const denied = await write([ALLOW, rule("shell", "*", "deny")], TEXT);
    expect(denied.exit._tag).toBe("Failure");
    expect(denied.calls).toHaveLength(1);
    expect(denied).toMatchObject({ prompts: [], written: [] });
  });

  test("keys need no question, and without such rules nothing changes", async () => {
    const keys = [{ key: "ctrl-d" }];
    expect(await write(DENY_TAG, keys)).toMatchObject({ calls: [], written: [keys] });
    expect(await write([ALLOW], TEXT)).toMatchObject({ calls: [], written: [TEXT] });
  });

  test("a host that checks managed policy gets the text without a forced question", async () => {
    const { calls, prompts, written } = await write([ALLOW], TEXT, { version: "2.4.4" });
    expect(calls).toEqual([
      expect.objectContaining({ resources: [RESOURCE], save: [], metadata: { reason: "" } }),
    ]);
    expect(prompts).toHaveLength(0);
    expect(written).toEqual([TEXT]);
  });

  test("asks when the rules can't be read", async () => {
    const { prompts, written } = await write([ALLOW], TEXT, { unknownRules: true });
    expect(prompts).toHaveLength(1);
    expect(written).toEqual([TEXT]);
  });
});
