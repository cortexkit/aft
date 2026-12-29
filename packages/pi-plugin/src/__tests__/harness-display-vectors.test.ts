import { expect, test } from "bun:test";
import { mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FIXTURE_ROOT, vectors, withRoot } from "../../../../scripts/harness-display-vectors";
import { createBashStatusTool, registerBashTool } from "../tools/bash.js";
import { registerHoistedTools } from "../tools/hoisted.js";
import { registerInspectTool } from "../tools/inspect.js";
import { registerReadingTools } from "../tools/reading.js";
import { registerSemanticTool } from "../tools/semantic.js";
import {
  executeTool,
  type MockToolDef,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

test("harness-display vectors match Pi tool details", async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), "aft-display-")));
  try {
    const fixtures = await vectors("pi", async (fixture) => {
      const { tool, args, reply, hashline } = withRoot(fixture, FIXTURE_ROOT, root);
      const { bridge } = makeMockBridge(() => structuredClone(reply));
      const ctx = makePluginContext(bridge, { hashlineEffective: hashline, storageDir: root });
      const { api, tools } = makeMockApi();
      registerHoistedTools(api, ctx, {
        hoistRead: true,
        hoistWrite: true,
        hoistEdit: true,
        hoistGrep: true,
        restrictToProjectRoot: true,
      });
      registerReadingTools(api, ctx, { outline: true, zoom: true });
      registerInspectTool(api, ctx);
      registerSemanticTool(api, ctx);
      registerBashTool(api, ctx);
      tools.set("bash_status", createBashStatusTool(ctx) as MockToolDef);
      const name = ["outline", "zoom", "inspect", "search"].includes(tool) ? `aft_${tool}` : tool;
      const def = tools.get(name);
      if (!def) {
        expect(["apply_patch", "glob"]).toContain(tool);
        return null;
      }
      const execute = () => executeTool(def, args, makeExtContext(root, "display-fixture"));
      if (reply.success === false) {
        await expect(execute()).rejects.toThrow(String(reply.message));
        return null;
      }
      const result = (await execute()) as { details?: Record<string, unknown> };
      return result.details ? withRoot({ details: result.details }, root, FIXTURE_ROOT) : null;
    });
    for (const { path, bytes, actual } of fixtures) expect(actual, path).toBe(bytes);
  } finally {
    await rm(root, { force: true, recursive: true });
  }
});
