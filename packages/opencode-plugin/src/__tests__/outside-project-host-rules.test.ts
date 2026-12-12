import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import type { OutsideProject } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";
import { Effect } from "effect";

import type { HostRuleEffect } from "../permissions/bash-policy.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import { hoistedV2ToolConsumers } from "../tools/hoisted/v2.js";
import {
  assertAftSearchExternalPermission,
  assertExternalDirectoryPermission,
  clearSessionPermissions,
} from "../tools/permissions.js";
import type { PluginContext } from "../types.js";

type Rule = { action: string; resource: string; effect: HostRuleEffect };

async function exerciseOutsidePermission(
  version: 1 | 2,
  permission: "external_directory" | "aft_search_external",
  outsideProject: OutsideProject,
  effects: readonly HostRuleEffect[] | "unavailable",
) {
  const root = await mkdtemp(join(tmpdir(), "aft-outside-project-rules-"));
  const sessionID = root;
  try {
    const project = join(await realpath(root), "project");
    const external = join(dirname(project), "external");
    const file = join(external, "file.txt");
    await mkdir(project);
    await mkdir(external);
    await writeFile(file, "external file");
    const target = permission === "external_directory" ? file : external;
    const resource = permission === "external_directory" ? file : join(external, "*");
    const rules: Rule[] | undefined =
      effects === "unavailable"
        ? undefined
        : [
            // Neither an unrelated action nor a rule for a different file matches.
            { action: "read", resource: "*", effect: "deny" },
            { action: permission, resource: join(project, "*"), effect: "deny" },
            ...effects.map((effect) => ({ action: permission, resource, effect })),
          ];
    // Agent rules are read before session rules. Exercise both sources when
    // the session explicitly overrides the agent.
    const v1Rows = (rows: Rule[] | undefined) =>
      rows?.map(({ action, resource, effect }) => ({
        permission: action,
        pattern: resource,
        action: effect,
      }));
    const agent = rules?.slice(0, 3);
    const session = rules?.slice(3);
    const ctx = {
      config: { file_access: { outside_project: outsideProject } },
      client: {
        session: {
          get: async () => ({
            data: { id: sessionID, directory: project, permission: v1Rows(session) },
          }),
        },
        app: { agents: async () => ({ data: [{ name: "build", permission: v1Rows(agent) }] }) },
      },
    } as unknown as PluginContext;
    const requests: { permission: string; patterns: string[] }[] = [];
    let denial: string | undefined;
    const check = async (context: ToolContext) => {
      denial =
        permission === "external_directory"
          ? await assertExternalDirectoryPermission(ctx, context, target)
          : (await assertAftSearchExternalPermission(ctx, context, target))?.message;
      return "checked";
    };

    if (version === 1) {
      await check({
        directory: project,
        worktree: project,
        agent: "build",
        sessionID,
        ask: async ({ permission, patterns }) => {
          requests.push({ permission, patterns });
        },
      } as ToolContext);
    } else {
      const consumers = hoistedV2ToolConsumers({
        permission: {
          assert: ({ action, resources }: { action: string; resources: string[] }) =>
            Effect.sync(() => {
              requests.push({ permission: action, patterns: resources });
            }),
        },
        session: {
          get: () =>
            Effect.succeed({
              id: sessionID,
              location: { directory: project },
              permissions: session,
            }),
        },
        agent: {
          get: () =>
            Effect.succeed({
              data: { id: "build", permissions: agent },
              location: { directory: project },
            }),
        },
      });
      const definition = projectV2Tool(
        "outside_probe",
        {
          description: "Check outside access",
          args: {},
          execute: (_args, context) => check(context),
        },
        { directory: project },
        consumers,
      );
      await Effect.runPromise(
        definition.execute(
          {},
          {
            sessionID,
            messageID: "message",
            id: "call",
            agent: "build",
            progress: () => Effect.void,
          },
        ),
      );
    }
    return { denial, requests, resource, target, external };
  } finally {
    clearSessionPermissions(sessionID);
    await rm(root, { force: true, recursive: true });
  }
}

for (const version of [1, 2] as const) {
  for (const permission of ["external_directory", "aft_search_external"] as const) {
    describe(`OpenCode ${version} outside_project ${permission}`, () => {
      test("refuse hard-blocks without asking the host", async () => {
        const { denial, requests, target } = await exerciseOutsidePermission(
          version,
          permission,
          "refuse",
          ["allow"],
        );
        expect(denial).toBe(
          `Blocked: '${target}' is outside the project. This call cannot ask for access.`,
        );
        expect(requests).toEqual([]);
      });

      test("ask preserves the existing permission route", async () => {
        const { denial, requests, resource } = await exerciseOutsidePermission(
          version,
          permission,
          "ask",
          [],
        );
        expect(denial).toBeUndefined();
        // File-path checks leave the ask to the engine; search asks in the plugin.
        expect(requests).toEqual(
          permission === "external_directory" ? [] : [{ permission, patterns: [resource] }],
        );
      });

      test("allow still refuses a matching host deny", async () => {
        const { denial, requests, external } = await exerciseOutsidePermission(
          version,
          permission,
          "allow",
          ["ask", "deny"],
        );
        expect(denial).toBe(
          `permission_denied: ${permission} for ${external} is denied by this session's permission rules (not a user choice)`,
        );
        expect(requests).toEqual([]);
      });

      for (const [label, effects] of [
        ["a matching host ask", ["deny", "ask"]],
        ["unavailable host rules", "unavailable"],
      ] as const) {
        test(`allow delegates ${label} to the host`, async () => {
          const { denial, requests, resource } = await exerciseOutsidePermission(
            version,
            permission,
            "allow",
            effects,
          );
          expect(denial).toBeUndefined();
          expect(requests).toEqual([{ permission, patterns: [resource] }]);
        });
      }

      for (const [label, effects] of [
        ["no matching rule", []],
        ["a later matching allow", ["deny", "allow"]],
      ] as const) {
        test(`allow proceeds without prompting with ${label}`, async () => {
          const { denial, requests } = await exerciseOutsidePermission(
            version,
            permission,
            "allow",
            effects,
          );
          expect(denial).toBeUndefined();
          expect(requests).toEqual([]);
        });
      }
    });
  }
}
