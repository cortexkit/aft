/// <reference path="../bun-test.d.ts" />
import { afterEach, describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { namesOutsidePath } from "../omp-approval.js";
import { registerHoistedTools, resolvePathArg } from "../tools/hoisted.js";
import {
  executeTool,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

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

function setUp() {
  const share = fs.mkdtempSync("/dev/shm/aft-share-");
  const root = fs.realpathSync(fs.mkdtempSync(join(tmpdir(), "aft-network-share-")));
  folders.push(share, root);
  fs.mkdirSync(join(share, "folder"));
  fs.symlinkSync(join(share, "folder"), join(share, "link"));
  fs.symlinkSync(`/${share}/link`, join(root, "docs"));
  fs.lutimesSync(join(share, "link"), 1e9, 1.1e9);
  Object.defineProperty(process, "platform", { value: "win32" });
  return {
    root,
    paths: [`/${share}/link`, join(root, "docs")],
    visited: () => fs.lstatSync(join(share, "link")).atimeMs !== 1e12,
  };
}

describe("a network folder on Windows", () => {
  linuxTest("is left to the engine by grep", async () => {
    const { root, paths, visited } = setUp();
    const { bridge, calls } = makeMockBridge(() => ({
      success: false,
      code: "permission_required",
      message: "stopped here",
    }));
    const { api, tools } = makeMockApi();
    registerHoistedTools(api, makePluginContext(bridge), {
      hoistRead: true,
      hoistWrite: true,
      hoistEdit: true,
      hoistGrep: true,
      restrictToProjectRoot: false,
    });
    const grep = tools.get("grep");
    if (!grep) throw new Error("grep isn't registered");
    for (const path of paths) {
      for (const given of [path, `docs ${path}`, `${path}/a b`]) {
        const before = calls.length;
        await executeTool(grep, { pattern: "x", path: given }, makeExtContext(root)).catch(
          () => undefined,
        );
        expect([given, visited()]).toEqual([given, false]);
        expect([given, calls.length > before]).toEqual([given, true]);
      }
      expect(await resolvePathArg(root, path)).toBe(path);
      expect(visited()).toBe(false);
    }
  });

  linuxTest("counts as outside the project without a look", () => {
    const { root, paths, visited } = setUp();
    for (const path of [...paths, "docs/a"]) {
      expect([path, namesOutsidePath(root, path)]).toEqual([path, true]);
    }
    expect(visited()).toBe(false);
  });
});
