/// <reference path="../bun-test.d.ts" />
/**
 * `bash.match_unreadable_text` on OpenCode 2: the host compares its rules with
 * the text of a command that AFT cannot read. v2-unreadable-shell-ask.test.ts
 * has the tests of the default.
 */
import { describe, expect, test } from "bun:test";
import { resolve } from "node:path";
import { type BridgePool, hostWildcardMatches } from "@cortexkit/aft-bridge";
import { Cause, Effect, type Exit } from "effect";

import { requestPermission, type V2PermissionHostContext } from "../permissions/v2.js";
import { executeV2Bash } from "../tools/bash/executor.js";
import { createBashTool } from "../tools/bash.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import type { PluginContext } from "../types.js";
import { registerV2ToolHooks } from "../v2-tool-hooks.js";
import { permissionHost, type V2PermissionRule } from "./v2-permission-host.js";

const PROJECT_CWD = resolve(import.meta.dir, "../../../..");
const UNREADABLE = "git log -1 --format=%H $(git rev-parse HEAD)";
const TAG = "git tag probe-sub$(echo 1)";
const READABLE = "git stash list";
const ALLOW_ALL: V2PermissionRule = { action: "*", resource: "*", effect: "allow" };
const ALLOW_ALL_BUT_TAG: V2PermissionRule[] = [
  ALLOW_ALL,
  { action: "shell", resource: "git tag *", effect: "deny" },
];

type EvaluateEvent = { effect: string } & Record<string, unknown>;

/** The plugin's OpenCode 2 hooks, registered against a host that records them. */
async function registeredEvaluateHooks() {
  const hooks: Array<(event: EvaluateEvent) => Effect.Effect<void>> = [];
  const host = {
    permission: {
      hook: (name: string, callback: (event: EvaluateEvent) => Effect.Effect<void>) =>
        Effect.sync(() => {
          if (name === "evaluate") hooks.push(callback);
        }),
    },
  };
  await Effect.runPromise(registerV2ToolHooks(host, {}, new Set(["bash"])));
  return (event: EvaluateEvent) => {
    for (const hook of hooks) Effect.runSync(hook(event));
    return event.effect;
  };
}

/** A bridge standing in for the engine: asks `ask` until granted, then runs. */
function fakeEngine(ask: Record<string, unknown>, config: PluginContext["config"]) {
  let ran = 0;
  const bridge = {
    send: async (command: string, params: Record<string, unknown> = {}) => {
      if (command !== "bash") return { success: true };
      if (!("permissions_granted" in params)) {
        return { success: false, code: "permission_required", asks: [ask] };
      }
      ran++;
      return { success: true, output: "ran\n", exit_code: 0, truncated: false };
    },
  };
  const ctx: PluginContext = {
    pool: { getBridge: () => bridge } as unknown as BridgePool,
    client: {
      lsp: { status: async () => ({ data: [] }) },
      find: { symbols: async () => ({ data: [] }) },
    } as never,
    config,
    storageDir: "/tmp/aft-test",
  };
  return { ctx, ran: () => ran };
}

async function runShell(
  command: string,
  ask: Record<string, unknown>,
  rules: V2PermissionRule[],
  options: {
    sessionRules?: V2PermissionRule[];
    runon?: string;
    /** The setting. This file turns it on. */
    matchText?: boolean;
  } = {},
) {
  const evaluate = await registeredEvaluateHooks();
  const { host, calls, prompts } = permissionHost({
    agentRules: rules,
    sessionRules: options.sessionRules,
    evaluate: (input, effect) => evaluate({ ...input, effect }) as V2PermissionRule["effect"],
  });
  const location = { directory: PROJECT_CWD };
  const withPolicy = {
    ...host,
    app: { version: "2.4.4" },
    session: {
      get: ({ sessionID }: { sessionID: string }) =>
        Effect.succeed({
          id: sessionID,
          agent: "build",
          location,
          permissions: options.sessionRules,
        }),
    },
    agent: {
      get: ({ agentID }: { agentID: string }) =>
        Effect.succeed({ data: { id: agentID, permissions: rules }, location }),
    },
  } as unknown as V2PermissionHostContext;
  const { ctx, ran } = fakeEngine(ask, {
    ...((options.matchText ?? true) ? { bash: { match_unreadable_text: true } } : {}),
    ...(options.runon
      ? { subc: { connection_file: "/run/subc-connection.json" }, remote_exec: { enabled: true } }
      : {}),
  } as PluginContext["config"]);
  const projected = projectV2Tool("bash", createBashTool(ctx), location, {
    executeBash: executeV2Bash,
    requestPermission: (request, context, signal) =>
      requestPermission(withPolicy, request, context, signal),
  });
  const exit = await Effect.runPromiseExit(
    projected.execute(
      { command, runon: options.runon, description: "Exercise the shell permission rules" },
      {
        sessionID: "match-unreadable-text",
        messageID: "message",
        id: "call",
        progress: () => Effect.void,
      },
    ),
  );
  return { exit, calls, prompts, ran: ran() };
}

describe("OpenCode 2 with bash.match_unreadable_text", () => {
  const unreadable = {
    kind: "bash",
    patterns: ["*"],
    always: [],
    unreadable: true,
    directories: [],
  };

  test.each([
    "cd sub && git tag probe $(echo 1)",
    "timeout 30 git tag probe $(echo 1)",
    "git -C . tag probe $(echo 1)",
    "g'i't tag probe $(echo 1)",
    "/usr/bin/git tag probe $(echo 1)",
    "git >/dev/null tag probe $(echo 1)",
    "git >/dev/null -C . tag probe $(echo 1)",
    "/usr/bin/git 2>/dev/null -C . tag probe $(echo 1)",
    "git \\\ntag probe $(echo 1)",
    "echo x | xargs git tag probe$(echo 1)",
    "git --no-advice tag probe $(echo 1)",
    "git --config-env=x=Y tag probe $(echo 1)",
    "git --super-prefix p/ --no-pager tag probe $(echo 1)",
    "cd sub && $(git tag) $(echo 1)",
    "timeout 30 $(git tag)",
    "git\\\ntag probe $(echo 1)",
    "git -c 'user.name=x y' tag probe $(echo 1)",
    "git -C 'my dir' tag probe $(echo 1)",
    'git --git-dir="a b" tag probe $(echo 1)',
    'git -c "a=b c" -C "d e" tag probe $(echo 1)',
    "timeout 30 /usr/bin/git tag probe $(echo 1)",
    "env A=1 /usr/bin/git tag probe $(echo 1)",
    "sudo -u x /usr/bin/git tag probe $(echo 1)",
    "cd sub && /usr/bin/git tag probe $(echo 1)",
    "nice -n 5 ./bin/git tag probe $(echo 1)",
    "command /usr/bin/git tag probe $(echo 1)",
    "( /usr/bin/git tag probe $(echo 1) )",
    "/usr/bin/git -C . tag probe $(echo 1)",
    "for d in a; do /usr/bin/git tag x $(echo 1); done",
  ])("refuses a denied command before it runs: %s", async (command: string) => {
    const { exit, calls, prompts, ran } = await runShell(command, unreadable, ALLOW_ALL_BUT_TAG);
    expect(ran).toBe(0);
    expect(exit._tag).toBe("Failure");
    expect(prompts).toHaveLength(0);
    expect(calls[0]?.resources.some((resource) => hostWildcardMatches(resource, "git tag *"))).toBe(
      true,
    );
  });

  test.each([
    ["cd ~/.config/opencode && git status $(echo 1)", false],
    ["foo /srv/opencode/x $(echo 1)", false],
    ["/opt/x/bin/opencode run x $(echo 1)", true],
    ["timeout 3600 env RUN=1 /x/bin/opencode serve $(echo 1)", true],
    ["BIN=/tmp/bin/opencode RUN=1 bun test $(echo 1)", false],
    ["X=1 /usr/bin/opencode run $(echo 1)", true],
    ['"$(< f)" ; /x/bin/opencode run', true],
    ["for d in ~/a ~/.config/opencode ~/w; do ls $d; done $(echo 1)", false],
    ["for d in a; do /x/bin/opencode run $(echo 1); done", true],
  ])("a path matches a rule for its name only as a program: %s", async (command, deny) => {
    const { calls, exit, prompts, ran } = await runShell(command, unreadable, [
      ALLOW_ALL,
      { action: "shell", resource: "opencode *", effect: "deny" },
    ]);
    expect(calls[0]?.resources).toContain(command);
    expect(prompts).toHaveLength(0);
    expect(exit._tag).toBe(deny ? "Failure" : "Success");
    expect(ran).toBe(deny ? 0 : 1);
  });

  test("refuses the exact program of a here-document", async () => {
    const { exit, prompts, ran } = await runShell("foo <<'EOF'\ngit status\nEOF", unreadable, [
      ALLOW_ALL,
      { action: "shell", resource: "foo", effect: "deny" },
    ]);
    expect(ran).toBe(0);
    expect(exit._tag).toBe("Failure");
    expect(prompts).toHaveLength(0);
  });

  test("asks about a command that gives too much text to compare", async () => {
    const paths = Array.from({ length: 4_000 }, (_, index) => `src/file-${index}.ts`).join(" ");
    const { calls, prompts } = await runShell(`$x; wc -l ${paths}`, unreadable, ALLOW_ALL_BUT_TAG);
    expect(calls[0]?.resources).toEqual(["*"]);
    expect(prompts).toHaveLength(1);
  });

  test("refuses a later line when the rule does not match the full command", async () => {
    const command = `${UNREADABLE}\r\n\r\n${TAG}\r\n`;
    expect(hostWildcardMatches(command, "git tag *")).toBe(false);
    const { exit, calls, prompts, ran } = await runShell(command, unreadable, ALLOW_ALL_BUT_TAG);
    expect(exit._tag).toBe("Failure");
    expect(ran).toBe(0);
    expect(prompts).toHaveLength(0);
    expect(calls[0]?.resources).toEqual(expect.arrayContaining([UNREADABLE, TAG]));
  });

  test.each([
    UNREADABLE,
    "git log --oneline $base..HEAD",
    'git status --short "$p"',
    "git -c 'a=b c' status $(echo 1)",
  ])("runs a command that no restriction matches: %s", async (command: string) => {
    const { exit, calls, prompts, ran } = await runShell(command, unreadable, ALLOW_ALL_BUT_TAG);
    expect(calls).toMatchObject([{ action: "shell", save: [] }]);
    expect(calls[0]?.resources).toContain(command);
    expect(prompts).toHaveLength(0);
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test("an ask rule for a hidden command gives a prompt", async () => {
    const { exit, prompts, ran } = await runShell(
      'echo $(/usr/bin/curl "$p")',
      unreadable,
      ALLOW_ALL_BUT_TAG,
      { sessionRules: [{ action: "shell", resource: "curl *", effect: "ask" }] },
    );
    expect(prompts).toHaveLength(1);
    expect(prompts[0]?.resources).toContain("curl $p)");
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test("a prompt offers no grant to save", async () => {
    const { exit, prompts, ran } = await runShell(
      UNREADABLE,
      { ...unreadable, always: ["git log *"] },
      [ALLOW_ALL, { action: "shell", resource: UNREADABLE, effect: "ask" }],
    );
    expect(prompts).toMatchObject([{ save: [] }]);
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test.each([
    ["git log *", UNREADABLE],
    ["git *", 'git status --short "$p"'],
    ["git *", "git $x"],
    ["ls *", "ls $(git tag probe)"],
    ["rm *", "rm -rf $x"],
    ["cat *", 'cat "$f"'],
    ["git status *", "git status $x"],
    ["grep *", "grep -n x $f"],
    ["ls *", "ls a # $x"],
    ["python3 *", "python3 - <<'E'\nx\nE"],
    ["*true", "GIT_FUTURE_OPTION=fixture true"],
  ])("an agent with only `%s` allowed still gets a prompt: %s", async (resource, command) => {
    const allow: V2PermissionRule = { action: "shell", resource, effect: "allow" };
    for (const rules of [
      [allow],
      [{ action: "shell", resource: "*", effect: "ask" } as const, allow],
    ]) {
      const { prompts } = await runShell(command, unreadable, rules);
      expect(prompts).toMatchObject([{ save: [] }]);
    }
  });

  test("an agent with all commands allowed gets no prompt, and its deny rules still apply", async () => {
    const rules: V2PermissionRule[] = [
      { action: "shell", resource: "*", effect: "allow" },
      { action: "shell", resource: "git stash *", effect: "deny" },
    ];
    const allowed = await runShell('ls "$x"', unreadable, rules);
    expect(allowed.calls[0]?.resources).toContain("*");
    expect(allowed.prompts).toHaveLength(0);
    expect(allowed.ran).toBe(1);
    const denied = await runShell("git stash $x", unreadable, rules);
    expect(denied.prompts).toHaveLength(0);
    expect(denied.exit._tag).toBe("Failure");
    expect(denied.ran).toBe(0);
  });

  test("the refusal names the text and the rule", async () => {
    const command = "cd sub && git tag probe $(echo 1)";
    const { exit } = await runShell(command, unreadable, ALLOW_ALL_BUT_TAG);
    const message = String(Cause.squash((exit as Exit.Failure<unknown, unknown>).cause));
    expect(message).toContain("the host denied `git tag probe $(echo 1)` (deny rule `git tag *`)");
    expect(message).not.toContain("`*`");
  });

  // docs/config.md tells the user about these limits of a text comparison.
  test.each([
    "EDITOR='git stash' git commit $x",
    "strace /usr/bin/git stash $x",
    "git rebase --exec='git stash' $x",
    "echo stash | xargs git $x",
    "x=stash; git $x",
    'bash "$script"',
  ])("does not find a command from a variable, a file or an unknown launcher: %s", async (command: string) => {
    const rules: V2PermissionRule[] = [
      ALLOW_ALL,
      { action: "shell", resource: "git stash *", effect: "deny" },
    ];
    const on = await runShell(command, unreadable, rules);
    expect(on.prompts).toHaveLength(0);
    expect(on.ran).toBe(1);
    const off = await runShell(command, unreadable, rules, { matchText: false });
    expect(off.prompts).toMatchObject([{ resources: ["*"] }]);
  });

  test("keeps the marker that lets a managed policy of the host ask", async () => {
    const input = { command: UNREADABLE };
    for (const rules of [ALLOW_ALL_BUT_TAG, [ALLOW_ALL]]) {
      const { calls } = await runShell(UNREADABLE, unreadable, rules);
      expect(calls[0]?.metadata).toEqual({ reason: "", input });
    }
    const reason = "this part cannot be read";
    const { calls } = await runShell(UNREADABLE, { ...unreadable, reason }, ALLOW_ALL_BUT_TAG);
    expect(calls[0]?.metadata).toEqual({ reason, input });
  });

  describe("the known folders outside the project", () => {
    const outside = { ...unreadable, directories: ["/srv/other", "/etc/hosts"] };
    const command = "X=1 rm -rf /srv/other";
    const denyFolder: V2PermissionRule[] = [
      ...ALLOW_ALL_BUT_TAG,
      { action: "external_directory", resource: "*", effect: "deny" },
    ];

    test("have their own request before the shell request", async () => {
      const { exit, calls, ran } = await runShell(command, outside, [ALLOW_ALL]);
      expect(calls.map(({ action }) => action)).toEqual(["external_directory", "shell"]);
      expect(calls[0]?.resources).toEqual(outside.directories);
      expect(calls[1]?.save).toEqual([]);
      expect(ran).toBe(1);
      expect(exit._tag).toBe("Success");
    });

    test.each([
      ["/srv/other", ["/srv/other"]],
      ["nothing", undefined],
    ])("offer to save only what the module names: %s", async (_label, savable) => {
      const process = { ...outside, savable_directories: savable };
      const { calls } = await runShell(command, process, [ALLOW_ALL]);
      expect(calls[0]?.save).toEqual(savable ?? []);
    });

    test("a refused folder stops the command", async () => {
      const { exit, calls, prompts, ran } = await runShell(command, outside, denyFolder);
      expect(calls).toMatchObject([{ action: "external_directory" }]);
      expect(prompts).toHaveLength(0);
      expect(ran).toBe(0);
      expect(exit._tag).toBe("Failure");
    });

    test("have no request without the setting, for `runon` or above the size limit", async () => {
      const off = await runShell(command, outside, [ALLOW_ALL], { matchText: false });
      expect(off.calls).toMatchObject([{ action: "shell", resources: ["*"] }]);
      const long = `${command}; foo ${"a/file ".repeat(5000)}`;
      const large = await runShell(long, outside, [ALLOW_ALL]);
      expect(large.calls).toMatchObject([{ action: "shell", resources: ["*"] }]);
      if (process.platform === "win32") return;
      const remote = await runShell(command, outside, [ALLOW_ALL], { runon: "linux" });
      expect(remote.calls).toMatchObject([{ action: "shell", resources: ["*"] }]);
    });
  });

  test("a rule that denies all commands still refuses", async () => {
    const { exit, prompts, ran } = await runShell(UNREADABLE, unreadable, [
      ...ALLOW_ALL_BUT_TAG,
      { action: "shell", resource: "*", effect: "deny" },
    ]);
    expect(prompts).toHaveLength(0);
    expect(ran).toBe(0);
    expect(exit._tag).toBe("Failure");
  });

  test("a runon command asks only when a rule restricts the shell", async () => {
    const options = { runon: "linux" };
    const restricted = await runShell(UNREADABLE, unreadable, ALLOW_ALL_BUT_TAG, options);
    expect(restricted.prompts).toMatchObject([{ action: "shell", resources: ["*"], save: [] }]);
    expect(restricted.prompts[0]?.metadata).toEqual({ input: { command: UNREADABLE } });
    expect(restricted.ran).toBe(1);
    const open = await runShell(UNREADABLE, unreadable, [ALLOW_ALL], options);
    expect(open.prompts).toHaveLength(0);
    // The marker lets a managed policy of the host ask.
    expect(open.calls[0]?.metadata).toEqual({ input: { command: UNREADABLE }, reason: "" });
    expect(open.ran).toBe(1);
  });

  test("a readable command keeps the request of the scanner", async () => {
    const always = ["git stash list *"];
    const { calls, prompts } = await runShell(
      READABLE,
      { kind: "bash", patterns: [READABLE], always },
      [ALLOW_ALL],
    );
    expect(calls).toMatchObject([{ resources: [READABLE], save: always }]);
    expect(prompts).toHaveLength(0);
  });

  test("a line that the module did not read as Bash keeps the request of the scanner", async () => {
    const { directories: _, ...notBash } = unreadable;
    const on = await runShell(UNREADABLE, notBash, ALLOW_ALL_BUT_TAG);
    const off = await runShell(UNREADABLE, notBash, ALLOW_ALL_BUT_TAG, { matchText: false });
    expect(on.calls).toMatchObject([{ action: "shell", resources: ["*"] }]);
    expect(on.prompts).toHaveLength(1);
    expect(JSON.stringify(on.calls)).toBe(JSON.stringify(off.calls));
  });

  test.each([
    "bash <<'E'\nrm -rf /srv/other\nE",
    "eval 'rm -rf /srv/other'",
    "it's; echo \"$x",
    "git\\\r\ntag probe $(echo 1)",
  ])("a line with a part that AFT did not read keeps the request of the scanner: %s", async (command) => {
    const outside = { ...unreadable, directories: ["/srv/known"] };
    const on = await runShell(command, outside, ALLOW_ALL_BUT_TAG);
    const off = await runShell(command, outside, ALLOW_ALL_BUT_TAG, { matchText: false });
    expect(on.calls).toMatchObject([{ action: "shell", resources: ["*"] }]);
    expect(on.prompts).toHaveLength(1);
    expect(JSON.stringify(on.calls)).toBe(JSON.stringify(off.calls));
  });

  test("the setting off sends the request of the scanner", async () => {
    const always = ["git log *"];
    const { calls, prompts } = await runShell(
      UNREADABLE,
      { ...unreadable, always },
      ALLOW_ALL_BUT_TAG,
      { matchText: false },
    );
    expect(calls).toMatchObject([{ action: "shell", resources: ["*"], save: always }]);
    expect(calls[0]?.metadata).toEqual({ input: { command: UNREADABLE } });
    expect(prompts).toHaveLength(1);
  });
});
