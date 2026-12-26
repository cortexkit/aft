/// <reference path="../../bun-test.d.ts" />

/**
 * Two projects open in one OpenCode 2 host process, one with hashline edits and
 * one with standard edits, over the one AFT transport pool they share.
 *
 * Boots the real OpenCode 2 server entry for both, registers its real tools
 * with a stand-in host, and runs them against real `aft` processes, so the
 * edit tool a project shows the model and what the engine expects of its calls
 * are compared where they meet.
 */
import { afterEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import {
  type AftTransportFactoryOptions,
  type AftTransportPool,
  acquireBridge,
  createAftTransportPool,
  getBridgeLifecycleTopology,
  releaseBridge,
} from "@cortexkit/aft-bridge";
import { Effect } from "effect";
import { hermeticGitChildEnv } from "../../../../../tests/helpers/git-env.js";
import { isolatedAftEnvironment } from "../../../../aft-bridge/src/test-child-environment.js";
import { makeServerEffect } from "../../entry/server-runtime.mjs";
import type { V2ProviderTool } from "../../tools/definitions/v2.js";
import { prepareBinary } from "./helpers.js";

type EditMode = "hashline" | "default";

const prepared = await prepareBinary();
const packageRoot = resolve(import.meta.dir, "../../..");
const cleanups: Array<() => Promise<void> | void> = [];

afterEach(async () => {
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

function createHost() {
  const scratch = join(packageRoot, "tmp");
  mkdirSync(scratch, { recursive: true });
  const root = realpathSync(mkdtempSync(join(scratch, "v2-edit-mode-")));
  cleanups.push(() => rmSync(root, { recursive: true, force: true }));
  const pools: AftTransportPool[] = [];
  const modes = new Map<string, EditMode>();
  const childEnv = hermeticGitChildEnv(isolatedAftEnvironment(join(root, ".aft-env")));

  const dependencies = {
    loadConfig: (directory: string) => ({
      edit_mode: modes.get(directory),
      disabled_tools: [],
      indexes: { semantic: false },
    }),
    configLoadErrors: () => [],
    configLoadSources: () => [],
    configLoadTexts: () => new Map(),
    deliverLoadNotices: () => {},
    migrateConfigLocations: () => [],
    ensureOnnxRuntime: async () => null,
    resolveStorageRoot: () => join(root, "storage"),
    resolveVersion: () => "0.0.0",
    resolveBinary: async () => prepared.binaryPath as string,
    resolvePoolOptions: () => ({ childEnv, timeoutMs: 20_000 }),
    buildConfigureParams: (directory: string, state: Record<string, unknown>) => ({
      ...state,
      config: [
        {
          tier: "project",
          source: join(directory, ".cortexkit", "aft.jsonc"),
          doc: JSON.stringify({
            edit_mode: modes.get(directory),
            indexes: { trigram: false, semantic: false },
          }),
        },
      ],
    }),
    acquireBridge: (directory: string, options: AftTransportFactoryOptions) =>
      acquireBridge(directory, options, {
        createPool: async (factory) => {
          const pool = await createAftTransportPool(factory);
          pools.push(pool);
          return pool;
        },
      }),
    releaseBridge,
    toolConsumers: () => ({ requestPermission: async () => {} }),
    startLiveConfigReload: () => ({ stop: () => {} }),
    registerRpc: () => Effect.succeed({ dispose: async () => {} }),
    registerPromptHook: () => Effect.void,
    registerToolHooks: () => Effect.void,
    registerWorkflowHints: () => Effect.void,
  };

  /** Open a project the way the host does and keep it open until `close`. */
  async function open(name: string, mode: EditMode) {
    const directory = join(root, name);
    mkdirSync(directory, { recursive: true });
    writeFileSync(join(directory, "notes.txt"), "alpha\nbeta\n");
    modes.set(directory, mode);
    const tools = new Map<string, V2ProviderTool>();
    const context = {
      permission: { assert: () => Effect.void },
      location: { directory, project: { directory, canonical: directory } },
      session: { get: () => Effect.succeed({ location: { directory } }) },
      tool: {
        transform: (register: (editor: unknown) => void) =>
          Effect.sync(() =>
            register({
              add: (tool: V2ProviderTool) => tools.set(tool.name, tool),
              remove: () => {},
            }),
          ),
      },
    };
    let opened = () => {};
    let finish = () => {};
    const ready = new Promise<void>((done) => {
      opened = done;
    });
    const closing = new Promise<void>((done) => {
      finish = done;
    });
    const running = Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          yield* makeServerEffect(dependencies)(context);
          opened();
          yield* Effect.promise(() => closing);
        }),
      ),
    );
    await Promise.race([ready, running]);
    const close = async () => {
      finish();
      await running;
    };
    cleanups.push(close);

    const call = async (tool: string, input: Record<string, unknown>) => {
      const definition = tools.get(tool);
      if (!definition) throw new Error(`${tool} is not registered`);
      const result = await Effect.runPromise(
        definition.execute(input, {
          sessionID: `ses_${name}`,
          messageID: `msg_${crypto.randomUUID()}`,
          id: crypto.randomUUID(),
          agent: "build",
          progress: () => Effect.void,
        }),
      );
      return String(result.content);
    };
    return {
      close,
      call,
      editArguments: () =>
        Object.keys((tools.get("edit") as V2ProviderTool).input.shape as Record<string, unknown>),
      notes: () => readFileSync(join(directory, "notes.txt"), "utf8"),
    };
  }
  return { open, pools };
}

type Project = Awaited<ReturnType<ReturnType<typeof createHost>["open"]>>;

async function expectHashlineEdit(project: Project, from: string, to: string) {
  expect(project.editArguments()).toEqual(["patch"]);
  const read = await project.call("read", { path: "notes.txt" });
  const tag = /^\[[^\]]*\bnotes\.txt#([0-9A-F]{4})\]/.exec(read)?.[1];
  if (!tag) throw new Error(`the read carries no tag for the hashline edit:\n${read}`);
  expect(project.notes()).toStartWith(from);
  // The tool asks the engine for a preflight before it applies the patch.
  await project.call("edit", { patch: `[notes.txt#${tag}]\nPUT 1:\n+${to}` });
  expect(project.notes()).toBe(`${to}\nbeta\n`);
}

async function expectStandardEdit(project: Project, from: string, to: string) {
  expect(project.editArguments()).toContain("edits");
  const read = await project.call("read", { path: "notes.txt" });
  expect(read).toStartWith(`1: ${from}`);
  await project.call("edit", {
    path: "notes.txt",
    edits: [{ oldString: from, newString: to }],
  });
  expect(project.notes()).toBe(`${to}\nbeta\n`);
}

for (const first of ["default", "hashline"] as const) {
  test.skipIf(!prepared.binaryPath)(
    `each project edits its own way when the ${first} one opens first`,
    async () => {
      const host = createHost();
      const order: EditMode[] =
        first === "default" ? ["default", "hashline"] : ["hashline", "default"];
      const projects = new Map<EditMode, Project>();
      for (const mode of order) projects.set(mode, await host.open(`${mode}-project`, mode));
      const hashline = projects.get("hashline") as Project;
      const standard = projects.get("default") as Project;
      const check = {
        hashline: (from: string, to: string) => expectHashlineEdit(hashline, from, to),
        default: (from: string, to: string) => expectStandardEdit(standard, from, to),
      };

      await check[order[0]]("alpha", "one");
      await check[order[1]]("alpha", "one");
      expect(host.pools).toHaveLength(1);
      expect(getBridgeLifecycleTopology().locations).toBe(2);

      // The survivor keeps its way of editing, in the running process and in
      // the one that a call starts after the pool was shut down.
      await (projects.get(order[0]) as Project).close();
      expect(getBridgeLifecycleTopology().locations).toBe(1);
      await check[order[1]]("one", "two");
      await host.pools[0].shutdown();
      await check[order[1]]("two", "three");
      expect(host.pools).toHaveLength(1);
    },
    120_000,
  );
}

test.skipIf(!prepared.binaryPath)(
  "a project reopened with another edit mode keeps its session usable",
  async () => {
    const host = createHost();
    // Another open project keeps the shared pool, and so the reopened
    // project's process, alive in between.
    await host.open("other-project", "default");
    const before = await host.open("project", "default");
    await expectStandardEdit(before, "alpha", "one");
    await before.close();
    const after = await host.open("project", "hashline");
    await expectHashlineEdit(after, "alpha", "two");
    expect(host.pools).toHaveLength(1);
  },
  120_000,
);
