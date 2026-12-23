/// <reference path="../bun-test.d.ts" />
import { afterAll, describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as os from "node:os";
import * as path from "node:path";
import { pathToFileURL } from "node:url";
import type { ToolDefinition } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";
import { z as aftZod } from "zod";
import type { AftConfig } from "../config.js";
import { buildAftToolDefinitions, registerAftTools } from "../tool-registration.js";
import type { V2ProviderTool } from "../tools/definitions/v2.js";
import type { PluginContext } from "../types.js";

/**
 * zod keeps `.describe()` and `.meta()` text in a registry that belongs to one
 * loaded copy of zod, not in the schema. Whoever converts our arguments with
 * another copy loses the text unless they fetch it through the schemas. These
 * tests hold both OpenCode generations to delivering all of it.
 */

type Zod = typeof tool.schema;
type Args = ToolDefinition["args"];
type Schema = Args[string] & { meta?: () => Json | undefined; description?: string };
type Json = Record<string, unknown>;

/**
 * Loads a separate instance of the zod package that `@opencode-ai/plugin`
 * depends on, the version OpenCode 1 bundles. Importing the same files again
 * would return the cached modules, so the package is copied first.
 */
async function loadHostZod(): Promise<{ hostZod: Zod; remove: () => void }> {
  const fromPlugin = createRequire(Bun.resolveSync("@opencode-ai/plugin", import.meta.dir));
  const source = path.dirname(fs.realpathSync(fromPlugin.resolve("zod/package.json")));
  const copy = fs.mkdtempSync(path.join(os.tmpdir(), "aft-host-zod-"));
  // Only zod 4's ES modules are loaded; the rest is most of the package.
  for (const file of fs.readdirSync(source, { recursive: true, encoding: "utf8" })) {
    if (file !== "index.js" && file !== "package.json" && !/^v4[\\/].*\.js$/.test(file)) continue;
    fs.mkdirSync(path.dirname(path.join(copy, file)), { recursive: true });
    fs.copyFileSync(path.join(source, file), path.join(copy, file));
  }
  const loaded = await import(pathToFileURL(path.join(copy, "index.js")).href);
  return {
    hostZod: loaded.z as Zod,
    remove: () => fs.rmSync(copy, { recursive: true, force: true }),
  };
}

const { hostZod, remove } = await loadHostZod();
afterAll(remove);

function isSchema(value: unknown): value is Schema {
  return typeof value === "object" && value !== null && "_zod" in value;
}

/**
 * The step OpenCode 1.15.1 added to its tool registry
 * (packages/opencode/src/tool/registry.ts): visit every schema below the root
 * and record what its own `meta()` and `description` return.
 */
function hostRegistry(root: unknown) {
  const registry = hostZod.registry<Json>();
  const seen = new Set<unknown>();
  const visit = (value: unknown): void => {
    if (typeof value !== "object" || value === null || seen.has(value)) return;
    seen.add(value);
    if (!isSchema(value)) {
      for (const item of Object.values(value)) visit(item);
      return;
    }
    const metadata = { ...value.meta?.() };
    if (value.description) metadata.description = value.description;
    if (Object.keys(metadata).length > 0) registry.add(value, metadata);
    visit(value._zod.def);
  };
  visit(root);
  return registry;
}

function hostProperties(args: Args, withRegistry: boolean): Record<string, Json> {
  const root = hostZod.object(args);
  const metadata = withRegistry ? hostRegistry(root) : undefined;
  return hostZod.toJSONSchema(root, { io: "input", metadata }).properties as Record<string, Json>;
}

/** What the zod copy that built a schema, and so knows its text, makes of it. */
function builtSchema(schema: Args[string]): Json {
  const { minor, patch } = schema._zod.version;
  const builder = [tool.schema, aftZod as unknown as Zod].find(
    ({ core }) => core.version.minor === minor && core.version.patch === patch,
  );
  if (!builder) throw new Error(`no zod ${minor}.${patch} is loaded`);
  const { $schema: _dialect, ...json } = builder.toJSONSchema(schema, { io: "input" }) as Json;
  return json;
}

function registeredTools(hashline: boolean): Record<string, ToolDefinition> {
  const config = {
    disabled_tools: [],
    edit_mode: hashline ? "hashline" : undefined,
    // Turn on every setting that adds arguments.
    subc: { connection_file: "/configured/daemon.json" },
    remote_exec: { enabled: true },
    secrets: { local: { enabled: true } },
    revision_reads: true,
  } as unknown as AftConfig;
  const tools = buildAftToolDefinitions(
    {
      pool: {},
      client: { lsp: {}, find: {} },
      config,
      hashlineEffective: hashline,
      storageDir: "/isolated/host-argument-descriptions",
    } as unknown as PluginContext,
    config,
  );
  expect(Object.keys(tools).length).toBeGreaterThan(20);
  expect(Object.keys(tools.bash.args)).toEqual(expect.arrayContaining(["runon", "sudo"]));
  expect(tools.read.args).toHaveProperty("ref");
  return tools;
}

for (const hashline of [false, true]) {
  describe(`argument descriptions (hashline=${hashline})`, () => {
    test("OpenCode 1 receives every argument of every tool with its text", () => {
      expect(hostZod.globalRegistry).not.toBe(tool.schema.globalRegistry);
      let described = 0;
      for (const [name, { args }] of Object.entries(registeredTools(hashline))) {
        const received = hostProperties(args, true);
        const bare = hostProperties(args, false);
        expect(Object.keys(received), name).toEqual(Object.keys(args));
        for (const [argument, schema] of Object.entries(args)) {
          const where = `${name}.${argument}`;
          const expected = builtSchema(schema);
          expect(received[argument], where).toEqual(expected);
          if (!expected.description) continue;
          described++;
          // Without the registry step the text is lost, so this really is a
          // foreign copy of zod.
          expect(bare[argument], where).not.toHaveProperty("description");
        }
      }
      expect(described).toBeGreaterThan(80);
    });

    test("OpenCode 2 receives every argument of every tool with its text", () => {
      const definitions = registeredTools(hashline);
      const projected: V2ProviderTool[] = [];
      registerAftTools(
        {
          tool: {
            transform: (register) =>
              register({ add: (definition) => projected.push(definition), remove: () => {} }),
          },
        },
        { directory: "/configured/project" },
        definitions,
      );
      expect(projected.length).toBeGreaterThan(Object.keys(definitions).length);

      let described = 0;
      for (const { name, input, options } of projected) {
        const { properties } = input["~standard"].jsonSchema.input({ target: "draft-2020-12" });
        for (const [argument, schema] of Object.entries(input.shape as Args)) {
          const where = `${options?.namespace ?? ""} ${name}.${argument}`;
          const expected = builtSchema(schema);
          expect((properties as Json)[argument], where).toEqual(expected);
          if (expected.description) described++;
        }
      }
      expect(described).toBeGreaterThan(80);
    });
  });
}
