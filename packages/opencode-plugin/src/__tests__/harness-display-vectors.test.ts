import { expect, test } from "bun:test";
import { mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Effect } from "effect";
import { FIXTURE_ROOT, vectors, withRoot } from "../../../../scripts/harness-display-vectors";
import { createBashStatusTool, createBashTool } from "../tools/bash.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import { hoistedTools } from "../tools/hoisted.js";
import { inspectTools } from "../tools/inspect.js";
import { readingTools } from "../tools/reading.js";
import { searchTools } from "../tools/search.js";
import { semanticTools } from "../tools/semantic.js";
import type { PluginContext } from "../types.js";

test("harness-display vectors match the OpenCode 2 runtime projection", async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), "aft-display-")));
  try {
    const fixtures = await vectors("opencode", async (fixture) => {
      const { tool, args, reply, hashline } = withRoot(fixture, FIXTURE_ROOT, root);
      const send = async () => structuredClone(reply);
      const bridge = {
        send,
        toolCall: async (
          _session: string,
          _tool: string,
          _args: unknown,
          options?: { preview?: boolean },
        ) =>
          options?.preview
            ? {
                success: true,
                preview: true,
                preview_diff: reply.preview_diff ?? "",
                affected_paths: [],
                affected_rel_paths: [],
              }
            : send(),
      };
      const ctx = {
        client: { lsp: { status: async () => ({ data: [] }) } },
        config: {},
        hashlineEffective: hashline,
        pool: { getBridge: () => bridge },
        storageDir: root,
      } as unknown as PluginContext;
      const name = ["outline", "zoom", "inspect", "search"].includes(tool) ? `aft_${tool}` : tool;
      const definitions = {
        ...hoistedTools(ctx),
        ...searchTools(ctx),
        ...readingTools(ctx),
        ...semanticTools(ctx),
        ...inspectTools(ctx),
        bash: createBashTool(ctx),
        bash_status: createBashStatusTool(ctx),
      };
      const definition = definitions[name as keyof typeof definitions];
      if (!definition) throw Error(`Missing OpenCode definition: ${name}`);
      const projected = projectV2Tool(
        name,
        definition,
        { directory: root },
        { requestPermission: async () => {} },
      );
      const execute = () =>
        Effect.runPromise(
          projected.execute(tool === "bash_status" ? { ...args, taskId: args.task_id } : args, {
            progress: () => Effect.void,
          }),
        );
      if (reply.success === false) {
        await expect(execute()).rejects.toThrow(String(reply.message));
        return null;
      }
      const result = await execute();
      return result.metadata ? withRoot({ metadata: result.metadata }, root, FIXTURE_ROOT) : null;
    });
    for (const { path, bytes, actual } of fixtures) expect(actual, path).toBe(bytes);
  } finally {
    await rm(root, { force: true, recursive: true });
  }
});
