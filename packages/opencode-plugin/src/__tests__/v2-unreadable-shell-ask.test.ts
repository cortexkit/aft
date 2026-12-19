/// <reference path="../bun-test.d.ts" />
/**
 * Unreadable commands keep asking when ordinary shell rules need them or
 * the host cannot prove the allow-only case.
 *
 * The scanner fails closed with one ask for `*` marked `unreadable`. Under
 * `"*": allow` that `*` would match and the command would run unasked, while
 * a deny rule such as `git stash *` can never match it. These tests run the
 * shipped bash definition through the OpenCode 2 projection and the plugin's
 * real `requestPermission`, with a host model that runs the plugin's
 * registered `permission.evaluate` hook the way OpenCode does: after the
 * configured deny check, before deciding whether to prompt.
 */
import { describe, expect, test } from "bun:test";
import { resolve } from "node:path";
import type { BridgePool } from "@cortexkit/aft-bridge";
import { Effect } from "effect";

import { hasBashRestrictions } from "../permissions/bash-policy.js";
import { requestPermission, type V2PermissionHostContext } from "../permissions/v2.js";
import { executeV2Bash } from "../tools/bash/executor.js";
import { createBashTool } from "../tools/bash.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import type { PluginContext } from "../types.js";
import { registerV2ToolHooks } from "../v2-tool-hooks.js";
import { permissionHost, type V2PermissionRule } from "./v2-permission-host.js";

const PROJECT_CWD = resolve(import.meta.dir, "../../../..");
/** A heredoc that ends before `git stash show`, made unreadable to the scanner by a carriage return. */
const UNREADABLE = "cat <<'END'\nENDING\r\nEND\ngit stash show; echo after";
const READABLE = "git stash list";
const ALLOW_ALL_BUT_STASH: V2PermissionRule[] = [
  { action: "*", resource: "*", effect: "allow" },
  { action: "shell", resource: "git stash *", effect: "deny" },
];

for (const [version, native, legacy] of [
  [1, "bash", "shell"],
  [2, "shell", "bash"],
] as const) {
  describe(`OpenCode ${version} effective shell restrictions`, () => {
    const row = (action: string, effect: V2PermissionRule["effect"], resource = "*") =>
      version === 1
        ? { permission: action, action: effect, pattern: resource }
        : { action, effect, resource };
    const denyAll = row("*", "deny");
    const allowNative = row(native, "allow");

    test.each([
      ["a later native allow-all clears the default deny", [denyAll, allowNative], false],
      ["a later default deny restricts the native action", [allowNative, denyAll], true],
      [
        "a later git-only allow leaves the default deny",
        [denyAll, row(native, "allow", "git *")],
        true,
      ],
      ["a command-specific deny restricts the shell", [row(native, "deny", "rm *")], true],
      [
        "an allow for the legacy name cannot clear the default deny",
        [denyAll, row(legacy, "allow")],
        true,
      ],
      [
        "an allow for the native name cannot clear a legacy deny",
        [row(legacy, "deny"), allowNative],
        true,
      ],
      [
        "a later allow for the same legacy name clears its deny",
        [row(legacy, "deny"), row(legacy, "allow")],
        false,
      ],
      [
        "host wildcard action and resource patterns can clear a deny",
        [denyAll, row(`${native[0]}*`, "allow", "* *")],
        false,
      ],
      [
        "the host's optional space suffix alone is not an allow-all",
        [denyAll, row(native, "allow", " *")],
        true,
      ],
      ["an unrecognized row keeps the result unknown", [{}, denyAll, allowNative], undefined],
      ["an unrecognized row stays unknown after finding a restriction", [{}, denyAll], undefined],
    ] as const)("%s", (_label: string, rows: unknown, expected: boolean | undefined) => {
      expect(hasBashRestrictions(rows, version)).toBe(expected);
    });
  });
}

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
function fakeEngine(ask: Record<string, unknown>) {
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
    config: {} as PluginContext["config"],
    storageDir: "/tmp/aft-test",
  };
  return { ctx, ran: () => ran };
}

async function runShell(
  command: string,
  ask: Record<string, unknown>,
  rules: V2PermissionRule[],
  options: {
    version?: string;
    sessionRules?: V2PermissionRule[];
    lookupFailure?: "agent" | "session";
    partialAgent?: boolean;
    wrongLocation?: boolean;
  } = {},
) {
  const evaluate = await registeredEvaluateHooks();
  const { host, calls, prompts } = permissionHost({
    agentRules: rules,
    sessionRules: options.sessionRules,
    evaluate: (input, effect) => evaluate({ ...input, effect }) as V2PermissionRule["effect"],
  });
  const withPolicy = {
    ...host,
    app: { version: options.version },
    session: {
      get: ({ sessionID }: { sessionID: string }) =>
        options.lookupFailure === "session"
          ? Effect.fail("could not read session")
          : Effect.succeed({
              id: sessionID,
              agent: "build",
              location: { directory: PROJECT_CWD },
              permissions: options.sessionRules,
            }),
    },
    agent: {
      get: ({ agentID }: { agentID: string }) =>
        options.lookupFailure === "agent"
          ? Effect.fail("could not read agent")
          : Effect.succeed({
              data: { id: agentID, permissions: options.partialAgent ? undefined : rules },
              location: {
                directory: options.wrongLocation ? `${PROJECT_CWD}/elsewhere` : PROJECT_CWD,
              },
            }),
    },
  } as unknown as V2PermissionHostContext;
  const { ctx, ran } = fakeEngine(ask);
  const projected = projectV2Tool(
    "bash",
    createBashTool(ctx),
    { directory: PROJECT_CWD },
    {
      executeBash: executeV2Bash,
      requestPermission: (request, context, signal) =>
        requestPermission(withPolicy, request, context, signal),
    },
  );
  const exit = await Effect.runPromiseExit(
    projected.execute(
      { command, description: "Exercise the shell permission rules" },
      {
        sessionID: "unreadable-shell",
        messageID: "message",
        id: "call",
        progress: () => Effect.void,
      },
    ),
  );
  return { exit, calls, prompts, ran: ran() };
}

describe("OpenCode 2: a command the scanner could not read", () => {
  const unreadable = { kind: "bash", patterns: ["*"], always: [], unreadable: true };

  test("keeps asking when a shell-specific deny exists and the star would otherwise allow", async () => {
    const { exit, prompts } = await runShell(UNREADABLE, unreadable, ALLOW_ALL_BUT_STASH, {
      version: "2.4.4",
    });
    expect(prompts).toHaveLength(1);
    expect(prompts[0]).toMatchObject({ action: "shell", resources: ["*"] });
    expect(prompts[0]?.metadata).toEqual({ input: { command: UNREADABLE } });
    expect(exit._tag).toBe("Success");
  });

  test("a capable allow-only host receives the native opaque marker and no forced prompt", async () => {
    const { exit, calls, prompts, ran } = await runShell(
      UNREADABLE,
      unreadable,
      ALLOW_ALL_BUT_STASH.slice(0, 1),
      { version: "2.4.4" },
    );
    expect(prompts).toHaveLength(0);
    expect(calls[0]?.metadata).toEqual({ input: { command: UNREADABLE }, reason: "" });
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test("a later shell allow lets the native guard handle unreadable commands", async () => {
    const { exit, calls, prompts, ran } = await runShell(
      UNREADABLE,
      unreadable,
      [
        { action: "*", resource: "*", effect: "deny" },
        { action: "shell", resource: "*", effect: "allow" },
      ],
      { version: "2.4.4" },
    );
    expect(prompts).toHaveLength(0);
    expect(calls[0]?.metadata).toEqual({ input: { command: UNREADABLE }, reason: "" });
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test("a session allow cannot clear an agent shell deny for unreadable commands", async () => {
    const { calls, prompts } = await runShell(UNREADABLE, unreadable, ALLOW_ALL_BUT_STASH, {
      version: "2.4.4",
      sessionRules: [{ action: "shell", resource: "*", effect: "allow" }],
    });
    expect(prompts).toHaveLength(1);
    expect(calls[0]?.metadata).toEqual({ input: { command: UNREADABLE } });
  });

  test("a wildcard session ask and a legacy action deny still force a prompt", async () => {
    for (const action of ["s?ell", "b*sh", "*"]) {
      for (const effect of ["ask", "deny"] as const) {
        const { prompts } = await runShell(
          UNREADABLE,
          unreadable,
          ALLOW_ALL_BUT_STASH.slice(0, 1),
          {
            version: "2.4.5",
            sessionRules: [{ action, resource: "git stash *", effect }],
          },
        );
        expect(prompts).toHaveLength(1);
      }
    }
  });

  test("a missing capability or partial policy keeps the prompt", async () => {
    for (const options of [
      {},
      { version: "2.4.3" },
      { version: "2.4.4-beta.1" },
      { version: "2.4.4", lookupFailure: "agent" as const },
      { version: "2.4.4", lookupFailure: "session" as const },
      { version: "2.4.4", partialAgent: true },
      { version: "2.4.4", wrongLocation: true },
    ]) {
      const { calls, prompts } = await runShell(
        UNREADABLE,
        unreadable,
        ALLOW_ALL_BUT_STASH.slice(0, 1),
        options,
      );
      expect(prompts).toHaveLength(1);
      expect(calls[0]?.metadata).not.toHaveProperty("reason");
    }
  });

  test("is still denied by a deny rule that matches it", async () => {
    const { exit, prompts, ran } = await runShell(
      UNREADABLE,
      { kind: "bash", patterns: ["*"], always: [], unreadable: true },
      [...ALLOW_ALL_BUT_STASH, { action: "shell", resource: "*", effect: "deny" }],
    );
    expect(prompts).toHaveLength(0);
    expect(ran).toBe(0);
    expect(exit._tag).toBe("Failure");
  });

  test("a readable command under an allow-all rule still runs without asking", async () => {
    const { exit, prompts, ran } = await runShell(
      READABLE,
      { kind: "bash", patterns: [READABLE], always: ["git stash list *"] },
      ALLOW_ALL_BUT_STASH.slice(0, 1),
    );
    expect(prompts).toHaveLength(0);
    expect(ran).toBe(1);
    expect(exit._tag).toBe("Success");
  });

  test("the scanner's unmarked `*` ask keeps today's allow", async () => {
    const { prompts, ran } = await runShell(
      "> out.txt",
      { kind: "bash", patterns: ["*"], always: [] },
      ALLOW_ALL_BUT_STASH,
    );
    expect(prompts).toHaveLength(0);
    expect(ran).toBe(1);
  });

  test("an unmarked `*` prompt does not attach the command", async () => {
    const { prompts } = await runShell("> out.txt", { kind: "bash", patterns: ["*"], always: [] }, [
      { action: "shell", resource: "*", effect: "ask" },
    ]);
    expect(prompts).toHaveLength(1);
    expect(prompts[0]?.metadata).toBeUndefined();
  });
});

test("OpenCode 2: unknown cwd approval sends the exact command and an AFT-owned reason", async () => {
  const command = 'cd "$DEST" && cat checksums';
  const reason = "Working directory is unknown; approve this exact command.";
  const { calls, exit } = await runShell(
    command,
    { kind: "bash", patterns: [command], always: [], reason },
    ALLOW_ALL_BUT_STASH,
  );
  expect(calls).toMatchObject([{ action: "shell", resources: [command], save: [] }]);
  expect(calls[0]?.metadata).not.toHaveProperty("reason");
  expect(calls[0]?.metadata).toEqual({ aftReason: reason });
  expect(exit._tag).toBe("Success");
});
