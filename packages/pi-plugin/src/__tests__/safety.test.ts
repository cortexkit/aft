/**
 * Unit tests for aft_safety argument shaping.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { resolve } from "node:path";
import { registerFsTools } from "../tools/fs.js";
import { registerHoistedTools } from "../tools/hoisted.js";
import { registerSafetyTool } from "../tools/safety.js";
import {
  executeTool,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

describe("aft_safety adapter", () => {
  test("local history does not change write, delete, move, or safety descriptions", () => {
    function descriptions(enabled: boolean) {
      const { api, tools } = makeMockApi();
      const { bridge } = makeMockBridge();
      const ctx = makePluginContext(bridge, { config: { backup: { enabled } } });
      registerHoistedTools(api, ctx, {
        hoistRead: false,
        hoistWrite: true,
        hoistEdit: false,
        hoistGrep: false,
        restrictToProjectRoot: false,
      });
      registerFsTools(api, ctx, { delete: true, move: true });
      registerSafetyTool(api, ctx);
      return Object.fromEntries([...tools].map(([name, tool]) => [name, tool.description]));
    }

    const on = descriptions(true);
    expect(descriptions(false)).toEqual(on);
    for (const name of ["write", "aft_delete", "aft_move", "aft_safety"]) {
      expect(on[name]).toMatch(/local history (?:is )?off/);
      expect(on[name]).not.toContain("backup.enabled");
    }
  });

  test("only the native refusal, not an empty enabled history, stops a safety call", async () => {
    const { api, tools } = makeMockApi();
    const message = "Local history is off on this computer.";
    const { bridge, calls } = makeMockBridge((command) =>
      command === "undo_preview"
        ? { success: false, code: "backups_disabled", message }
        : { success: true, entries: [], text: "No history entries." },
    );
    registerSafetyTool(api, makePluginContext(bridge));

    const safety = tools.get("aft_safety")!;
    await expect(executeTool(safety, { op: "undo" })).rejects.toThrow(message);
    expect(calls.map((call) => call.command)).toEqual(["undo_preview"]);
    const empty = await executeTool(safety, { op: "history", filePath: "a.ts" });
    expect(empty).toMatchObject({ content: [{ type: "text", text: "No history entries." }] });
    expect(calls.map((call) => call.command)).toEqual(["undo_preview", "tool_call"]);
  });

  test("checkpoint forwards agent-facing filePath so server translation promotes it", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "ok" }));
    registerSafetyTool(api, makePluginContext(bridge));

    await executeTool(tools.get("aft_safety")!, {
      op: "checkpoint",
      name: "before-edit",
      filePath: "src/app.ts",
    });

    expect(calls[0]).toMatchObject({
      command: "tool_call",
      params: {
        name: "safety",
        arguments: { op: "checkpoint", name: "before-edit", filePath: "src/app.ts" },
      },
    });
    expect(calls[0].params.arguments).not.toHaveProperty("file");
  });

  test("history requires path before bridge dispatch", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge();
    registerSafetyTool(api, makePluginContext(bridge));

    await expect(executeTool(tools.get("aft_safety")!, { op: "history" })).rejects.toThrow(
      "requires 'path'",
    );
    expect(calls).toHaveLength(0);
  });

  test("undo without filePath previews then calls tool_call with operation args", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge((command) =>
      command === "undo_preview"
        ? { success: true, paths: [] }
        : { success: true, operation: true, text: "restored operation" },
    );
    registerSafetyTool(api, makePluginContext(bridge));

    await executeTool(tools.get("aft_safety")!, { op: "undo" });

    expect(calls.map((call) => call.command)).toEqual(["undo_preview", "tool_call"]);
    // The mock context is headless (no UI), which Pi treats as a worker
    // session, so every request also carries the caller's role.
    expect(calls[0].params).toEqual({ worker_session: true });
    expect(calls[1].params).toMatchObject({
      name: "safety",
      arguments: { op: "undo" },
    });
  });

  test("undo with filePath previews with file and forwards agent-facing filePath", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge((command) =>
      command === "undo_preview"
        ? { success: true, paths: ["src/app.ts"] }
        : { success: true, backup_id: "b1", text: "restored src/app.ts" },
    );
    registerSafetyTool(api, makePluginContext(bridge));

    await executeTool(tools.get("aft_safety")!, { op: "undo", filePath: "src/app.ts" });

    expect(calls[0].command).toBe("undo_preview");
    expect(calls[0].params).toMatchObject({ file: "src/app.ts" });
    expect(calls[1]).toMatchObject({
      command: "tool_call",
      params: {
        name: "safety",
        arguments: { op: "undo", filePath: "src/app.ts" },
      },
    });
  });

  test("restore previews checkpoint paths then forwards restore args through tool_call", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge((command) =>
      command === "checkpoint_paths"
        ? { success: true, paths: ["src/a.ts"] }
        : { success: true, text: "checkpoint restored" },
    );
    registerSafetyTool(api, makePluginContext(bridge));

    await executeTool(tools.get("aft_safety")!, {
      op: "restore",
      name: "before-edit",
      files: ["src/a.ts", "src/b.ts"],
    });

    expect(calls[0].command).toBe("checkpoint_paths");
    // The preview carries the same scope as the restore, so only the files
    // being restored are checked and prompted for.
    expect(calls[0].params).toMatchObject({
      name: "before-edit",
      files: ["src/a.ts", "src/b.ts"],
    });
    expect(calls[1]).toMatchObject({
      command: "tool_call",
      params: {
        name: "safety",
        arguments: {
          op: "restore",
          name: "before-edit",
          files: ["src/a.ts", "src/b.ts"],
        },
      },
    });
  });

  test("undo refuses files before it previews or undoes anything", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge(() => ({ success: true, paths: [], text: "ok" }));
    registerSafetyTool(api, makePluginContext(bridge));
    const undo = (files: unknown) => executeTool(tools.get("aft_safety")!, { op: "undo", files });
    for (const files of [["a.ts"], "a.ts"]) {
      await expect(undo(files)).rejects.toThrow("aft_safety: 'files' isn't used by undo;");
    }
    expect(calls).toHaveLength(0);
    await undo(["", " "]);
    expect(calls.map((call) => call.command)).toEqual(["undo_preview", "tool_call"]);
  });

  test("restore refuses files it cannot read instead of restoring everything", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge();
    registerSafetyTool(api, makePluginContext(bridge));
    await expect(
      executeTool(tools.get("aft_safety")!, { op: "restore", name: "cp", files: { a: 1 } }),
    ).rejects.toThrow("aft_safety: 'files' must be an array of strings");
    expect(calls).toHaveLength(0);
  });

  for (const outside_project of ["refuse", "ask"] as const) {
    test(`restore checks every preview path with outside_project=${outside_project}`, async () => {
      const { api, tools } = makeMockApi();
      const externalFile = resolve(process.cwd(), "../outside/secrets/x");
      const { bridge, calls } = makeMockBridge((command) =>
        command === "checkpoint_paths"
          ? { success: true, paths: [resolve("public.txt"), externalFile] }
          : { success: true, text: "checkpoint restored" },
      );
      registerSafetyTool(
        api,
        makePluginContext(bridge, { config: { file_access: { outside_project } } }),
      );
      const restore = executeTool(
        tools.get("aft_safety")!,
        { op: "restore", name: "mixed" },
        makeExtContext(),
      );
      if (outside_project === "refuse") {
        await expect(restore).rejects.toThrow(`'${externalFile}' is outside the project.`);
        expect(calls.map((call) => call.command)).toEqual([
          "checkpoint_paths",
          "outside_grant_covers",
        ]);
      } else {
        await restore;
        expect(calls.map((call) => call.command)).toEqual(["checkpoint_paths", "tool_call"]);
      }
      expect(calls[0].params).toMatchObject({ name: "mixed" });
    });
  }

  test("restore permits all in-project preview paths without UI even under restriction", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge((command) =>
      command === "checkpoint_paths"
        ? { success: true, paths: [resolve("public.txt"), resolve("secrets/x")] }
        : { success: true, text: "checkpoint restored" },
    );
    registerSafetyTool(
      api,
      makePluginContext(bridge, { config: { file_access: { outside_project: "refuse" } } }),
    );
    await executeTool(
      tools.get("aft_safety")!,
      { op: "restore", name: "internal" },
      makeExtContext(),
    );
    expect(calls.map((call) => call.command)).toEqual(["checkpoint_paths", "tool_call"]);
  });

  test("purge requires path before bridge dispatch", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge();
    registerSafetyTool(api, makePluginContext(bridge));

    await expect(executeTool(tools.get("aft_safety")!, { op: "purge" })).rejects.toThrow(
      "requires 'path'",
    );
    expect(calls).toHaveLength(0);
  });

  test("purge forwards the path through tool_call", async () => {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "purged" }));
    registerSafetyTool(api, makePluginContext(bridge));

    await executeTool(tools.get("aft_safety")!, { op: "purge", filePath: "secrets" });

    expect(calls.map((call) => call.command)).toEqual(["safety_purge_paths", "tool_call"]);
    expect(calls[0].params).toMatchObject({ file: "secrets" });
    expect(calls[1]).toMatchObject({
      command: "tool_call",
      params: { name: "safety", arguments: { op: "purge", filePath: "secrets" } },
    });
  });

  // A deleted directory is no longer on disk, so only the engine's list of
  // the saved paths it would remove shows what the purge reaches.
  for (const outside_project of ["refuse", "ask"] as const) {
    test(`purge checks every saved path the engine lists with outside_project=${outside_project}`, async () => {
      const { api, tools } = makeMockApi();
      const externalFile = resolve(process.cwd(), "../outside/secrets/x");
      const { bridge, calls } = makeMockBridge((command) =>
        command === "safety_purge_paths"
          ? { success: true, paths: [resolve("deleted/x"), externalFile] }
          : { success: true, text: "purged" },
      );
      registerSafetyTool(
        api,
        makePluginContext(bridge, { config: { file_access: { outside_project } } }),
      );
      const purge = executeTool(
        tools.get("aft_safety")!,
        { op: "purge", filePath: "deleted" },
        makeExtContext(),
      );
      if (outside_project === "refuse") {
        await expect(purge).rejects.toThrow(`'${externalFile}' is outside the project.`);
        expect(calls.map((call) => call.command)).toEqual([
          "safety_purge_paths",
          "outside_grant_covers",
        ]);
      } else {
        await purge;
        expect(calls.map((call) => call.command)).toEqual(["safety_purge_paths", "tool_call"]);
      }
    });
  }

  for (const outside_project of ["refuse", "ask"] as const) {
    test(`purge outside the project root with outside_project=${outside_project}`, async () => {
      const { api, tools } = makeMockApi();
      const externalDir = resolve(process.cwd(), "../outside/secrets");
      const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "purged" }));
      registerSafetyTool(
        api,
        makePluginContext(bridge, { config: { file_access: { outside_project } } }),
      );
      const purge = executeTool(
        tools.get("aft_safety")!,
        { op: "purge", filePath: externalDir },
        makeExtContext(),
      );
      if (outside_project === "refuse") {
        await expect(purge).rejects.toThrow(`'${externalDir}' is outside the project.`);
        expect(calls.map((call) => call.command)).toEqual(["outside_grant_covers"]);
      } else {
        await purge;
        expect(calls.map((call) => call.command)).toEqual(["safety_purge_paths", "tool_call"]);
      }
    });
  }
});
