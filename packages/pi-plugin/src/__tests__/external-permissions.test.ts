/**
 * Pi external-directory isolation on AFT tools.
 *
 * With `outside_project: refuse`, Pi blocks outside paths without a saved
 * grant before dispatch. Read-only tools also recognize exact session-owned
 * artifacts. With `ask` or `allow`, Pi leaves the decision to the engine.
 */

/// <reference path="../bun-test.d.ts" />

import { afterAll, beforeAll, describe, expect, mock, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { BinaryBridge } from "@cortexkit/aft-bridge";
import { registerPiToolSurface, resolvePiToolSurface } from "../tool-registration.js";
import { registerAstTools } from "../tools/ast.js";
import { registerConflictsTool } from "../tools/conflicts.js";
import { registerFsTools } from "../tools/fs.js";
import { registerHoistedTools } from "../tools/hoisted.js";
import { registerInspectTool } from "../tools/inspect.js";
import { registerNavigateTool } from "../tools/navigate.js";
import { registerReadingTools } from "../tools/reading.js";
import { registerSafetyTool } from "../tools/safety.js";
import type { PluginContext } from "../types.js";
import {
  executeTool,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

let projectRoot: string;

beforeAll(() => {
  projectRoot = mkdtempSync(join(tmpdir(), "aft-test-repo-"));
});

afterAll(() => {
  rmSync(projectRoot, { recursive: true, force: true });
});

function restrictedContext(bridge: BinaryBridge): PluginContext {
  return makePluginContext(bridge, { config: { file_access: { outside_project: "refuse" } } });
}

const BLOCK_MESSAGE = /is outside the project\. This call cannot ask for access\.$/;

describe("AFT external-directory isolation", () => {
  test("outside_project: refuse honors an engine-confirmed saved write grant", async () => {
    const { api, tools } = makeMockApi();
    const target = join(projectRoot, "..", "saved.txt");
    const { bridge, calls } = makeMockBridge((command, params) => {
      if (command === "outside_grant_covers") {
        return {
          success: true,
          covered: params.path === target && params.operation === "write" && params.kind === "file",
        };
      }
      return { success: true, text: "ok" };
    });
    const ctx = makePluginContext(bridge, {
      config: { disabled_tools: [], file_access: { outside_project: "refuse" } },
    });
    registerPiToolSurface(api, ctx, resolvePiToolSurface(ctx.config), "pi");
    const confirm = mock(async () => true);
    const extCtx = Object.assign(makeExtContext(projectRoot), {
      hasUI: true,
      mode: "tui",
      ui: { confirm },
    });

    await executeTool(tools.get("write")!, { path: target, content: "updated" }, extCtx);
    expect(calls.map((call) => call.command)).toEqual(["outside_grant_covers", "tool_call"]);
    expect(confirm).not.toHaveBeenCalled();
  });

  for (const outside_project of ["refuse", "ask", "allow"] as const) {
    test(`outside_project=${outside_project} on an outside file never prompts in preflight`, async () => {
      const { api, tools } = makeMockApi();
      const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "ok" }));
      const ctx = makePluginContext(bridge, {
        config: { disabled_tools: [], file_access: { outside_project } },
      });
      registerPiToolSurface(api, ctx, resolvePiToolSurface(ctx.config), "pi");
      const confirm = mock(async () => true);
      const extCtx = Object.assign(makeExtContext(projectRoot), {
        hasUI: true,
        mode: "tui",
        ui: { confirm },
      });
      const path = "/outside/notes.txt";
      const write = executeTool(tools.get("write")!, { path, content: "updated" }, extCtx);

      if (outside_project === "refuse") {
        await expect(write).rejects.toThrow(
          `Blocked: '${path}' is outside the project. This call cannot ask for access.`,
        );
        expect(calls.map((call) => call.command)).toEqual(["outside_grant_covers"]);
      } else {
        await write;
        expect(calls).toHaveLength(1);
        expect(calls[0]).toMatchObject({ command: "tool_call", params: { name: "write" } });
      }
      expect(confirm).not.toHaveBeenCalled();
    });
  }

  test("refuse hard-blocks external paths before dispatching the tool", async () => {
    const cases = [
      {
        label: "aft_safety undo",
        toolName: "aft_safety",
        params: { op: "undo", filePath: "/outside/safety.ts" },
      },
      {
        label: "ast_grep_search",
        toolName: "ast_grep_search",
        params: { pattern: "console.log($MSG)", lang: "typescript", paths: ["/outside/src"] },
      },
      {
        label: "ast_grep_replace",
        toolName: "ast_grep_replace",
        params: {
          pattern: "console.log($MSG)",
          rewrite: "logger.info($MSG)",
          lang: "typescript",
          paths: ["/outside/src"],
        },
      },
      {
        label: "aft_outline",
        toolName: "aft_outline",
        params: { target: "/outside/outline.ts" },
      },
      {
        label: "aft_zoom",
        toolName: "aft_zoom",
        params: { filePath: "/outside/zoom.ts" },
      },
      {
        label: "aft_callgraph",
        toolName: "aft_callgraph",
        params: { op: "callers", filePath: "/outside/nav.ts", symbol: "run" },
      },
      {
        label: "aft_inspect",
        toolName: "aft_inspect",
        params: { scope: "/outside/scope" },
      },
      {
        label: "aft_conflicts",
        toolName: "aft_conflicts",
        params: { path: "/outside/repo" },
      },
      {
        label: "aft_delete",
        toolName: "aft_delete",
        params: { files: ["/outside/delete.ts"] },
      },
      {
        label: "aft_move",
        toolName: "aft_move",
        params: { filePath: "/outside/old.ts", destination: "src/new.ts" },
      },
    ];

    for (const entry of cases) {
      const { api, tools } = makeMockApi();
      const { bridge, calls } = makeMockBridge((command, params) => {
        if (command === "undo_preview") {
          return { success: true, paths: [params.file].filter(Boolean) };
        }
        if (command === "checkpoint_paths") return { success: true, paths: [] };
        if (command === "delete_file") {
          return { success: true, deleted: [{ file: "/outside/delete.ts" }] };
        }
        return { success: true, text: "ok" };
      });

      if (entry.label === "aft_safety undo") registerSafetyTool(api, restrictedContext(bridge));
      if (entry.label === "ast_grep_search") {
        registerAstTools(api, restrictedContext(bridge), { astSearch: true, astReplace: false });
      }
      if (entry.label === "ast_grep_replace") {
        registerAstTools(api, restrictedContext(bridge), { astSearch: false, astReplace: true });
      }
      if (entry.label === "aft_outline") {
        registerReadingTools(api, restrictedContext(bridge), { outline: true, zoom: false });
      }
      if (entry.label === "aft_zoom") {
        registerReadingTools(api, restrictedContext(bridge), { outline: false, zoom: true });
      }
      if (entry.label === "aft_callgraph") registerNavigateTool(api, restrictedContext(bridge));
      if (entry.label === "aft_inspect") registerInspectTool(api, restrictedContext(bridge));
      if (entry.label === "aft_conflicts") registerConflictsTool(api, restrictedContext(bridge));
      if (entry.label === "aft_delete") {
        registerFsTools(api, restrictedContext(bridge), { delete: true, move: false });
      }
      if (entry.label === "aft_move") {
        registerFsTools(api, restrictedContext(bridge), { delete: false, move: true });
      }

      await expect(
        executeTool(tools.get(entry.toolName)!, entry.params, makeExtContext(projectRoot)),
        `${entry.label} must hard-block external path under refuse`,
      ).rejects.toThrow(BLOCK_MESSAGE);
      // Undo can preview affected paths, but the tool call must never run.
      expect(calls.some(({ command }) => command === "tool_call")).toBe(false);
    }
  });

  test("refuse blocks unowned hoisted reads and write/edit external paths", async () => {
    const pathForms = [
      "/outside/hoisted.ts",
      "../outside/hoisted.ts",
      "~/aft-pi-hoisted/hoisted.ts",
    ];
    const cases = [
      { toolName: "read", params: (t: string) => ({ path: t }) },
      { toolName: "write", params: (t: string) => ({ filePath: t, content: "updated\n" }) },
      {
        toolName: "edit",
        params: (t: string) => ({ filePath: t, oldString: "before", newString: "after" }),
      },
      { toolName: "grep", params: (t: string) => ({ pattern: "needle", path: t }) },
    ];

    for (const entry of cases) {
      for (const form of pathForms) {
        const { api, tools } = makeMockApi();
        const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "ok" }));
        registerHoistedTools(api, restrictedContext(bridge), {
          hoistRead: true,
          hoistWrite: true,
          hoistEdit: true,
          hoistGrep: true,
          restrictToProjectRoot: true,
        });

        const execution = executeTool(
          tools.get(entry.toolName)!,
          entry.params(form),
          makeExtContext(projectRoot),
        );
        await expect(execution).rejects.toThrow(BLOCK_MESSAGE);
        const reads = entry.toolName === "read" || entry.toolName === "grep";
        expect(calls.map((call) => call.command)).toEqual(
          reads ? ["bash_artifact_owned", "outside_grant_covers"] : ["outside_grant_covers"],
        );
        expect(calls.at(-1)?.params.operation).toBe(reads ? "read" : "write");
      }
    }
  });
});

describe("session-owned bash artifact reads", () => {
  const artifact = "/aft-pi-artifact-fixture/bash-tasks/session/task/io/stdout";
  const readers = [
    { name: "read", args: (p: string) => ({ path: p }) },
    { name: "grep", args: (p: string) => ({ path: p, pattern: "task" }) },
    { name: "aft_outline", args: (p: string) => ({ target: p }) },
    { name: "aft_zoom", args: (p: string) => ({ path: p, symbols: "task" }) },
    { name: "aft_callgraph", args: (p: string) => ({ path: p, op: "callers", symbol: "task" }) },
    { name: "aft_inspect", args: (p: string) => ({ scope: p, sections: ["todos"] }) },
    {
      name: "ast_grep_search",
      args: (p: string) => ({ paths: [p], lang: "rust", pattern: "fn $F() { $$$ }" }),
    },
  ];

  function harness(ownedTarget = artifact) {
    const { api, tools } = makeMockApi();
    const { bridge, calls } = makeMockBridge((command, params) =>
      command === "bash_artifact_owned"
        ? {
            success: true,
            owned: params.path === ownedTarget && params.session_id === "artifact-owner",
          }
        : { success: true, text: "task output" },
    );
    const ctx = restrictedContext(bridge);
    registerHoistedTools(api, ctx, {
      hoistRead: true,
      hoistWrite: true,
      hoistEdit: true,
      hoistGrep: true,
      restrictToProjectRoot: true,
    });
    registerReadingTools(api, ctx, { outline: true, zoom: true });
    registerNavigateTool(api, ctx);
    registerInspectTool(api, ctx);
    registerAstTools(api, ctx, { astSearch: true, astReplace: true });
    registerFsTools(api, ctx, { delete: true, move: true });
    return { tools, calls };
  }

  for (const scenario of ["own", "foreign", "directory", "pattern"] as const) {
    test(`exact-file readers ${scenario} artifact permission boundary`, async () => {
      const observations: Record<string, string> = {};
      for (const reader of readers) {
        const { tools, calls } = harness();
        const target =
          scenario === "directory"
            ? artifact.slice(0, artifact.lastIndexOf("/"))
            : scenario === "pattern"
              ? artifact.replace("stdout", "*")
              : artifact;
        try {
          await executeTool(
            tools.get(reader.name)!,
            reader.args(target),
            makeExtContext(
              projectRoot,
              scenario === "foreign" ? "other-session" : "artifact-owner",
            ),
          );
          observations[reader.name] = "allowed";
        } catch (error) {
          observations[reader.name] =
            error instanceof Error && BLOCK_MESSAGE.test(error.message) ? "blocked" : String(error);
        }
        if (observations[reader.name] === "allowed" && scenario === "own") {
          expect(
            calls.find((call) => call.command === "bash_artifact_owned")?.params,
          ).toMatchObject({ path: artifact, session_id: "artifact-owner" });
        }
        if (observations[reader.name] === "blocked") {
          expect(calls.some((call) => call.command === "tool_call")).toBe(false);
        }
      }
      expect(observations).toEqual(
        Object.fromEntries(
          readers.map((reader) => [reader.name, scenario === "own" ? "allowed" : "blocked"]),
        ),
      );
    });
  }

  for (const session of ["artifact-owner", "other-session"]) {
    for (const target of [
      "/aft-pi-scratch-fixture/.sandbox-tmp-task/scratch.rs",
      "/aft-pi-scratch-fixture/.sandbox-tmp-task",
    ]) {
      test(`scratch read capability ${session} ${target}`, async () => {
        for (const reader of readers) {
          const { tools, calls } = harness(target);
          const execute = executeTool(
            tools.get(reader.name)!,
            reader.args(target),
            makeExtContext(projectRoot, session),
          );
          if (session === "artifact-owner") {
            await execute;
            expect(calls.some((call) => call.command === "tool_call")).toBe(true);
          } else {
            await expect(execute).rejects.toThrow(BLOCK_MESSAGE);
            expect(calls.some((call) => call.command === "tool_call")).toBe(false);
          }
          expect(
            calls.find((call) => call.command === "bash_artifact_owned")?.params,
          ).toMatchObject({ path: target, session_id: session });
        }
      });
    }
  }

  test("write to own artifact remains blocked", async () => {
    const { tools, calls } = harness();
    await expect(
      executeTool(
        tools.get("write")!,
        { path: artifact, content: "overwrite" },
        makeExtContext(projectRoot, "artifact-owner"),
      ),
    ).rejects.toThrow(BLOCK_MESSAGE);
    expect(calls.map((call) => call.command)).toEqual(["outside_grant_covers"]);
    expect(calls[0].params.operation).toBe("write");
  });
});
