/// <reference path="../bun-test.d.ts" />

/**
 * Live config reload in the OpenCode plugins: an edit to either config file
 * reaches the plugin's own `ctx.config` for the keys it reads per call, and
 * leaves restart-only registration choices as loaded. The revision-read gate
 * also refreshes the optional `ref` argument on already registered tools.
 */

import { afterEach, describe, expect, mock, test } from "bun:test";
import { mkdirSync, mkdtempSync, renameSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { BridgePool } from "@cortexkit/aft-bridge";
import type { ToolContext } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";
import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import {
  getConfigLoadSources,
  getConfigLoadTexts,
  loadAftConfig,
  resolveBashConfig,
} from "../config.js";
import { startOpenCodeLiveConfigReload } from "../config-live-reload.js";
import { createBashWatchTool } from "../tools/bash_watch.js";
import { projectV2Tool } from "../tools/definitions/v2.js";
import { createReadTool } from "../tools/hoisted.js";
import { readingTools } from "../tools/reading.js";
import type { PluginContext } from "../types.js";
import { noopAsk } from "./test-helpers";

const PROJECT_CWD = resolve(import.meta.dir, "../../../..");
const cleanup: (() => void)[] = [];

afterEach(() => {
  for (const fn of cleanup.splice(0).reverse()) fn();
});

/** The project settings file AFT reads while the shared one does not exist. */
const LEGACY_PROJECT_FILE = join(".opencode", "aft.jsonc");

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
  const root = mkdtempSync(join(tmpdir(), "aft-oc-live-config-"));
  const xdg = join(root, "xdg");
  const projectDir = join(root, "project");
  mkdirSync(join(xdg, "cortexkit"), { recursive: true });
  mkdirSync(join(projectDir, ".cortexkit"), { recursive: true });
  const userPath = join(xdg, "cortexkit", "aft.jsonc");
  const projectPath = join(projectDir, ".cortexkit", "aft.jsonc");
  writeFileSync(userPath, user);
  const legacyPath = join(projectDir, LEGACY_PROJECT_FILE);
  if (options.legacyProject) {
    rmSync(join(projectDir, ".cortexkit"), { recursive: true });
    mkdirSync(join(projectDir, ".opencode"));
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

  const bridge = {
    send: async () => ({ success: true, status: "completed", exit_code: 0 }),
  };
  const ctx: PluginContext = {
    pool: { getBridge: () => bridge } as unknown as BridgePool,
    client: {} as PluginContext["client"],
    config: loadAftConfig(projectDir),
    storageDir: join(root, "storage"),
  };
  const notices: string[] = [];
  const reload = startOpenCodeLiveConfigReload({
    directory: projectDir,
    initialSources: [...getConfigLoadSources()],
    initialSourceTexts: Object.fromEntries(getConfigLoadTexts()),
    getConfig: () => ctx.config,
    setConfig: (next) => {
      ctx.config = next;
    },
    notify: (message) => notices.push(message),
    watch: options.watch ?? false,
  });
  cleanup.push(() => reload.stop());
  return { ctx, reload, notices, userPath, projectPath, legacyPath, moveToSharedPath };
}

function sdkContext(): ToolContext {
  return {
    sessionID: "live-config-session",
    messageID: "m",
    agent: "a",
    directory: PROJECT_CWD,
    worktree: PROJECT_CWD,
    abort: new AbortController().signal,
    metadata: () => {},
    ask: noopAsk,
    callID: "c",
  } as ToolContext;
}

describe.serial("OpenCode live config reload", () => {
  test("sandbox.programs follows only top-level user edits and replaces the map live", async () => {
    const f = await fixture(
      '{"sandbox":{"programs":{"docker":"inside","sudo":"inside"}},"harnesses":{"opencode":{"sandbox":{"programs":null}}}}',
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
  test("revision_reads refreshes registered V1 and V2 schemas in both directions", async () => {
    const f = await fixture('{"revision_reads":false}');
    const definitions = { read: createReadTool(f.ctx), ...readingTools(f.ctx) };
    const projected = Object.entries(definitions).map(([name, definition]) =>
      projectV2Tool(name, definition, { directory: PROJECT_CWD }),
    );
    for (const enabled of [true, false]) {
      writeFileSync(f.userPath, JSON.stringify({ revision_reads: enabled }));
      expect(f.reload.reload()?.applied).toContain("revision_reads");
      expect(f.ctx.config.revision_reads).toBe(enabled);
      for (const definition of Object.values(definitions)) {
        expect(Object.hasOwn(definition.args, "ref")).toBe(enabled);
        expect(definition.description.includes("git revision")).toBe(enabled);
      }
      for (const definition of projected) {
        const schema = tool.schema.toJSONSchema(definition.input, { io: "input" }) as {
          properties: Record<string, unknown>;
        };
        expect(Object.hasOwn(schema.properties, "ref")).toBe(enabled);
        expect(definition.description.includes("git revision")).toBe(enabled);
      }
    }
  });
  test("inspect categories and LSP idle minutes follow trusted user edits live", async () => {
    const f = await fixture(
      '{"lsp":{"idle_minutes":60},"inspect":{"categories":{"dead_code":true}}}',
    );
    writeFileSync(
      f.userPath,
      '{"lsp":{"idle_minutes":"never"},"inspect":{"categories":{"dead_code":false}}}',
    );
    const result = f.reload.reload();
    expect(result?.applied).toContain("lsp.idle_shutdown");
    expect(result?.applied).toContain("inspect.categories.dead_code");
    expect(result?.deferred).toEqual([]);
    expect(f.ctx.config.lsp?.idle_shutdown).toBe(false);
    expect(f.ctx.config.inspect?.categories?.dead_code).toBe(false);
  });
  test("a bash_watch cap edit reaches the next call; a restart-only key does not", async () => {
    const f = await fixture('{ "bash": { "watch_sync_max_ms": 120000, "background": true } }');
    const watchTool = createBashWatchTool(f.ctx);
    const beforeMetadata = mock(() => {});
    await expect(
      watchTool.execute(
        { taskId: "t", timeoutMs: 5_000 },
        { ...sdkContext(), metadata: beforeMetadata as never },
      ),
    ).resolves.toContain("task exited");
    expect(
      (beforeMetadata.mock.calls.at(-1)?.[0] as { metadata: { effectiveWaitMs: number } }).metadata
        .effectiveWaitMs,
    ).toBe(5_000);

    writeFileSync(f.userPath, '{ "bash": { "watch_sync_max_ms": 1000, "background": false } }');
    const result = f.reload.reload();

    expect(result?.applied).toEqual(["bash.watch_sync_max_ms"]);
    expect(result?.deferred).toContain("bash.background");
    const afterMetadata = mock(() => {});
    await expect(
      watchTool.execute(
        { taskId: "t", timeoutMs: 5_000 },
        { ...sdkContext(), metadata: afterMetadata as never },
      ),
    ).resolves.toContain("task exited");
    expect(
      (afterMetadata.mock.calls.at(-1)?.[0] as { metadata: { effectiveWaitMs: number } }).metadata
        .effectiveWaitMs,
    ).toBe(1_000);
    // A `background` change is deferred until restart because it changes the
    // bash schema the model sees.
    expect(resolveBashConfig(f.ctx.config).background).toBe(true);
  });

  test("file_access.outside_project follows a user file edit", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "ask" } }');
    writeFileSync(f.userPath, '{ "file_access": { "outside_project": "refuse" } }');
    expect(f.reload.reload()?.applied).toContain("file_access.outside_project");
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
  });

  test("an invalid edit keeps the last valid config and tells the user once", async () => {
    const f = await fixture("{}", '{ "configure_warnings_delivery": "chat" }');
    expect(f.ctx.config.configure_warnings_delivery).toBe("chat");

    writeFileSync(f.projectPath, '{ "configure_warnings_delivery": "toast" ');
    f.reload.reload();
    f.reload.reload();

    expect(f.ctx.config.configure_warnings_delivery).toBe("chat");
    expect(f.notices).toHaveLength(1);
    expect(f.notices[0]).toContain("invalid_config_document");
    expect(f.notices[0]).toContain("keeps using the last valid configuration");
  });

  test("one invalid value keeps the whole last valid config", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "refuse" } }');
    writeFileSync(
      f.userPath,
      '{ "file_access": { "outside_project": "yes" }, "bash": { "watch_sync_max_ms": 1000 } }',
    );
    f.reload.reload();
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
    expect(resolveBashConfig(f.ctx.config).watch_sync_max_ms).toBe(120_000);
    expect(f.notices[0]).toContain("invalid_security_config:file_access");
  });

  test("a deleted user file keeps a security setting", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "refuse" } }');
    unlinkSync(f.userPath);
    f.reload.reload();
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
    expect(f.notices[0]).toContain("was deleted");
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

  test("a project edit cannot turn host fallback on until the next restart", async () => {
    const f = await fixture("{}", '{ "bash": { "host_fallback": false } }');
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
    writeFileSync(f.projectPath, '{ "bash": { "host_fallback": true } }');
    const result = f.reload.reload();
    expect(result?.held).toEqual(["bash.host_fallback"]);
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);

    // A later user-file edit keeps holding it.
    writeFileSync(f.userPath, '{ "bash": { "watch_sync_max_ms": 5000 } }');
    f.reload.reload();
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
  });

  test("a project edit can tighten host fallback", async () => {
    const f = await fixture("{}", '{ "bash": { "host_fallback": true } }');
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(true);
    writeFileSync(f.projectPath, '{ "bash": { "host_fallback": false } }');
    expect(f.reload.reload()?.applied).toEqual(["bash.host_fallback"]);
    expect(resolveBashConfig(f.ctx.config).host_fallback).toBe(false);
  });

  test("the project tier still cannot loosen a user-only key", async () => {
    const f = await fixture('{ "file_access": { "outside_project": "refuse" } }', "{}");
    writeFileSync(f.projectPath, '{ "file_access": { "outside_project": "allow" } }');
    f.reload.reload();
    expect(f.ctx.config.file_access?.outside_project).toBe("refuse");
  });
});
