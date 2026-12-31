import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  DEFAULT_DISABLED_TOOLS,
  sortedUnique,
  translateConfigDocument,
} from "@cortexkit/aft-bridge";
import type {
  ExtensionAPI,
  ToolDefinition as PiToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { tool } from "@opencode-ai/plugin";
import type { AftConfig as PiConfig } from "../../../../packages/pi-plugin/src/config.js";
import {
  registerPiToolSurface,
  resolvePiToolSurface,
} from "../../../../packages/pi-plugin/src/tool-registration.js";
import type { PluginContext as PiContext } from "../../../../packages/pi-plugin/src/types.js";
import type { AftConfig as OpenCodeConfig } from "../config.js";
import { buildSubcToolSchemas } from "../subc-tool-schemas.js";
import {
  buildOpenCodeToolMap,
  openCodeEditSlotSurvives,
  openCodeHashlineDowngrade,
  openCodeHashlineEditRegistered,
  openCodeHashlineEffective,
  openCodeReadSlotSurvives,
} from "../tool-registration.js";
import type { PluginContext as OpenCodeContext } from "../types.js";

type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };
type JsonObject = { [key: string]: JsonValue };

/** Resolve a legacy profile through the same translation the loaders use. */
function resolvedProfile(raw: Record<string, unknown>): Record<string, unknown> {
  const doc = structuredClone(raw);
  translateConfigDocument(doc, "user");
  doc.disabled_tools = sortedUnique(
    (doc.disabled_tools as string[] | undefined) ?? DEFAULT_DISABLED_TOOLS,
  );
  return doc;
}

const legacyProfileConfigs: Record<string, Record<string, unknown>> = {
  "REG-V049-OC-MIN": { tool_surface: "minimal", backup: { enabled: true }, bash: false },
  "REG-V049-OC-REC": {
    tool_surface: "recommended",
    hoist_builtin_tools: true,
    backup: { enabled: true },
    bash: true,
    search_index: true,
    semantic_search: true,
  },
  "REG-V049-OC-ALL": {
    tool_surface: "all",
    hoist_builtin_tools: true,
    backup: { enabled: true },
    bash: true,
    search_index: true,
    semantic_search: true,
  },
  "REG-V049-PI-MIN": { tool_surface: "minimal", backup: { enabled: true }, bash: false },
  "REG-V049-PI-REC": {
    tool_surface: "recommended",
    backup: { enabled: true },
    bash: true,
    search_index: true,
    semantic_search: true,
  },
  "REG-V049-PI-ALL": {
    tool_surface: "all",
    backup: { enabled: true },
    bash: true,
    search_index: true,
    semantic_search: true,
  },
};

const profileConfigs: Record<string, Record<string, unknown>> = Object.fromEntries(
  Object.entries(legacyProfileConfigs).map(([id, raw]) => [id, resolvedProfile(raw)]),
);

function stubContext(config: Record<string, unknown>): OpenCodeContext & PiContext {
  const pool = {
    getBridge: () => {
      throw new Error("surface construction must not touch the bridge");
    },
  };
  return { pool, config, storageDir: "/tmp/aft-registration-parity" } as never;
}

function capturePiTools(config: Record<string, unknown>): Map<string, PiToolDefinition> {
  const tools = new Map<string, PiToolDefinition>();
  const pi = {
    registerTool(definition: PiToolDefinition) {
      tools.set(definition.name, definition);
    },
  } as unknown as ExtensionAPI;
  const ctx = stubContext(config) as PiContext;
  registerPiToolSurface(pi, ctx, resolvePiToolSurface(ctx.config as PiConfig));
  return tools;
}

function openCodeTools(config: Record<string, unknown>): Record<string, unknown> {
  return buildOpenCodeToolMap(stubContext(config) as OpenCodeContext, config as OpenCodeConfig);
}

function sorted(values: Iterable<string>): string[] {
  return [...values].sort();
}

function schemaForOpenCode(definition: { args: Record<string, unknown> }): JsonObject {
  return tool.schema.toJSONSchema(tool.schema.object(definition.args), {
    io: "input",
  }) as JsonObject;
}

function schemaForPi(definition: { parameters?: unknown }): JsonObject {
  return (definition.parameters ?? {}) as JsonObject;
}

function aliasForTool(toolName: string, key: string): string {
  if (key === "filePath") return "path";
  if (key === "toFile") return "toPath";
  if (toolName === "bash_status" && key === "task_id") return "taskId";
  if (toolName === "bash_status" && key === "output_mode") return "outputMode";
  if (toolName === "bash_status" && key === "output_offset") return "outputOffset";
  if (toolName === "bash_status" && key === "stderr_offset") return "stderrOffset";
  if (toolName === "bash_write" && key === "task_id") return "taskId";
  if (toolName === "bash_watch" && key === "task_id") return "taskId";
  if (toolName === "bash_watch" && key === "timeout_ms") return "timeoutMs";
  if (toolName === "bash_watch" && key === "output_mode") return "outputMode";
  if (toolName === "bash_kill" && key === "task_id") return "taskId";
  return key;
}

function canonicalizeSchema(toolName: string, value: unknown): JsonValue {
  if (Array.isArray(value)) {
    const items = value.map((item) => canonicalizeSchema(toolName, item));
    const unique = new Map(items.map((item) => [JSON.stringify(item), item]));
    const values = [...unique.values()];
    const numeric = values.find(
      (item) =>
        typeof item === "object" &&
        item !== null &&
        !Array.isArray(item) &&
        (item as JsonObject).type === "integer",
    );
    if (
      numeric &&
      values.some(
        (item) =>
          item !== numeric &&
          typeof item === "object" &&
          item !== null &&
          !Array.isArray(item) &&
          (item as JsonObject).type === "string",
      )
    ) {
      return [numeric];
    }
    return values.sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
  }
  if (value === null || typeof value !== "object") {
    return value as JsonValue;
  }

  const source = value as Record<string, unknown>;
  const result: JsonObject = {};
  for (const key of Object.keys(source)) {
    if (
      key === "$schema" ||
      key === "description" ||
      key === "title" ||
      key === "default" ||
      (key === "additionalProperties" && source[key] === false)
    )
      continue;
    if (key === "type" && source[key] === "number") {
      result[key] = "integer";
      continue;
    }
    if (key === "anyOf" && Array.isArray(source[key])) {
      const branches = canonicalizeSchema(toolName, source[key]) as JsonValue[];
      if (
        branches.length === 1 &&
        typeof branches[0] === "object" &&
        branches[0] !== null &&
        !Array.isArray(branches[0])
      ) {
        Object.assign(result, branches[0]);
      } else {
        const constants = branches.map((branch) =>
          typeof branch === "object" && branch !== null && !Array.isArray(branch)
            ? (branch as JsonObject).const
            : undefined,
        );
        if (constants.every((constant) => typeof constant === "string")) {
          result.enum = sorted(constants as string[]);
          result.type = "string";
        } else {
          result.anyOf = branches;
        }
      }
      continue;
    }
    if (key === "exclusiveMinimum" && source[key] === 0) {
      result.minimum = 1;
      continue;
    }
    if (key === "properties" && source[key] && typeof source[key] === "object") {
      const properties: JsonObject = {};
      for (const [property, propertySchema] of Object.entries(
        source[key] as Record<string, unknown>,
      )) {
        const canonicalName = aliasForTool(toolName, property);
        const canonicalSchema = canonicalizeSchema(toolName, propertySchema);
        properties[canonicalName] ??= canonicalSchema;
      }
      result[key] = Object.fromEntries(
        Object.entries(properties).sort(([a], [b]) => a.localeCompare(b)),
      );
      continue;
    }
    if (key === "required" && Array.isArray(source[key])) {
      result[key] = sorted(
        (source[key] as unknown[]).map((item) => aliasForTool(toolName, String(item))),
      );
      continue;
    }
    result[key] = canonicalizeSchema(toolName, source[key]);
  }

  const properties = result.properties;
  if (properties && typeof properties === "object" && !Array.isArray(properties)) {
    const bare = toolName.startsWith("aft_") ? toolName.slice(4) : toolName;
    const required = new Set(Array.isArray(result.required) ? (result.required as string[]) : []);
    if (["read", "write", "edit", "callgraph", "move"].includes(bare) && "path" in properties) {
      required.add("path");
    }
    if (required.size > 0) result.required = sorted(required);
  }
  return Object.fromEntries(
    Object.entries(result).sort(([a], [b]) => a.localeCompare(b)),
  ) as JsonObject;
}

function pointer(schema: JsonObject, pointerText: string): JsonObject | undefined {
  const segments = pointerText.split("/").slice(1);
  const visit = (current: unknown, index: number): JsonObject | undefined => {
    if (!current || typeof current !== "object" || Array.isArray(current)) return undefined;
    const object = current as JsonObject;
    const alternatives = object.anyOf;
    if (Array.isArray(alternatives)) {
      for (const alternative of alternatives) {
        const match = visit(alternative, index);
        if (match) return match;
      }
    }
    if (index >= segments.length) return object;
    if (segments[index] === "{index}") return visit(object.items, index + 1);
    const properties = object.properties;
    if (!properties || typeof properties !== "object" || Array.isArray(properties))
      return undefined;
    return visit((properties as JsonObject)[segments[index]], index + 1);
  };
  return visit(schema, 0);
}

describe("v0.49 production registration profiles", () => {
  test("index switches and runtime gates other than bash.background never change the registered set", () => {
    // Descriptions may reflect runtime settings (for example, disabled
    // backups); the set of registered names must not.
    const base = { disabled_tools: [] };
    const gated = {
      disabled_tools: [],
      indexes: { trigram: false, semantic: false, callgraph: false },
      bash: { enabled: false },
      inspect: { enabled: false },
      backup: { enabled: false },
    };
    expect(sorted(capturePiTools(gated).keys())).toEqual(sorted(capturePiTools(base).keys()));
    expect(sorted(Object.keys(openCodeTools(gated)))).toEqual(
      sorted(Object.keys(openCodeTools(base))),
    );
  });

  test("bash.background off removes exactly the four bash companions on both hosts", () => {
    // The companions only inspect, wait on, feed and stop background tasks,
    // so with background off they would be tools with nothing to act on.
    const base = { disabled_tools: [] };
    const foreground = { disabled_tools: [], bash: { background: false } };
    const companions = ["bash_kill", "bash_status", "bash_watch", "bash_write"];
    for (const [on, off] of [
      [new Set(capturePiTools(base).keys()), new Set(capturePiTools(foreground).keys())],
      [new Set(Object.keys(openCodeTools(base))), new Set(Object.keys(openCodeTools(foreground)))],
    ]) {
      expect(sorted([...on].filter((name) => !off.has(name)))).toEqual(companions);
      expect([...off].filter((name) => !on.has(name))).toEqual([]);
    }
  });

  test("legacy hoist_builtin_tools:false leaves host slots native and registers no prefixed names", () => {
    const config = resolvedProfile({ hoist_builtin_tools: false });
    for (const names of [
      new Set(capturePiTools(config).keys()),
      new Set(Object.keys(openCodeTools(config))),
    ]) {
      for (const hostName of ["read", "write", "edit", "apply_patch", "grep", "glob", "bash"]) {
        expect(names.has(hostName), `${hostName} should remain host-native`).toBe(false);
      }
      for (const prefixed of [
        "aft_read",
        "aft_write",
        "aft_edit",
        "aft_grep",
        "aft_glob",
        "aft_bash",
      ]) {
        expect(names.has(prefixed), `${prefixed} must not register`).toBe(false);
      }
      // Companions are independent registrations.
      for (const companion of ["bash_status", "bash_watch", "bash_write", "bash_kill"]) {
        expect(names.has(companion), `${companion} should register`).toBe(true);
      }
    }
  });
});

describe("v0.49 canonical path and subc inventories", () => {
  test("bash_status exposes the same optional positive timeout extension in all schemas", () => {
    const config = { disabled_tools: [] };
    const direct = openCodeTools(config).bash_status as { args: Record<string, unknown> };
    const pi = capturePiTools(config).get("bash_status")!;
    const expected = {
      type: "integer",
      minimum: 1,
      maximum: Number.MAX_SAFE_INTEGER,
      description:
        "Add this many milliseconds to the running task's kill limit. Local commands only; a build-server job's limit is fixed and doesn't count waiting in the queue.",
    };
    for (const schema of [
      schemaForOpenCode(direct),
      schemaForPi(pi),
      buildSubcToolSchemas().bash_status as JsonObject,
    ]) {
      expect(pointer(schema, "/extend_timeout")).toMatchObject(expected);
      expect(schema.required).not.toContain("extend_timeout");
    }
  });

  test("safety limits purge to this computer's undo history in every host", () => {
    const config = { disabled_tools: [] };
    const opencode = openCodeTools(config).aft_safety as { description: string };
    const pi = capturePiTools(config).get("aft_safety")!;
    const subc = buildSubcToolSchemas().safety;
    for (const description of [opencode.description, pi.description, subc.description]) {
      expect(description).toMatch(/purge[^\n]*from this computer's undo history/);
    }
  });
});

describe("hashline edit schema selection", () => {
  test("both hosts expose exactly patch under the surviving edit slot", () => {
    const config = {
      disabled_tools: [],
      edit_mode: "hashline",
    };

    const openCodeContext = stubContext(config) as OpenCodeContext;
    openCodeContext.hashlineEffective = true;
    const openCode = buildOpenCodeToolMap(openCodeContext, config as OpenCodeConfig) as Record<
      string,
      { args: Record<string, unknown> }
    >;
    const openCodeSchema = schemaForOpenCode(openCode.edit);
    expect(Object.keys(openCodeSchema.properties as JsonObject)).toEqual(["patch"]);
    expect(openCodeSchema.required).toEqual(["patch"]);

    const piContext = stubContext(config) as PiContext;
    piContext.hashlineEffective = true;
    const piTools = new Map<string, PiToolDefinition>();
    const pi = {
      registerTool(definition: PiToolDefinition) {
        piTools.set(definition.name, definition);
      },
    } as unknown as ExtensionAPI;
    registerPiToolSurface(pi, piContext, resolvePiToolSurface(config as PiConfig));
    const piSchema = schemaForPi(piTools.get("edit") as PiToolDefinition);
    expect(Object.keys(piSchema.properties as JsonObject)).toEqual(["patch"]);
    expect(piSchema.required).toEqual(["patch"]);
    expect(piSchema.additionalProperties).toBe(false);

    const governed = JSON.parse(
      readFileSync(
        new URL("../../../../crates/aft-engine/src/hashline_edit_schemas.json", import.meta.url),
        "utf8",
      ),
    ) as { arms: { hashline: { schema: JsonObject } } };
    const governedSchema = canonicalizeSchema("edit", governed.arms.hashline.schema);
    expect(canonicalizeSchema("edit", openCodeSchema)).toEqual(governedSchema);
    expect(canonicalizeSchema("edit", piSchema)).toEqual(governedSchema);
  });

  test("a hashline session without the tagged read slot registers the legacy arm", () => {
    // The reported surface: AFT's `read` registration is gone, so OpenCode keeps
    // serving its own untagged read while `edit` survives. Nothing in that
    // session can mint a tag, so the patch arm must not be offered.
    const config = {
      edit_mode: "hashline",
      disabled_tools: ["read"],
    } as const;

    expect(openCodeReadSlotSurvives(config)).toBe(false);
    expect(openCodeHashlineEffective(config)).toBe(false);

    const ctx = stubContext(config) as OpenCodeContext;
    ctx.hashlineEffective = openCodeHashlineEffective(config);
    const tools = buildOpenCodeToolMap(ctx, config as OpenCodeConfig) as Record<
      string,
      { args: Record<string, unknown> }
    >;
    expect(Object.keys(tools)).not.toContain("read");
    const schema = schemaForOpenCode(tools.edit);
    expect(Object.keys(schema.properties as JsonObject)).toContain("filePath");
    expect(Object.keys(schema.properties as JsonObject)).not.toContain("patch");

    const registered = new Set(Object.keys(tools));
    expect(openCodeHashlineEditRegistered(config, registered)).toBe(false);
    expect(openCodeHashlineDowngrade(config, registered)?.code).toBe("hashline_read_disabled");
  });

  test("the default hashline surface keeps both slots and stays on the patch arm", () => {
    const config = {
      disabled_tools: [],
      edit_mode: "hashline",
    } as const;

    const ctx = stubContext(config) as OpenCodeContext;
    ctx.hashlineEffective = openCodeHashlineEffective(config);
    const tools = buildOpenCodeToolMap(ctx, config as OpenCodeConfig) as Record<
      string,
      { args: Record<string, unknown> }
    >;
    const registered = new Set(Object.keys(tools));
    expect(registered.has("read")).toBe(true);
    expect(Object.keys(schemaForOpenCode(tools.edit).properties as JsonObject)).toEqual(["patch"]);
    expect(openCodeHashlineEditRegistered(config, registered)).toBe(true);
    expect(openCodeHashlineDowngrade(config, registered)).toBeNull();
  });

  test("a hashline session missing only the edit slot reports hashline_edit_disabled", () => {
    const config = {
      edit_mode: "hashline",
      disabled_tools: ["edit"],
    } as const;
    const registered = new Set(["read"]);
    expect(openCodeHashlineDowngrade(config, registered)?.code).toBe("hashline_edit_disabled");
    // Read takes precedence when both are disabled.
    expect(
      openCodeHashlineDowngrade({ ...config, disabled_tools: ["edit", "read"] }, new Set())?.code,
    ).toBe("hashline_read_disabled");
  });

  test("default schema stays legacy and final surface controls edit-slot eligibility", () => {
    const legacy = openCodeTools(profileConfigs["REG-V049-OC-REC"]) as Record<
      string,
      { args: Record<string, unknown> }
    >;
    expect(Object.keys(schemaForOpenCode(legacy.edit).properties as JsonObject)).toContain(
      "filePath",
    );
    expect(openCodeEditSlotSurvives({ disabled_tools: [] })).toBe(true);
    const hashlineConfig = {
      disabled_tools: [],
      edit_mode: "hashline",
    } as const;
    expect(openCodeHashlineEffective(hashlineConfig)).toBe(true);
    expect(openCodeHashlineEffective({ ...hashlineConfig, disabled_tools: ["edit"] })).toBe(false);
    expect(
      openCodeEditSlotSurvives({
        edit_mode: "hashline",
        disabled_tools: ["edit"],
      }),
    ).toBe(false);
    // Registration questions refuse a config without a resolved list.
    expect(() => openCodeEditSlotSurvives({ edit_mode: "hashline" })).toThrow(
      "invalid_resolved_config:missing:disabled_tools",
    );
  });
});

describe("truncation contract description parity", () => {
  const TRUNCATION_SENTENCE =
    "When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.";
  const BASH_TRUNCATION_SENTENCE =
    "When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; if that line is absent, the list is complete.";

  test("truncation sentence is byte-identical across both plugins for every shared list tool", () => {
    const opencode = openCodeTools(profileConfigs["REG-V049-OC-ALL"]) as Record<
      string,
      { description?: string }
    >;
    const pi = capturePiTools(profileConfigs["REG-V049-PI-ALL"]);
    const sharedListTools = [
      "aft_callgraph",
      "aft_outline",
      "aft_search",
      "grep",
      "aft_inspect",
      "bash",
    ];

    for (const tool of sharedListTools) {
      const ocDesc = opencode[tool]?.description ?? "";
      const piDesc = (pi.get(tool) as { description?: string } | undefined)?.description ?? "";
      const sentence = tool === "bash" ? BASH_TRUNCATION_SENTENCE : TRUNCATION_SENTENCE;

      const ocSentence = ocDesc.includes(sentence) ? sentence : null;
      const piSentence = piDesc.includes(sentence) ? sentence : null;

      expect(ocSentence, `cross-plugin identity mismatch for ${tool}`).toBe(piSentence);
      expect(ocSentence, `missing truncation sentence in OpenCode ${tool}`).toBe(sentence);
      expect(piSentence, `missing truncation sentence in Pi ${tool}`).toBe(sentence);
    }
  });

  test("truncation sentence appears exactly once per description of every registered surface's tool and in no other tool", () => {
    const opencode = openCodeTools(profileConfigs["REG-V049-OC-ALL"]) as Record<
      string,
      { description?: string }
    >;
    const pi = capturePiTools(profileConfigs["REG-V049-PI-ALL"]);

    const countOccurrences = (text: string, sub: string) => {
      let count = 0;
      let pos = 0;
      while ((pos = text.indexOf(sub, pos)) !== -1) {
        count++;
        pos += sub.length;
      }
      return count;
    };
    const countTruncationSentences = (name: string, description = "") => {
      const standard = countOccurrences(description, TRUNCATION_SENTENCE);
      const bash = countOccurrences(description, BASH_TRUNCATION_SENTENCE);
      if (name === "bash") {
        expect(standard, "bash must not also contain the standard truncation sentence").toBe(0);
        return bash;
      }
      expect(bash, `${name} must not contain the bash truncation sentence`).toBe(0);
      return standard;
    };

    const ocListTools = new Set([
      "aft_callgraph",
      "aft_outline",
      "aft_search",
      "grep",
      "glob",
      "aft_inspect",
      "bash",
    ]);

    for (const [name, def] of Object.entries(opencode)) {
      const occurrences = countTruncationSentences(name, def.description);
      if (ocListTools.has(name)) {
        expect(
          occurrences,
          `OpenCode tool ${name} must contain truncation sentence exactly once`,
        ).toBe(1);
      } else {
        expect(
          occurrences,
          `OpenCode non-list tool ${name} must not contain truncation sentence`,
        ).toBe(0);
      }
    }

    const piListTools = new Set([
      "aft_callgraph",
      "aft_outline",
      "aft_search",
      "grep",
      "aft_inspect",
      "bash",
    ]);

    for (const [name, def] of pi.entries()) {
      const occurrences = countTruncationSentences(name, def.description);
      if (piListTools.has(name)) {
        expect(occurrences, `Pi tool ${name} must contain truncation sentence exactly once`).toBe(
          1,
        );
      } else {
        expect(occurrences, `Pi non-list tool ${name} must not contain truncation sentence`).toBe(
          0,
        );
      }
    }
  });
});

describe("background input guidance parity", () => {
  test("both bash descriptions protect background command inputs", () => {
    const sentence = "Don't change or delete files a background command uses until it finishes.";
    const opencode = openCodeTools(profileConfigs["REG-V049-OC-ALL"]) as Record<
      string,
      { description?: string }
    >;
    const pi = capturePiTools(profileConfigs["REG-V049-PI-ALL"]);
    expect(opencode.bash?.description).toContain(sentence);
    expect((pi.get("bash") as { description?: string })?.description).toContain(sentence);
  });
});
