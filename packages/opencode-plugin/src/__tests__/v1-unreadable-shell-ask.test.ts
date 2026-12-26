/// <reference path="../bun-test.d.ts" />
/**
 * A shell command that AFT cannot read, on OpenCode 1. With a "deny" or "ask"
 * rule for shell commands a person has to allow it. Where a general rule would
 * allow it without a question, AFT refuses and says what it could not read.
 * v2-unreadable-shell-ask.test.ts has the tests for OpenCode 2.
 */
import { describe, expect, test } from "bun:test";
import { BashPermissionLoopError, type BridgePool } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";

import { createBashTool } from "../tools/bash.js";
import type { PluginContext } from "../types.js";
import { decidePermission, type V2PermissionRule } from "./v2-permission-host.js";

const PROJECT = process.cwd();
const COMMAND = "git status; git stash $x";
const RESOURCE = `unreadable ${COMMAND}`;
const PART = "$x";
const UNREADABLE = { kind: "bash", patterns: ["*"], always: [], unreadable: true };
const OUTSIDE = {
  kind: "external_directory",
  patterns: ["/srv/other/*"],
  always: ["/srv/other/*"],
};

const rule = (
  action: string,
  resource: string,
  effect: V2PermissionRule["effect"],
): V2PermissionRule => ({ action, resource, effect });
const ALLOW = rule("*", "*", "allow");
const NO_STASH = rule("bash", "git stash *", "deny");
const ASK_ALL = [ALLOW, rule("bash", "*", "ask")];

interface Options {
  answer?: Error;
  approved?: string[];
  asks?: Record<string, unknown>[];
  command?: string;
  matchText?: boolean;
  part?: string | null;
  runon?: string;
  sessionRules?: V2PermissionRule[];
}

/** Runs the shipped tool against a host that decides as OpenCode 1 does. `rules` is undefined when they can't be read. */
async function run(rules: V2PermissionRule[] | undefined, options: Options = {}) {
  let ran = 0;
  const part = options.part === undefined ? PART : options.part;
  const bridge = {
    send: async (command: string, params: Record<string, unknown> = {}) => {
      if (command !== "bash") return { success: true };
      if (!params.permissions_granted) {
        return {
          success: false,
          code: "permission_required",
          asks: options.asks ?? [UNREADABLE],
          ...(part === null ? {} : { unreadable_part: part }),
        };
      }
      ran++;
      return { success: true, output: "ran\n", exit_code: 0, truncated: false };
    },
  };
  const rows = (list: V2PermissionRule[]) =>
    list.map(({ action, resource, effect }) => ({
      permission: action,
      pattern: resource,
      action: effect,
    }));
  const ctx = {
    pool: { getBridge: () => bridge } as unknown as BridgePool,
    client: {
      session: {
        get: async () => ({
          data: { id: "s", directory: PROJECT, permission: rows(options.sessionRules ?? []) },
        }),
      },
      app: {
        agents: async () => ({ data: rules ? [{ name: "build", permission: rows(rules) }] : [] }),
      },
    },
    config: {
      bash: { match_unreadable_text: options.matchText ?? false },
      ...(options.runon
        ? {
            subc: { connection_file: "/run/subc-connection.json" },
            remote_exec: { enabled: true },
          }
        : {}),
    },
    storageDir: "/tmp/aft-test",
  } as unknown as PluginContext;
  const asked: Array<Record<string, unknown>> = [];
  const questions: string[][] = [];
  const ask = async (request: { permission: string; patterns: string[] }) => {
    asked.push(request);
    const { effect } = decidePermission(request, [
      ...(rules ?? []),
      ...(options.sessionRules ?? []),
      ...(options.approved ?? []).map((resource) => rule("bash", resource, "allow")),
    ]);
    if (effect === "deny") throw new (class DeniedError extends Error {})("host rules");
    if (effect === "allow") return;
    questions.push(request.patterns);
    if (options.answer) throw options.answer;
  };
  const error = await createBashTool(ctx)
    .execute(
      {
        command: options.command ?? COMMAND,
        description: "Exercise the shell permission rules",
        ...(options.runon ? { runon: options.runon } : {}),
      },
      {
        sessionID: "s",
        messageID: "m",
        callID: "call",
        agent: "build",
        directory: PROJECT,
        worktree: PROJECT,
        abort: new AbortController().signal,
        metadata: () => {},
        ask,
      } as unknown as ToolContext,
    )
    .then(
      () => undefined,
      (error: Error) => error,
    );
  return { asked, error, message: error?.message, questions, ran };
}

describe("OpenCode 1: a command that AFT can't read", () => {
  test("asks with the whole command where the rules ask, with nothing to save", async () => {
    for (const rules of [ASK_ALL, [NO_STASH, rule("bash", "git *", "allow")]]) {
      const { asked, questions, ran } = await run(rules);
      expect(asked).toHaveLength(1);
      expect(asked[0]).toMatchObject({ permission: "bash", patterns: [RESOURCE], always: [] });
      expect(questions).toHaveLength(1);
      expect(ran).toBe(1);
    }
    const hidden = await run(ASK_ALL, { command: "git $x\r\u202e# ok" });
    expect(hidden.questions).toEqual([["unreadable git $x\\u{000d}\\u{202e}# ok"]]);
  });

  test("the person's no, or a rule that denies all commands, stops it", async () => {
    const answer = new Error("The user rejected permission to use this specific tool call.");
    const refused = await run(ASK_ALL, { answer });
    expect(refused).toMatchObject({ ran: 0, questions: [[RESOURCE]] });
    expect(refused.message).toContain("The user rejected permission");
    const denied = await run([ALLOW, rule("bash", "*", "deny")]);
    expect(denied).toMatchObject({ ran: 0, questions: [] });
    expect(denied.message).toContain("host rules");
  });

  test("an answer that was saved for a shell command does not cover it", async () => {
    const { questions } = await run(ASK_ALL, { approved: ["git status *", "git *"] });
    expect(questions).toHaveLength(1);
  });

  test("refuses where another rule would allow it without a question, and names the part", async () => {
    for (const rules of [
      [ALLOW, NO_STASH],
      [rule("bash", "*", "ask"), rule("bash", "*status*", "allow")],
    ]) {
      const { asked, error, message, ran } = await run(rules);
      expect({ asked, ran }).toEqual({ asked: [], ran: 0 });
      expect(error).toBeInstanceOf(BashPermissionLoopError);
      expect(message).toBe(
        'permission_denied: The command was not run. AFT can\'t read this part of the command: `$x`. This session has permission rules for bash commands, and OpenCode 1 can\'t ask the person about this one, because another rule allows it. Write the command without that part, or ask the person to add the rule `"unreadable *": "ask"` (or `"allow"`) as the last one under `permission.bash` in the OpenCode config.',
      );
    }
    const whole = await run([ALLOW, NO_STASH], { part: null });
    expect(whole.message).toStartWith(
      "permission_denied: The command was not run. AFT can't read this command. This session has",
    );
    expect(whole.message).toContain("Write it in a simpler way, or ask the person");
  });

  test("a rule for unreadable commands gives the question, or allows them", async () => {
    const ask = await run([ALLOW, NO_STASH, rule("bash", "unreadable *", "ask")]);
    expect(ask).toMatchObject({ questions: [[RESOURCE]], ran: 1 });
    const allow = await run([ALLOW, NO_STASH, rule("bash", "unreadable *", "allow")]);
    expect(allow).toMatchObject({ error: undefined, questions: [], ran: 1 });
  });

  test("a refusal comes before a question about a folder", async () => {
    const asks = [OUTSIDE, UNREADABLE];
    expect(await run([rule("bash", "*", "allow"), NO_STASH], { asks })).toMatchObject({
      asked: [],
      ran: 0,
    });
    const asked = await run([...ASK_ALL, rule("external_directory", "*", "ask")], { asks });
    expect(asked.questions).toEqual([OUTSIDE.patterns, [RESOURCE]]);
  });

  test("without such rules nothing changes, and rules that can't be read count as such", async () => {
    const open = await run([ALLOW]);
    expect(open).toMatchObject({ questions: [], ran: 1 });
    expect(open.asked).toMatchObject([{ patterns: ["*"] }]);
    const unknown = await run(undefined);
    expect(unknown).toMatchObject({ questions: [[RESOURCE]], ran: 1 });
  });

  test("a session rule counts as well", async () => {
    const sessionRules = [rule("*", "git stash *", "ask")];
    expect((await run([ALLOW], { sessionRules })).message).toContain("AFT can't read this part");
  });

  test("a runon command follows the same rules", async () => {
    if (process.platform === "win32") return;
    const runon = "linux";
    expect((await run([ALLOW, NO_STASH], { runon })).message).toContain("AFT can't read this part");
    expect(await run(ASK_ALL, { runon })).toMatchObject({ questions: [[RESOURCE]], ran: 1 });
    expect(await run([ALLOW], { runon })).toMatchObject({ questions: [], ran: 1 });
  });

  test("bash.match_unreadable_text changes nothing here", async () => {
    const asks = [{ ...UNREADABLE, directories: ["/srv/other"] }];
    for (const rules of [ASK_ALL, [ALLOW, NO_STASH], [ALLOW]]) {
      const off = await run(rules, { asks });
      const on = await run(rules, { asks, matchText: true });
      expect({ ...on, error: undefined }).toEqual({ ...off, error: undefined });
    }
  });
});
