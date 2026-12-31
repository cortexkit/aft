import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { DEFAULT_DISABLED_TOOLS, translateConfigDocument } from "@cortexkit/aft-bridge";
import { type ToolDefinition, tool } from "@opencode-ai/plugin";
import { Effect } from "effect";

import type { AftConfig } from "../../src/config.js";
import {
  buildAftToolDefinitions,
  registerAftTools,
  type V2ToolEditor,
} from "../../src/tool-registration.js";
import {
  projectV2Tool,
  providerDefinitionBytes,
  type V2ProviderTool,
  type V2ToolConsumers,
} from "../../src/tools/definitions/v2.js";
import type { PluginContext } from "../../src/types.js";
import { renameV2ToolReferences, v2HostToolName } from "../../src/v2-host-tool-names.js";
import directBase from "./fixtures/v2-direct-base.json";

const ALL_TOOLS_CONFIG: AftConfig = {
  tool_surface: "all",
  hoist_builtin_tools: true,
  backup: { enabled: true },
  bash: true,
  search_index: true,
  semantic_search: true,
};
const LOCATION = {
  directory: "/work/project",
  project: { directory: "/work/project", canonical: "/work/canonical" },
};
const TOOL_NAME = /^[A-Za-z][A-Za-z0-9_-]{0,63}$/;
// V1 byte-identity of the governed artifacts is proven by the committed
// subc_tool_schemas.json drift guard and the surface audit, which compare the
// artifacts against a fresh generation; an in-process registration never
// touches those files, so re-reading them around it would assert nothing.

/**
 * Resolve a profile written with retired keys through the same
 * translation the loaders use, so registration sees a resolved config with a
 * present disabled_tools list, exactly as it does in production.
 */
function resolved(config: AftConfig): AftConfig {
  const doc = structuredClone(config) as Record<string, unknown>;
  translateConfigDocument(doc, "user");
  doc.disabled_tools ??= [...DEFAULT_DISABLED_TOOLS];
  return doc as AftConfig;
}

function stubContext(config: AftConfig = ALL_TOOLS_CONFIG): PluginContext {
  return {
    pool: {
      getBridge: () => {
        throw new Error("tool projection must not start a bridge");
      },
    },
    client: {},
    config,
    hashlineEffective: false,
    storageDir: "/isolated/storage",
  } as never;
}

function sharedDefinitions(config: AftConfig = ALL_TOOLS_CONFIG) {
  const resolvedConfig = resolved(config);
  return buildAftToolDefinitions(stubContext(resolvedConfig), resolvedConfig);
}

async function captureRegistration(config: AftConfig = ALL_TOOLS_CONFIG) {
  const added: V2ProviderTool[] = [];
  const removed: string[] = [];
  let updates = 0;
  let beforeHooks = 0;
  let afterHooks = 0;
  const context = {
    tool: {
      transform: (transform: (editor: V2ToolEditor) => void) =>
        Effect.sync(() => {
          transform({
            add: (definition) => added.push(definition),
            remove: (name) => removed.push(name),
            update: () => {
              updates += 1;
            },
          } as V2ToolEditor);
        }),
      execute: {
        before: () => {
          beforeHooks += 1;
        },
        after: () => {
          afterHooks += 1;
        },
      },
    },
  };

  await Effect.runPromise(
    registerAftTools(context, LOCATION, sharedDefinitions(config)) as Effect.Effect<void>,
  );
  return {
    added: added.filter((definition) => !definition.options.codemode),
    codeMode: added.filter((definition) => definition.options.codemode),
    removed,
    updates,
    beforeHooks,
    afterHooks,
  };
}

function jsonSchema(definition: V2ProviderTool): Record<string, unknown> {
  return tool.schema.toJSONSchema(definition.input, { io: "input" }) as Record<string, unknown>;
}

function canonicalV1Schema(name: string, args: Record<string, unknown>): Record<string, unknown> {
  const schema = tool.schema.toJSONSchema(tool.schema.object(args), { io: "input" }) as Record<
    string,
    unknown
  >;
  const bare = name.startsWith("aft_") ? name.slice(4) : name;
  if (!["read", "write", "edit"].includes(bare)) return schema;
  const properties = schema.properties as Record<string, unknown>;
  if (!("filePath" in properties)) return schema;
  const { filePath, ...rest } = properties;
  return {
    ...schema,
    properties: { path: filePath, ...rest },
    required: (schema.required as string[] | undefined)?.map((key) =>
      key === "filePath" ? "path" : key,
    ),
  };
}

describe("OpenCode V2 tool surface", () => {
  test("keeps every selected AFT definition directly available", async () => {
    const definitions = sharedDefinitions();
    const registration = await captureRegistration();

    expect(registration.added.map((definition) => definition.name)).toEqual(
      Object.keys(definitions).map(v2HostToolName),
    );
    for (const definition of registration.added) {
      expect(definition.name).toMatch(TOOL_NAME);
      expect(definition.options?.codemode).toBe(false);
      const schema = jsonSchema(definition);
      expect(schema.type).toBe("object");
      expect(schema).not.toHaveProperty("anyOf");
      expect(schema).not.toHaveProperty("oneOf");
      expect(schema).not.toHaveProperty("allOf");
    }
  });

  test("pins direct registration bytes including reviewed description changes", async () => {
    const { added } = await captureRegistration();
    // Frozen before the double registration: options and all three provider
    // envelopes include names, descriptions and schemas, including key order.
    expect(directBase.base).toBe("13993538e7901a8157e6c5768dfad0f704776961");
    const hashes = Object.fromEntries(
      added.map((definition) => [
        definition.name,
        createHash("sha256")
          .update(
            JSON.stringify({
              options: definition.options,
              providers: (["openai", "anthropic", "gemini"] as const).map((provider) =>
                providerDefinitionBytes(provider, definition),
              ),
            }),
          )
          .digest("hex"),
      ]),
    );
    expect(hashes).toEqual({
      ...directBase.sha256,
      // Pin reviewed schema and description changes separately from the frozen baseline.
      aft_delete: "e6d741e24ace6a72ce5bb5cea6ff146265244a0e8b832ff251f9357da6a70764",
      aft_inspect: "df2669d92c1bbf5374f93f883c32503ab2c523a031a0fa6b2de6928aeb7e3eb9",
      aft_move: "e703f77fdcc6082fc7768cfb29941241ed594205f64f1ebc68b175e410999040",
      aft_outline: "146c1f853220dfa7f497c8229bad7a1d579fb198539d207d4661ce3adaa840f1",
      aft_search: "1c16d12600c7f01d53d239f56b0793504ff09db3a987a723d77444a4f4a2491d",
      aft_conflicts: "3ece160b5ff9deb3348ba49db83947d783422ebd45af048acf06aa977439ae99",
      bash_status: "ae8005e70bfeeb7f8936d5ee23b291201c01877bf420d5ef90f7c26017bf23c5",
      aft_safety: "c1c55ab829dfbaaaaf9f0a307356307b2704e2efd0eeb903702d93e71fcf9631",
      ast_grep_replace: "54132b956c9fb37e41e5e16f10acf4ee4dc675c921263fa322b222d8144a6844",
      ast_grep_search: "7ccb784841ca0353cc6d6e85c9eb39560c24eef73085200b48b1cac6f94d0280",
      bash_watch: "46a1b962c19591cecce6f6171a9023776fff65796baecd3106eba4dd09e73b27",
      bash_write: "59e629aac7c0c46fd7638ea7b7797d1100568c945fd1af6370aa81c3f51dd908",
      edit: "65952f62413611cd9c3bf92437ba8bf38bb0bd0bb6246285c1dffcb2189f0d69",
      aft_zoom: "eab3bdc374b64c244e144e207d8af9d8e50971b68cdc9bacf6306819a2cb7d71",
      glob: "098f21a9e94659652e72a51dd8d900c886aeb4ca48d3b641bf5934b69d89d836",
      grep: "dc0f6e013fd55d258bb59dc5a258c1d9727b1a854180d4e6a8453f22fe264d4a",
      patch: "39b0b74d7dabf83af8fdc5c59115c09ed907543c38d6fdb04f45eeab457ccbb1",
      read: "04741ad6506b0b54689c046807d55655eb34f600e0c6b80d186137fbd11d86b9",
      shell: "4cdd21b05835ba2c39f100e18fcc09d589c71e446b195c9794746075092750b3",
      write: "edf2a722bb319b97d06975b257182e031f2d25a448cedfdda6a8d8beffa57a86",
    });
  });

  test("local history does not change the offered tool descriptions", async () => {
    const { added } = await captureRegistration();
    const off = await captureRegistration({ ...ALL_TOOLS_CONFIG, backup: { enabled: false } });
    const descriptions = (definitions: V2ProviderTool[]) =>
      Object.fromEntries(definitions.map(({ name, description }) => [name, description]));

    const onDescriptions = descriptions(added);
    expect(descriptions(off.added)).toEqual(onDescriptions);
    for (const name of ["write", "edit", "patch", "aft_delete", "aft_move", "aft_safety"]) {
      expect(onDescriptions[name]).toMatch(/local history (?:is )?off/);
      expect(onDescriptions[name]).not.toContain("backup.enabled");
    }
  });

  test("offers exactly seven read-only copies with shared schemas and handlers", async () => {
    const { added, codeMode } = await captureRegistration();
    const expected = {
      read: "read",
      grep: "grep",
      glob: "glob",
      search: "aft_search",
      outline: "aft_outline",
      zoom: "aft_zoom",
      callgraph: "aft_callgraph",
    };
    expect(codeMode.map((copy) => copy.name).sort()).toEqual(Object.keys(expected).sort());
    const direct = new Map(added.map((definition) => [definition.name, definition]));
    for (const copy of codeMode) {
      const original = direct.get(expected[copy.name as keyof typeof expected])!;
      expect(copy.options).toEqual({
        ...original.options,
        namespace: "aft.code",
        permission: original.name,
        codemode: true,
      });
      expect(copy.execute).toBe(original.execute);
      expect(copy.description).toBe(original.description);
      expect(jsonSchema(copy)).toEqual(jsonSchema(original));
    }
    const names = [...added, ...codeMode].map((definition) =>
      definition.options.namespace
        ? `${String(definition.options.namespace).replaceAll(".", "_")}_${definition.name}`
        : definition.name,
    );
    expect(new Set(names).size).toBe(names.length);
  });

  test("applies identical V1 and V2 config gates to the closed inventory", async () => {
    const profiles: AftConfig[] = [
      ALL_TOOLS_CONFIG,
      {
        tool_surface: "recommended",
        disabled_tools: ["aft_zoom"],
        backup: { enabled: false },
        bash: false,
        search_index: false,
        semantic_search: false,
        inspect: { enabled: false },
      },
      { tool_surface: "minimal", backup: { enabled: true }, bash: false },
    ];

    for (const config of profiles) {
      const definitions = sharedDefinitions(config);
      const { added, codeMode } = await captureRegistration(config);
      expect(added.map((definition) => definition.name)).toEqual(
        Object.keys(definitions).map(v2HostToolName),
      );
      const readOnly = [
        "read",
        "grep",
        "glob",
        "aft_search",
        "aft_outline",
        "aft_zoom",
        "aft_callgraph",
      ];
      expect(codeMode.map((copy) => copy.options.permission).sort()).toEqual(
        Object.keys(definitions)
          .filter((name) => readOnly.includes(name))
          .sort(),
      );
    }
  });

  test("rejects provider-invalid names before registration", () => {
    const definition = Object.values(sharedDefinitions())[0] as ToolDefinition;
    expect(() => projectV2Tool("9invalid", definition, LOCATION)).toThrow("Invalid V2 tool name");
    expect(() => projectV2Tool(`a${"x".repeat(64)}`, definition, LOCATION)).toThrow(
      "Invalid V2 tool name",
    );
  });

  test("projects the same closed inventory and changes only V2 names and path headers", async () => {
    const definitions = sharedDefinitions();
    const { added } = await captureRegistration();
    const projected = new Map(added.map((definition) => [definition.name, definition]));

    // Besides the path header, OpenCode 2 differs only in naming: bash and
    // apply_patch register as shell and patch, and the text that refers to
    // them as tools says so (the rewrite itself is pinned in
    // v2-host-tool-names.test.ts).
    expect([...projected.keys()]).toEqual(Object.keys(definitions).map(v2HostToolName));
    for (const [name, definition] of Object.entries(definitions)) {
      const v2 = projected.get(v2HostToolName(name));
      const description = ["read", "write", "edit"].includes(name)
        ? definition.description.replaceAll("filePath", "path")
        : definition.description;
      expect(v2?.description).toBe(renameV2ToolReferences(description));
      expect(jsonSchema(v2 as V2ProviderTool)).toEqual(
        JSON.parse(
          renameV2ToolReferences(JSON.stringify(canonicalV1Schema(name, definition.args))),
        ),
      );
    }

    const v1Read = tool.schema.toJSONSchema(tool.schema.object(definitions.read.args), {
      io: "input",
    }) as Record<string, unknown>;
    expect(v1Read.properties).toHaveProperty("filePath");
    expect(jsonSchema(projected.get("read") as V2ProviderTool).properties).toHaveProperty("path");
    expect(jsonSchema(projected.get("read") as V2ProviderTool).properties).not.toHaveProperty(
      "filePath",
    );
    expect(projected.get("read")?.options?.permission).toBe("read");
    expect(projected.get("glob")?.options?.permission).toBe("glob");
    expect(projected.get("patch")?.options?.permission).toBe("edit");
    // OpenCode 2 evaluates shell-command rules under `shell`.
    expect(projected.get("shell")?.options?.permission).toBe("shell");
  });

  test("exposes described V2 arguments through Standard JSON Schema without changing validation", async () => {
    const definition: ToolDefinition = {
      description: "Read a filePath",
      args: {
        filePath: tool.schema
          .string()
          .min(1)
          .describe("File to read")
          .meta({
            examples: ["sample.txt"],
          }),
        limit: tool.schema.number().int().positive().optional().describe("Maximum lines"),
      },
      execute: async () => "ok",
    };
    const projected = projectV2Tool("read", definition, LOCATION);
    const input = projected.input;
    const standard = input["~standard"];

    expect(input).toBeInstanceOf(tool.schema.ZodObject);
    expect(standard.version).toBe(1);
    expect(standard.vendor).toBe("zod");
    const schema = standard.jsonSchema.input({ target: "draft-2020-12" });
    expect(schema.$schema).toBe("https://json-schema.org/draft/2020-12/schema");
    expect(schema.properties).toMatchObject({
      path: { type: "string", minLength: 1, description: "File to read", examples: ["sample.txt"] },
      limit: { type: "integer", description: "Maximum lines" },
    });
    expect(schema.properties).not.toHaveProperty("filePath");
    expect(schema.required).toEqual(["path"]);
    expect(schema).not.toHaveProperty("additionalProperties");
    expect(standard.jsonSchema.output({ target: "draft-2020-12" })).toEqual({
      ...schema,
      additionalProperties: false,
    });
    for (const target of ["draft-07", "openapi-3.0", "unsupported"]) {
      expect(() => standard.jsonSchema.input({ target })).toThrow(
        `Unsupported JSON Schema target: ${target}`,
      );
      expect(() => standard.jsonSchema.output({ target })).toThrow(
        `Unsupported JSON Schema target: ${target}`,
      );
    }

    const valid = { path: "sample.txt", limit: 3 };
    expect(input.parse(valid)).toEqual(valid);
    expect(await standard.validate(valid)).toEqual({ value: valid });
    for (const invalid of [{}, { path: "" }, { path: "sample.txt", limit: "3" }]) {
      expect(input.safeParse(invalid).success).toBe(false);
      expect(await standard.validate(invalid)).toHaveProperty("issues");
    }
    expect(definition.args).toHaveProperty("filePath");
    expect(definition.args).not.toHaveProperty("path");

    definition.args.limit = tool.schema.number().int().positive().describe("Required lines");
    const updated = projected.input["~standard"].jsonSchema.input({ target: "draft-2020-12" });
    expect(updated.required).toEqual(["path", "limit"]);
    expect(updated.properties).toHaveProperty("limit.description", "Required lines");
    expect(schema.required).toEqual(["path"]);
  });

  test("maps canonical V2 path input back to the shared executor field", async () => {
    let executedInput: Record<string, unknown> | undefined;
    const definition = sharedDefinitions().read;
    const projected = projectV2Tool(
      "read",
      {
        ...definition,
        execute: async (input) => {
          executedInput = input;
          return "ok";
        },
      },
      LOCATION,
    );

    await Effect.runPromise(
      projected.execute(
        { path: "sample.txt" },
        {
          sessionID: "session",
          messageID: "message",
          id: "call",
          agent: "agent",
          progress: () => Effect.void,
        },
      ),
    );
    expect(executedInput).toMatchObject({ filePath: "sample.txt" });
    expect(executedInput).not.toHaveProperty("path");
  });

  test("rejects permission asks when no evaluator is bound", async () => {
    let executed = false;
    const definition = {
      ...sharedDefinitions().read,
      execute: async (_input: unknown, context: { ask(request: unknown): Promise<void> }) => {
        await context.ask({ permission: "read", patterns: ["sample.txt"], always: ["*"] });
        executed = true;
        return "ok";
      },
    } as ToolDefinition;
    const executionContext = {
      sessionID: "session",
      messageID: "message",
      id: "call",
      agent: "agent",
      progress: () => Effect.void,
    };

    await expect(
      Effect.runPromise(
        projectV2Tool("read", definition, LOCATION).execute(
          { path: "sample.txt" },
          executionContext,
        ),
      ),
    ).rejects.toThrow(
      'The "read" operation was refused because this AFT runtime has no permission evaluator bound, so the host\'s permission rules for it could not be consulted.',
    );
    expect(executed).toBe(false);
  });

  test("keeps provider definition bytes stable without model-aware filtering", () => {
    const definitions = sharedDefinitions();
    const providers = ["openai", "anthropic", "gemini"] as const;
    const turnBytes = (provider: (typeof providers)[number]) =>
      Object.entries(definitions).map(([name, definition]) =>
        providerDefinitionBytes(provider, projectV2Tool(name, definition, LOCATION)),
      );

    for (const provider of providers) {
      const first = turnBytes(provider);
      const second = turnBytes(provider);
      expect(first, `${provider} first turn`).toEqual(second);
      expect(first.length, `${provider} inventory`).toBe(Object.keys(definitions).length);
    }
  });

  test("transform replacement only removes built-ins and never installs execution hooks", async () => {
    const registration = await captureRegistration();

    // apply_patch replaces the host's built-in under the name both use, `patch`.
    expect(registration.removed).toEqual(["read", "write", "edit", "patch"]);
    expect(registration.updates).toBe(0);
    expect(registration.beforeHooks).toBe(0);
    expect(registration.afterHooks).toBe(0);
  });

  test("routes permission and bash execution through the consumer seams", async () => {
    const permissionRequests: unknown[] = [];
    const permissionDefinition = {
      description: "permission probe",
      options: { permission: "read" },
      args: { value: tool.schema.string() },
      execute: async (input, context) => {
        await context.ask({
          permission: "read",
          patterns: [String(input.value)],
          always: ["*"],
          metadata: {},
        });
        return `allowed:${String(input.value)}`;
      },
    } as ToolDefinition & { options: { permission: string } };
    const bashDefinition: ToolDefinition = {
      description: "bash consumer probe",
      args: { command: tool.schema.string() },
      execute: async () => {
        throw new Error("the V1 bash executor must not run when the V2 consumer is installed");
      },
    };
    const executionContext = {
      sessionID: "session-v2",
      messageID: "message-v2",
      agent: "agent-v2",
      progress: () => Effect.succeed(undefined),
    };
    const consumers: V2ToolConsumers = {
      requestPermission: async (request) => {
        permissionRequests.push(request);
      },
      executeBash: async ({ input }) => `host-bash:${String(input.command)}`,
    };

    const permissionTool = projectV2Tool("aft_probe", permissionDefinition, LOCATION, consumers);
    const permissionResult = await Effect.runPromise(
      permissionTool.execute({ value: "src/index.ts" }, executionContext),
    );
    const bashResult = await Effect.runPromise(
      projectV2Tool("bash", bashDefinition, LOCATION, consumers).execute(
        { command: "pwd" },
        executionContext,
      ),
    );

    expect(permissionTool.options).toEqual({ permission: "read", codemode: false });
    expect(permissionRequests).toEqual([
      { permission: "read", patterns: ["src/index.ts"], always: ["*"], metadata: {} },
    ]);
    expect(permissionResult).toEqual({ content: "allowed:src/index.ts" });
    expect(bashResult).toEqual({ content: "host-bash:pwd" });
  });
});
