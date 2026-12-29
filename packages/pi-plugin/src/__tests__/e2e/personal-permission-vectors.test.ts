import { expect, test } from "bun:test";
import {
  permissionBridge,
  permissionVectors,
  type Recorded,
  SAMPLE_SESSION,
} from "../../../../../scripts/personal-permission-vectors";
import { registerPiToolSurface, resolvePiToolSurface } from "../../tool-registration.js";
import { executeTool, makeExtContext, makeMockApi, makePluginContext } from "../tool-test-utils.js";

test("Pi records each personal permission vector with AFT", async () => {
  const vectors = await permissionVectors("pi", async (sample, rig) => {
    const { bridge, args, settings } = await permissionBridge("pi", sample, rig);
    const result: Recorded = { questions: [] };
    try {
      const ctx = makePluginContext(bridge, {
        config: settings as ReturnType<typeof makePluginContext>["config"],
        hashlineEffective: sample.hashline,
        storageDir: rig.sandbox,
      });
      const { api, tools } = makeMockApi();
      const surface = resolvePiToolSurface(ctx.config, api);
      registerPiToolSurface(api, ctx, { ...surface, hoistPowershell: true }, "pi");
      const definition = tools.get(sample.tool);
      if (!definition) throw Error(`Missing Pi registration: ${sample.tool}`);
      const extCtx = makeExtContext(rig.root, SAMPLE_SESSION);
      const ui = {
        confirm: async (title: string, message: string) => {
          result.questions.push({ title, message });
          return result.questions.length !== sample.reject;
        },
      } as typeof extCtx.ui;
      try {
        await executeTool(definition, args, { ...extCtx, hasUI: true, ui });
      } catch (error) {
        result.refused = error instanceof Error ? error.message : String(error);
      }
      if (sample.reject) {
        expect(result.questions, sample.name).toHaveLength(sample.reject);
        expect(result.refused, sample.name).toContain("Permission denied:");
      }
      return result;
    } finally {
      await bridge.shutdown();
    }
  });
  for (const { path, bytes, actual } of vectors) expect(actual, path).toBe(bytes);
}, 180_000);
