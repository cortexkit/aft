import { describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  cleanupPiIsolatedEnv,
  createPiIsolatedEnv,
  type PiIsolatedEnv,
  type RpcClient,
  resolvePiPluginDir,
  spawnPiRpc,
  startAimock,
} from "./helpers";

const REFUSE_OUTSIDE_PROJECT = { file_access: { outside_project: "refuse" } };

async function withPiTool(
  toolCall: { name: string; arguments: Record<string, unknown> },
  opts: {
    message: string;
    setup?: (env: PiIsolatedEnv) => Promise<void>;
    onClient?: (client: RpcClient) => void;
    afterTool?: (env: PiIsolatedEnv, toolEnd: Record<string, unknown>) => Promise<void>;
    aftConfigOverrides?: Record<string, unknown>;
  },
) {
  const env = createPiIsolatedEnv();
  const aimock = await startAimock();
  let client: RpcClient | undefined;
  try {
    await opts.setup?.(env);
    aimock.registerToolCallFixture({
      predicate: () => true,
      toolCalls: [toolCall],
      followupText: "Done.",
    });
    const spawned = spawnPiRpc({
      mockProviderURL: aimock.url,
      aftPluginDir: resolvePiPluginDir(),
      configDir: env.configDir,
      workdir: env.workdir,
      aftConfigOverrides: opts.aftConfigOverrides,
    });
    client = spawned.client;
    opts.onClient?.(client);
    expect((await client.sendCommand({ type: "prompt", message: opts.message })).success).toBe(
      true,
    );
    const toolEnd = await client.waitForEvent(
      (event) => event.type === "tool_execution_end" && event.toolName === toolCall.name,
      30_000,
    );
    await opts.afterTool?.(env, toolEnd);
    return toolEnd;
  } finally {
    await client?.close();
    await aimock.close();
    await cleanupPiIsolatedEnv(env);
  }
}

function expectPiRefusal(toolEnd: Record<string, unknown>, path: string) {
  expect(toolEnd.isError).toBe(true);
  expect(toolEnd.result).toMatchObject({
    content: [
      {
        type: "text",
        text: `Blocked: '${path}' is outside the project. This call cannot ask for access.`,
      },
    ],
  });
}

describe("permission matrix (real Pi RPC)", () => {
  test("project-internal edit does not ask for permission", async () => {
    // Pi's contract matches native Pi tools: mutations inside the project
    // root apply without a confirmation prompt. Only external-directory
    // paths involve the outside-project policy.
    let uiRequestSeen = false;
    const toolEnd = await withPiTool(
      {
        name: "edit",
        arguments: { filePath: "inside.txt", oldString: "before", newString: "after" },
      },
      {
        message: "Edit the project file inside.txt.",
        setup: async (env) => writeFile(join(env.workdir, "inside.txt"), "before content\n"),
        onClient: (client) => {
          client.onExtensionUIRequest(() => {
            uiRequestSeen = true;
          });
        },
        afterTool: async (env) => {
          expect(await readFile(join(env.workdir, "inside.txt"), "utf8")).toBe("after content\n");
        },
      },
    );
    expect(toolEnd.isError).toBe(false);
    expect(uiRequestSeen).toBe(false);
    // Compact agent-facing summary — path is no longer echoed in the headline.
    expect(JSON.stringify(toolEnd.result)).toContain("Edited (");
  }, 120_000);

  test("outside-project refuse blocks external edit at the plugin layer without prompting", async () => {
    const outsideDir = await mkdtemp(join(tmpdir(), "aft-pi-rpc-outside-"));
    try {
      const target = join(outsideDir, "confirmed-edit.txt");
      await writeFile(target, "original content\n");
      let uiRequestSeen = false;
      const toolEnd = await withPiTool(
        {
          name: "edit",
          arguments: { filePath: target, oldString: "original", newString: "modified" },
        },
        {
          message: `Edit ${target}.`,
          aftConfigOverrides: REFUSE_OUTSIDE_PROJECT,
          onClient: (client) => {
            client.onExtensionUIRequest((request) => {
              uiRequestSeen = true;
              client.sendExtensionUIResponse({ id: request.id as string, confirmed: true });
            });
          },
        },
      );
      expect(uiRequestSeen).toBe(false);
      expectPiRefusal(toolEnd, target);
      expect(await readFile(target, "utf8")).toBe("original content\n");
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  }, 120_000);

  test("external edit under the Pi RPC default skips the prompt and succeeds", async () => {
    // The Pi default: no plugin-side prompt, Rust accepts external paths.
    // This is the path the v0.31.0 hang fix unblocked — agents calling
    // grep/write/edit on `~/Work/...` no longer get stuck on an
    // unanswerable ui.confirm prompt.
    const outsideDir = await mkdtemp(join(tmpdir(), "aft-pi-rpc-outside-default-"));
    try {
      const target = join(outsideDir, "default-edit.txt");
      await writeFile(target, "original content\n");
      let uiRequestSeen = false;
      const toolEnd = await withPiTool(
        {
          name: "edit",
          arguments: { filePath: target, oldString: "original", newString: "modified" },
        },
        {
          message: `Edit ${target}.`,
          onClient: (client) => {
            client.onExtensionUIRequest(() => {
              uiRequestSeen = true;
            });
          },
        },
      );
      expect(uiRequestSeen).toBe(false);
      expect(toolEnd.isError).toBe(false);
      expect(await readFile(target, "utf8")).toBe("modified content\n");
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  }, 120_000);

  test("outside-project refuse blocks external write without prompting or creating the file", async () => {
    const outsideDir = await mkdtemp(join(tmpdir(), "aft-pi-rpc-outside-"));
    try {
      const target = join(outsideDir, "blocked-write.txt");
      let uiRequestSeen = false;
      const toolEnd = await withPiTool(
        { name: "write", arguments: { filePath: target, content: "new content\n" } },
        {
          message: `Write ${target}.`,
          aftConfigOverrides: REFUSE_OUTSIDE_PROJECT,
          onClient: (client) => {
            client.onExtensionUIRequest(() => {
              uiRequestSeen = true;
            });
          },
        },
      );
      expect(uiRequestSeen).toBe(false);
      expectPiRefusal(toolEnd, target);
      expect(existsSync(target)).toBe(false);
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  }, 120_000);

  test("outside-project refuse blocks external grep without prompting", async () => {
    const outsideDir = await mkdtemp(join(tmpdir(), "aft-pi-rpc-outside-"));
    try {
      await writeFile(join(outsideDir, "search.txt"), "needle\n");
      let uiRequestSeen = false;
      const toolEnd = await withPiTool(
        { name: "grep", arguments: { pattern: "needle", path: outsideDir } },
        {
          message: `Search ${outsideDir}.`,
          aftConfigOverrides: REFUSE_OUTSIDE_PROJECT,
          onClient: (client) => {
            client.onExtensionUIRequest(() => {
              uiRequestSeen = true;
            });
          },
        },
      );
      expect(uiRequestSeen).toBe(false);
      expectPiRefusal(toolEnd, outsideDir);
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  }, 120_000);

  test("a legacy user config blocks external write without prompting during migration", async () => {
    const outsideDir = await mkdtemp(join(tmpdir(), "aft-pi-rpc-outside-"));
    try {
      const target = join(outsideDir, "legacy-blocked-write.txt");
      let uiRequestSeen = false;
      const toolEnd = await withPiTool(
        { name: "write", arguments: { filePath: target, content: "new content\n" } },
        {
          message: `Write ${target}.`,
          aftConfigOverrides: { restrict_to_project_root: true },
          onClient: (client) => {
            client.onExtensionUIRequest(() => {
              uiRequestSeen = true;
            });
          },
          afterTool: async (env) => {
            const config = await readFile(
              join(env.configDir, "config", "cortexkit", "aft.jsonc"),
              "utf8",
            );
            expect(config).not.toContain('"restrict_to_project_root"');
            expect(config).toMatch(/"outside_project"\s*:\s*"refuse"/);
          },
        },
      );
      expect(uiRequestSeen).toBe(false);
      expect(toolEnd.isError).toBe(true);
      // Rust can refuse the first call before Pi has loaded the rewritten setting.
      expect(JSON.stringify(toolEnd.result)).toContain("outside the project");
      expect(existsSync(target)).toBe(false);
    } finally {
      await rm(outsideDir, { recursive: true, force: true });
    }
  }, 120_000);
});
