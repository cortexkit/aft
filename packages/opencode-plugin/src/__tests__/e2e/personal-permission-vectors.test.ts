import { expect, test } from "bun:test";
import { Effect } from "effect";
import {
  permissionBridge,
  permissionVectors,
  type Recorded,
  SAMPLE_SESSION,
} from "../../../../../scripts/personal-permission-vectors";
import { isTerminalTextRequest } from "../../permissions/terminal-text-request.js";
import { isUnreadableCommandRequest } from "../../permissions/unreadable.js";
import { requestPermission, type V2PermissionHostContext } from "../../permissions/v2.js";
import { buildAftToolDefinitions } from "../../tool-registration.js";
import { projectV2Tool } from "../../tools/definitions/v2.js";
import type { PluginContext } from "../../types.js";
import { registerV2ToolHooks } from "../../v2-tool-hooks.js";
import { permissionHost, type V2PermissionRule } from "../v2-permission-host.js";

test("OpenCode records each personal permission vector with AFT", async () => {
  const vectors = await permissionVectors("opencode", async (sample, rig) => {
    const { bridge, args, settings } = await permissionBridge("opencode", sample, rig);
    const result: Recorded = { questions: [] };
    try {
      const ctx = {
        client: { lsp: { status: async () => ({ data: [] }) } },
        config: settings,
        pool: { getBridge: () => bridge },
        hashlineEffective: sample.hashline,
        storageDir: rig.sandbox,
      } as unknown as PluginContext;
      const tools = buildAftToolDefinitions(ctx, ctx.config);
      const definition = tools[sample.tool];
      if (!definition) throw Error(`Missing OpenCode registration: ${sample.tool}`);
      const terminalPrompts: unknown[] = [];
      type EvaluateEvent = { effect: V2PermissionRule["effect"] } & Record<string, unknown>;
      const hooks: Array<(event: EvaluateEvent) => Effect.Effect<void>> = [];
      const rules: V2PermissionRule[] = [{ action: "*", resource: "*", effect: "allow" }];
      if (sample.unreadableRules !== "broad")
        rules.push({ action: "shell", resource: "printf denied", effect: "deny" });
      if (sample.terminalRules === "exact")
        rules.push({
          action: "shell",
          resource: "bash_write terminal echo hello",
          effect: "allow",
        });
      if (sample.terminalRules || sample.unreadableRules) {
        await Effect.runPromise(
          registerV2ToolHooks(
            {
              permission: {
                hook: (_name: string, hook: (event: EvaluateEvent) => Effect.Effect<void>) =>
                  Effect.sync(() => hooks.push(hook)),
              },
            },
            {},
            new Set([sample.tool]),
          ),
        );
      }
      const fake = permissionHost({
        agentRules: rules,
        evaluate: (input, effect) => {
          const event: EvaluateEvent = { ...input, effect };
          for (const hook of hooks) Effect.runSync(hook(event));
          return event.effect;
        },
      });
      const host = {
        ...fake.host,
        app: { version: "2.3.0" },
        session: {
          get: ({ sessionID }: { sessionID: string }) =>
            Effect.succeed({ id: sessionID, agent: "build", location: { directory: rig.root } }),
        },
        agent: {
          get: ({ agentID }: { agentID: string }) =>
            Effect.succeed({
              data: { id: agentID, permissions: rules },
              location: { directory: rig.root },
            }),
        },
      } as unknown as V2PermissionHostContext;
      const projected = projectV2Tool(
        sample.tool,
        definition,
        { directory: rig.root },
        {
          requestPermission: async (request, context, signal) => {
            result.questions.push(
              isTerminalTextRequest(request)
                ? { ...request, about: "terminal_text" }
                : isUnreadableCommandRequest(request)
                  ? { ...request, about: "unreadable_command" }
                  : request,
            );
            if (sample.terminalRules || sample.unreadableRules) {
              await requestPermission(host, request, context, signal);
              terminalPrompts.push(...fake.prompts);
            }
            if (result.questions.length === sample.reject) {
              throw new Error("The user rejected permission to use this specific tool call.");
            }
          },
        },
      );
      try {
        await Effect.runPromise(
          projected.execute(args, {
            sessionID: SAMPLE_SESSION,
            messageID: "message",
            id: "call",
            progress: () => Effect.void,
          }),
        );
      } catch (error) {
        result.refused = error instanceof Error ? error.message : String(error);
      }
      if (sample.reject) {
        expect(result.questions, sample.name).toHaveLength(sample.reject);
        expect(result.refused, sample.name).toContain("rejected permission");
      }
      if (sample.terminalRules) {
        expect(terminalPrompts, sample.name).toHaveLength(sample.name === "terminal-broad" ? 1 : 0);
        expect(result.questions, sample.name).toHaveLength(
          sample.name === "terminal-control-only" ? 0 : 1,
        );
      }
      if (sample.unreadableRules) {
        expect(terminalPrompts, sample.name).toHaveLength(1);
        expect(result.questions, sample.name).toHaveLength(1);
      }
      return result;
    } finally {
      await bridge.shutdown();
    }
  });
  for (const { path, bytes, actual } of vectors) expect(actual, path).toBe(bytes);
}, 180_000);
