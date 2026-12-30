/// <reference path="../bun-test.d.ts" />

/**
 * Live config reload in the Pi extension: an edit to either config file
 * reaches `ctx.config`, and the path restriction the hoisted tools enforce
 * follows it even though the tools captured their surface at registration.
 */

import { afterEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, renameSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import {
  AftConfigSchema,
  getConfigLoadSources,
  getConfigLoadTexts,
  loadAftConfig,
  resolveBashConfig,
} from "../config.js";
import { startPiLiveConfigReload } from "../config-live-reload.js";
import {
  refreshPiRevisionReadTools,
  registerPiToolSurface,
  resolvePiToolSurface,
} from "../tool-registration.js";
import {
  executeTool,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

const cleanup: (() => void)[] = [];

afterEach(() => {
  for (const fn of cleanup.splice(0).reverse()) fn();
});

/** The project settings file AFT reads while the shared one does not exist. */
const LEGACY_PROJECT_FILE = join(".pi", "aft.jsonc");

async function waitUntil(condition: () => boolean, what: string): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

async function fixture(
  user: string,
  project?: string,
  options: { legacyProject?: boolean; watch?: boolean } = {},
) {
  const root = mkdtempSync(join(tmpdir(), "aft-pi-live-config-"));
  const xdg = join(root, "xdg");
  const projectDir = join(root, "project");
  mkdirSync(join(xdg, "cortexkit"), { recursive: true });
  mkdirSync(projectDir, { recursive: true });
  mkdirSync(join(projectDir, ".cortexkit"), { recursive: true });
  const userPath = join(xdg, "cortexkit", "aft.jsonc");
  const projectPath = join(projectDir, ".cortexkit", "aft.jsonc");
  writeFileSync(userPath, user);
  const legacyPath = join(projectDir, LEGACY_PROJECT_FILE);
  if (options.legacyProject) {
    rmSync(join(projectDir, ".cortexkit"), { recursive: true });
    mkdirSync(join(projectDir, ".pi"));
  }
  if (project !== undefined) {
    writeFileSync(options.legacyProject ? legacyPath : projectPath, project);
  }
  /** Move the project settings file from its old path to the shared one. */
  const moveToSharedPath = () => {
    mkdirSync(join(projectDir, ".cortexkit"));
    renameSync(legacyPath, projectPath);
  };
  const releaseEnv = await acquireEnv({ HOME: join(root, "home"), XDG_CONFIG_HOME: xdg });
  cleanup.push(() => rmSync(root, { recursive: true, force: true }));
  cleanup.push(releaseEnv);
  const { bridge, calls } = makeMockBridge(() => ({ success: true, text: "ok" }));
  const ctx = makePluginContext(bridge, { config: loadAftConfig(projectDir) });
  const { api, tools } = makeMockApi();
  const surface = resolvePiToolSurface(ctx.config);
  registerPiToolSurface(api, ctx, surface);
  const notices: string[] = [];
  const reload = startPiLiveConfigReload({
    directory: projectDir,
    initialSources: [...getConfigLoadSources()],
    initialSourceTexts: Object.fromEntries(getConfigLoadTexts()),
    getConfig: () => ctx.config,
    setConfig: (next) => {
      ctx.config = next;
    },
    notify: (message) => notices.push(message),
    watch: options.watch ?? false,
    refreshRevisionReadTools: () => refreshPiRevisionReadTools(api, ctx, surface),
  });
  cleanup.push(() => reload.stop());
  return {
    root,
    projectDir,
    projectPath,
    legacyPath,
    moveToSharedPath,
    userPath,
    ctx,
    reload,
    notices,
    calls,
    tools,
  };
}

describe.serial("Pi live config reload", () => {
  test("sandbox.programs follows only top-level user edits and replaces the map live", async () => {
    const f = await fixture(
      '{"sandbox":{"programs":{"docker":"inside","sudo":"inside"}},"harnesses":{"pi":{"sandbox":{"programs":null}}}}',
      '{"sandbox":{"programs":{"docker":"ask","project-tool":"ask"},"profile":{"worker":"strict"}}}',
    );
    const original = { docker: "inside" };
    expect(f.ctx.config.sandbox?.programs).toEqual(original);
    expect(f.ctx.config.sandbox?.profile?.worker).toBe("strict");

    writeFileSync(
      f.projectPath,
      '{"sandbox":{"programs":{"bad/name":"invalid"},"profile":{"worker":"strict"}}}',
    );
    expect(f.reload.reload()?.applied).toEqual([]);
    expect(f.ctx.config.sandbox?.programs).toEqual(original);
    expect(f.notices).toEqual([]);

    writeFileSync(f.userPath, '{"sandbox":{"programs":{"docker":"allow"}}}');
    f.reload.reload();
    expect(f.notices).toHaveLength(1);
    expect(f.notices[0]).toContain("invalid_security_config:sandbox");
    expect(f.ctx.config.sandbox?.programs).toEqual(original);

    writeFileSync(f.userPath, '{"sandbox":{"programs":{"docker":"ask","new-tool":"ask"}}}');
    expect(f.reload.reload()?.applied).toEqual(["sandbox.programs"]);
    expect(f.ctx.config.sandbox?.programs).toEqual({ docker: "ask", "new-tool": "ask" });

    writeFileSync(f.userPath, "{}");
    const reset = f.reload.reload();
    expect(reset?.applied).toEqual(["sandbox.programs"]);
    expect(reset?.deferred).toEqual([]);
    expect(f.ctx.config.sandbox?.programs).toBeUndefined();
    expect(f.ctx.config.sandbox?.profile?.worker).toBe("strict");
  });

  test("malformed hardening reload preserves the whole last-good candidate", async () => {
    const f = await fixture(
      '{"sandbox":{"profile":{"worker":"strict"},"read_deny":["private"]},"bash":{"watch_sync_max_ms":120000}}',
    );
    writeFileSync(
      f.userPath,
      '{"sandbox":{"profile":{"worker":5}},"bash":{"watch_sync_max_ms":1000}}',
    );
    f.reload.reload();
    expect(f.ctx.config.sandbox?.profile?.worker).toBe("strict");
    expect(f.ctx.config.sandbox?.read_deny).toEqual(["private"]);
    expect(resolveBashConfig(f.ctx.config).watch_sync_max_ms).toBe(120000);
    expect(f.notices[0]).toContain("invalid_security_config:sandbox");
  });
  test("refreshed read schemas retain later live path restrictions", async () => {
    const f = await fixture('{"revision_reads":false,"file_access":{"outside_project":"ask"}}');
    writeFileSync(f.userPath, '{"revision_reads":true,"file_access":{"outside_project":"ask"}}');
    f.reload.reload();
    const refreshed = f.tools.get("read")!;
    writeFileSync(f.userPath, '{"revision_reads":true,"file_access":{"outside_project":"refuse"}}');
    f.reload.reload();
    await expect(
      executeTool(refreshed, { path: join(f.root, "outside.txt") }, makeExtContext(f.projectDir)),
    ).rejects.toThrow("is outside the project. This call cannot ask for access.");
  });
  test("revision_reads replaces captured host schemas in both directions", async () => {
    const f = await fixture('{"revision_reads":false}');
    for (const enabled of [true, false]) {
      const previous = f.tools.get("read");
      writeFileSync(f.userPath, JSON.stringify({ revision_reads: enabled }));
      expect(f.reload.reload()?.applied).toContain("revision_reads");
      expect(f.ctx.config.revision_reads).toBe(enabled);
      expect(f.tools.get("read")).not.toBe(previous);
      for (const name of ["read", "aft_outline", "aft_zoom"]) {
        const definition = f.tools.get(name)!;
        const schema = definition.parameters as { properties: Record<string, unknown> };
        expect(Object.hasOwn(schema.properties, "ref")).toBe(enabled);
        expect(definition.description.includes("git revision")).toBe(enabled);
      }
    }
  });
  test("an outside_project edit reaches the registered hoisted tools", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "ask" } }');
    const outside = join(f.root, "elsewhere", "file.txt");
    const write = () =>
      executeTool(
        f.tools.get("write")!,
        { path: outside, content: "x" },
        makeExtContext(f.projectDir),
      );

    await expect(write()).resolves.toBeDefined();

    writeFileSync(f.userPath, '{ "file_access": { "outside_project": "refuse" } }');
    expect(f.reload.reload()?.applied).toEqual(["file_access.outside_project"]);

    await expect(write()).rejects.toThrow(
      `Blocked: '${outside}' is outside the project. This call cannot ask for access.`,
    );
  });

  test("a bash wait setting applies live and a restart-only one does not", async () => {
    const f = await fixture('{ "bash": { "foreground_wait_window_ms": 20000, "compress": true } }');
    writeFileSync(
      f.userPath,
      '{ "bash": { "foreground_wait_window_ms": 30000, "compress": false } }',
    );
    const result = f.reload.reload();
    expect(result?.applied).toEqual(["bash.foreground_wait_window_ms"]);
    const bash = resolveBashConfig(f.ctx.config);
    expect(bash.foreground_wait_window_ms).toBe(30_000);
    expect(bash.compress).toBe(true);
  });

  test("edits keep applying while the project file moves to the shared path", async () => {
    const f = await fixture("{}", '{ "bash": { "watch_sync_max_ms": 2000 } }', {
      legacyProject: true,
      watch: true,
    });
    const watchMs = () => resolveBashConfig(f.ctx.config).watch_sync_max_ms;
    expect(watchMs()).toBe(2_000);

    writeFileSync(f.legacyPath, '{ "bash": { "watch_sync_max_ms": 3000 } }');
    await waitUntil(() => watchMs() === 3_000, "the edit in place");

    f.moveToSharedPath();
    writeFileSync(f.userPath, '{ "revision_reads": true }');
    await waitUntil(() => f.ctx.config.revision_reads === true, "the user edit after the move");
    expect(watchMs()).toBe(3_000);

    writeFileSync(f.projectPath, '{ "bash": { "watch_sync_max_ms": 4000 } }');
    await waitUntil(() => watchMs() === 4_000, "the edit at the shared path");
    expect(f.notices).toEqual([]);

    // Losing the user file is still an error, not an empty config.
    unlinkSync(f.userPath);
    await waitUntil(() => f.notices.length > 0, "the deleted user file");
    expect(f.notices[0]).toContain(`${f.userPath} was deleted`);
    expect(f.ctx.config.revision_reads).toBe(true);
  }, 90_000);

  test("moving the project file unchanged changes nothing and reports nothing", async () => {
    const f = await fixture("{}", '{ "bash": { "host_fallback": true } }', {
      legacyProject: true,
    });
    f.moveToSharedPath();
    expect(f.reload.reload()).toMatchObject({ applied: [], held: [] });
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(true);
    expect(f.notices).toEqual([]);
  });

  test("a project file cannot loosen host fallback in place, by moving, or after", async () => {
    const f = await fixture("{}", '{ "bash": { "host_fallback": false } }', {
      legacyProject: true,
    });
    const hostFallback = () => resolveBashConfig(f.ctx.config).host_fallback;

    writeFileSync(f.legacyPath, '{ "bash": { "host_fallback": true } }');
    expect(f.reload.reload()?.held).toEqual(["bash.host_fallback"]);
    expect(hostFallback()).toBe(false);

    f.moveToSharedPath();
    expect(f.reload.reload()?.held).toEqual(["bash.host_fallback"]);
    expect(hostFallback()).toBe(false);

    writeFileSync(f.userPath, '{ "revision_reads": true }');
    const result = f.reload.reload();
    expect(result?.applied).toEqual(["revision_reads"]);
    expect(result?.held).toEqual(["bash.host_fallback"]);
    expect(hostFallback()).toBe(false);
  });

  test("deleting a project file applies ordinary settings and holds security loosening", async () => {
    const project = '{ "bash": { "host_fallback": false, "watch_sync_max_ms": 1000 } }';
    const f = await fixture(
      '{ "bash": { "host_fallback": true, "watch_sync_max_ms": 120000 } }',
      project,
    );
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
    expect(resolveBashConfig(f.ctx.config).watch_sync_max_ms).toBe(1000);
    unlinkSync(f.projectPath);

    const deleted = f.reload.reload();

    expect(deleted?.held).toEqual(["bash.host_fallback"]);
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
    expect(resolveBashConfig(f.ctx.config).watch_sync_max_ms).toBe(120000);
    expect(f.notices).toEqual([]);

    writeFileSync(f.projectPath, project);
    const restored = f.reload.reload();
    expect(restored?.held).toEqual([]);
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
    expect(resolveBashConfig(f.ctx.config).watch_sync_max_ms).toBe(1000);
  });

  test("an invalid edit keeps the last valid config", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "refuse" } }');
    writeFileSync(f.userPath, '{ "file_access": { "outside_project": "yes" } }');
    f.reload.reload();
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
    expect(f.notices).toHaveLength(1);
  });

  test("only the user can set outside_project", async () => {
    const f = await fixture(
      '{"file_access":{"outside_project":"refuse"}}',
      '{"file_access":{"outside_project":"ask_to_change"},"harnesses":{"pi":{"file_access":{"outside_project":"ask"},"format_on_edit":false}}}',
    );
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
    expect(f.ctx.config.format_on_edit).toBe(false);
  });

  test("the Pi schema accepts outside_project values, not the retired key", () => {
    for (const outside_project of ["allow", "ask_to_change", "ask", "refuse"]) {
      const file_access = { outside_project };
      expect(AftConfigSchema.safeParse({ file_access }).success).toBe(true);
      expect(AftConfigSchema.safeParse({ harnesses: { pi: { file_access } } }).success).toBe(true);
    }
    expect(AftConfigSchema.safeParse({ restrict_to_project_root: true }).success).toBe(false);
    expect(
      AftConfigSchema.safeParse({ harnesses: { pi: { restrict_to_project_root: true } } }).success,
    ).toBe(false);
  });
});
