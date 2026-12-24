/// <reference path="../bun-test.d.ts" />
import { afterEach, describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { OutsideProject } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";

import { hoistedTools } from "../tools/hoisted.js";
import { inspectTools } from "../tools/inspect.js";
import {
  assertAftSearchExternalPermission,
  assertExternalDirectoryPermission,
} from "../tools/permissions.js";
import { readingTools } from "../tools/reading.js";
import { safetyTools } from "../tools/safety.js";
import { searchTools } from "../tools/search.js";
import type { PluginContext } from "../types.js";

/**
 * Windows signs in at a server when a program only looks at a path there. A
 * folder in memory stands for the share, written with two leading slashes, and
 * the plugin takes this system for Windows. The path runs through a link whose
 * access time is old: the kernel renews it whenever anything follows the link.
 */
const linuxTest = process.platform === "linux" ? test : test.skip;
const platform = process.platform;
const folders: string[] = [];

afterEach(() => {
  Object.defineProperty(process, "platform", { value: platform });
  for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true });
});

function setUp(outsideProject?: OutsideProject) {
  const share = fs.mkdtempSync("/dev/shm/aft-share-");
  const root = fs.realpathSync(fs.mkdtempSync(join(tmpdir(), "aft-network-share-")));
  folders.push(share, root);
  fs.mkdirSync(join(share, "folder"));
  fs.writeFileSync(join(share, "folder/a.png"), "x");
  fs.symlinkSync(join(share, "folder"), join(share, "link"));
  // Read as the link of a repository, which leads to the share by its text.
  fs.symlinkSync(`/${share}/link`, join(root, "docs"));
  fs.lutimesSync(join(share, "link"), 1e9, 1.1e9);

  const calls: string[] = [];
  const bridge = {
    send: async (command: string) => {
      calls.push(command);
      return { success: false, code: "permission_required", message: "stopped here" };
    },
    toolCall: async (_session: string, name: string) => {
      calls.push(name);
      return { success: false, code: "permission_required", message: "stopped here", text: "" };
    },
  };
  const ctx = {
    config: { file_access: outsideProject ? { outside_project: outsideProject } : undefined },
    client: { lsp: { status: async () => ({ data: [] }) } },
    pool: { getBridge: () => bridge, getActiveBridgeForRoot: () => bridge },
    storageDir: root,
  } as unknown as PluginContext;
  const context = {
    directory: root,
    worktree: root,
    sessionID: root,
    messageID: "message",
    agent: "build",
    abort: new AbortController().signal,
    metadata() {},
    ask: async () => {},
  } as unknown as ToolContext;
  Object.defineProperty(process, "platform", { value: "win32" });
  return {
    ctx,
    context,
    calls,
    outside: `/${share}/link`,
    visited: () => fs.lstatSync(join(share, "link")).atimeMs !== 1e12,
  };
}

describe("a network folder on Windows", () => {
  for (const mode of [undefined, "ask", "allow", "refuse"] as const) {
    linuxTest(`is not looked at by the permission checks (${mode ?? "unset"})`, async () => {
      for (const linked of [false, true]) {
        const { ctx, context, outside, visited } = setUp(mode);
        const folder = linked ? join(context.directory, "docs") : outside;
        for (const target of [folder, `${folder}/a.png`]) {
          for (const kind of ["file", "directory"] as const) {
            await assertExternalDirectoryPermission(ctx, context, target, { kind });
          }
          await assertAftSearchExternalPermission(ctx, context, target);
        }
        expect(visited()).toBe(false);
      }
    });
  }

  linuxTest("is left to the engine by every tool", async () => {
    const calls: [string, (path: string) => Record<string, unknown>][] = [
      ["read", (path) => ({ path: `${path}/a.png` })],
      ["write", (path) => ({ path: `${path}/b.txt`, content: "x" })],
      ["edit", (path) => ({ path: `${path}/a.png`, appendContent: "x" })],
      ["grep", (path) => ({ pattern: "x", path })],
      ["grep", (path) => ({ pattern: "x", path: `docs ${path}` })],
      ["glob", (path) => ({ pattern: "*", path })],
      ["aft_outline", (path) => ({ target: path })],
      ["aft_zoom", (path) => ({ batch: [{ target: `${path}/a.png`, symbols: "a" }] })],
      ["aft_inspect", (path) => ({ scope: path })],
      ["aft_safety", (path) => ({ op: "purge", path })],
      ["aft_safety", (path) => ({ op: "undo", path: `${path}/a.png` })],
      ["aft_delete", (path) => ({ files: [`${path}/a.png`] })],
      ["aft_move", (path) => ({ path: `${path}/a.png`, destination: `${path}/c.png` })],
    ];
    for (const [name, args] of calls) {
      for (const linked of [false, true]) {
        const { ctx, context, calls: sent, outside, visited } = setUp();
        const tools = {
          ...hoistedTools(ctx),
          ...searchTools(ctx),
          ...readingTools(ctx),
          ...inspectTools(ctx),
          ...safetyTools(ctx),
        } as Record<string, { execute: (args: never, context: ToolContext) => Promise<unknown> }>;
        const tool = tools[name];
        expect([name, tool !== undefined]).toEqual([name, true]);
        const given = args(linked ? join(context.directory, "docs") : outside);
        await tool.execute(given as never, context).catch(() => undefined);
        const label = `${name} ${JSON.stringify(given)}`;
        expect([label, visited()]).toEqual([label, false]);
        expect([label, sent.length > 0]).toEqual([label, true]);
      }
    }
  });
});
