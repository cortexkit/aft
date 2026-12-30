/// <reference path="../bun-test.d.ts" />
import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import {
  buildSubcRemoteToolSchemasJson,
  buildSubcToolPresets,
  buildSubcToolPresetsJson,
  buildSubcToolSchemas,
  buildSubcToolSchemasJson,
  CONSUMER_ONLY_MARKER,
  SUBC_BARE_TOOL_NAMES,
} from "../subc-tool-schemas.js";

const REPO_ROOT = path.resolve(import.meta.dir, "..", "..", "..", "..");
const SUBC_ASSET_DIR = path.join(REPO_ROOT, "crates", "aft-subc", "src");
const ARTIFACT_PATH = path.join(SUBC_ASSET_DIR, "subc_tool_schemas.json");
const PRESETS_PATH = path.join(SUBC_ASSET_DIR, "subc_tool_presets.json");

const REMOTE_PATH = path.join(SUBC_ASSET_DIR, "subc_tool_remote_schemas.json");
const REMOTE_GUIDANCE =
  "When remote runs are available, put builds and tests on a build server with runon. Only output, the exit code and return_paths files come back, so edit locally first. Keep git, gh, file edits and anything that needs this machine itself (its sandbox, signing, services, prompts or windows) local. Ask for the CPUs and memory the command will actually use.";

const PLACEHOLDER = JSON.stringify({ type: "object" });

describe("subc tool schemas artifact", () => {
  test("edit describes original-file matching and explicit deletion", () => {
    const schema = buildSubcToolSchemas().edit as {
      description: string;
      properties: { edits: { items: { properties: { newString: { description: string } } } } };
    };
    expect(schema.description).toContain(
      "Every edit is matched against the file as it was before the call",
    );
    expect(schema.description).toContain("put `oldString` and `newString` in an item of `edits[]`");
    expect(schema.description).toContain("an empty `newString` deletes it");
    expect(schema.properties.edits.items.properties.newString.description).toContain(
      "Use an empty string to delete the text.",
    );
  });
  test("runner schema checksums match the published bytes on every host OS", () => {
    const checksum = (data: string) => createHash("sha256").update(data).digest("hex");
    const expected = [ARTIFACT_PATH, PRESETS_PATH, REMOTE_PATH].map((file) =>
      checksum(fs.readFileSync(file, "utf8")),
    );
    const platform = process.platform;
    try {
      for (const host of ["linux", "darwin", "win32"]) {
        Object.defineProperty(process, "platform", { value: host });
        const fresh = [
          buildSubcToolSchemasJson(),
          buildSubcToolPresetsJson(),
          buildSubcRemoteToolSchemasJson(),
        ];
        expect(fresh.map(checksum), host).toEqual(expected);
      }
    } finally {
      Object.defineProperty(process, "platform", { value: platform });
    }
  });

  test("bash alone offers the optional escape reason in every shell schema", () => {
    const schemas = [
      buildSubcToolSchemas(),
      buildSubcToolSchemas(true),
      buildSubcToolPresets().worker,
    ];
    for (const schema of schemas) {
      const bash = schema.bash as {
        properties?: Record<string, unknown>;
        required?: string[];
      };
      const powershell = schema.powershell as { properties?: Record<string, unknown> };
      expect(bash.properties?.escape_sandbox).toMatchObject({ type: "string" });
      expect(bash.required ?? []).not.toContain("escape_sandbox");
      expect(powershell.properties?.escape_sandbox).toBeUndefined();
    }
  });

  test("default schemas omit the remote parameter and guidance", () => {
    const schemas = [
      ...Object.values(buildSubcToolSchemas()),
      ...Object.values(buildSubcToolPresets().worker),
      ...Object.values(JSON.parse(fs.readFileSync(ARTIFACT_PATH, "utf8"))),
      ...Object.values(JSON.parse(fs.readFileSync(PRESETS_PATH, "utf8")).worker),
    ] as Array<{ properties?: Record<string, unknown>; description: string }>;
    for (const schema of schemas) {
      expect(schema.properties?.runon).toBeUndefined();
      expect(schema.description).not.toContain("runon");
    }
  });

  test("enabled bash schemas include the remote parameter and guidance", () => {
    const head = buildSubcToolSchemas(true);
    const worker = buildSubcToolPresets(true).worker;
    for (const bash of [head.bash, worker.bash]) {
      expect((bash.properties as Record<string, unknown>).runon).toMatchObject({ type: "string" });
      expect((bash.properties as Record<string, unknown>).runon).toMatchObject({
        description:
          'Run on a remote build server: `linux` (2 vCPUs), or `linux,Nc` for N vCPUs such as `linux,8c`; add ",net" when the command needs the internet, or ",offline" when it surely doesn\'t: an offline job can start on more servers. `windows` runs the command in Git Bash on a Windows build machine (no vCPU or network options). `macos` sends the command to a macOS machine for builds and tests that need macOS (no vCPU or network options). On Linux, add `,Ngb` to ask for N GiB of memory, for example `linux,2c,12gb` for a Rust build. On Windows, every build gets the same machine: use plain `windows`.',
      });
      expect((bash.description as string).split("\n\n")[2]).toBe(REMOTE_GUIDANCE);
    }
    for (const schemas of [head, worker]) {
      for (const [name, schema] of Object.entries(schemas)) {
        if (name !== "bash") expect(schema.description as string).not.toContain("runon");
      }
    }
  });

  test("committed enabled-only artifact matches in-memory generation byte-for-byte", () => {
    expect(buildSubcRemoteToolSchemasJson()).toBe(fs.readFileSync(REMOTE_PATH, "utf8"));
  });

  test("committed artifact matches in-memory generation byte-for-byte", () => {
    const committed = fs.readFileSync(ARTIFACT_PATH, "utf8");
    const fresh = buildSubcToolSchemasJson();
    expect(fresh).toBe(committed);
  });

  test("committed preset artifact matches in-memory generation byte-for-byte", () => {
    expect(buildSubcToolPresetsJson()).toBe(fs.readFileSync(PRESETS_PATH, "utf8"));
  });

  test("runner watch wording describes completion delivery and role-specific durations", () => {
    const presets = JSON.parse(fs.readFileSync(PRESETS_PATH, "utf8")) as Record<
      string,
      Record<string, Record<string, unknown>>
    >;
    expect(Object.keys(presets.worker).sort()).toEqual([
      "bash",
      "bash_status",
      "bash_watch",
      "powershell",
    ]);
    for (const [tool, schema] of Object.entries(presets.worker)) {
      if (tool === "bash_watch") continue;
      // A worker is told that a result reaches it after its turn only for
      // hosts that really wake it.
      const text = JSON.stringify(schema, (_, value) =>
        value?.needs_capability === "awaited-work/v1" ? value.else : value,
      ).toLowerCase();
      for (const phrase of ["completion reminder", "end the turn", "end your turn", "remind you"]) {
        expect(text.includes(phrase), `${tool}: ${phrase}`).toBe(false);
      }
    }
    expect(presets.worker.bash_watch.description).toBe(
      "Wait for a background bash task to exit or print a pattern; a remote job ID works too. Leave out timeoutMs: the watch waits as long as it can, then says the task is still running. When a background task ends, its result reaches you even if you have ended your turn, so you can also end your turn and let it wake you. Don't report a result before the task finishes, and never loop bash_status to wait.",
    );
    expect(presets.head.bash_watch.description).toStartWith(
      "Watch a background bash task; a remote job ID works too. Use a synchronous watch for a short remaining wait. If it returns while the task is still running, do other work or let the completion notice bring the result; don't poll status.",
    );
    expect(presets.worker.bash_watch.properties).toHaveProperty(
      "timeoutMs.description",
      "Optional, in milliseconds. Leave it out unless you want the watch to return sooner.",
    );
    expect(presets.head.bash_watch.properties).toHaveProperty(
      "timeoutMs.description",
      "Optional duration in milliseconds for a synchronous watch. Omit it for the normal short wait. If the watch returns while the task is still running, do remaining independent work or wait for the completion notice.",
    );
  });

  test("all bare names present with object schemas", () => {
    expect(SUBC_BARE_TOOL_NAMES).toHaveLength(22);
    const parsed = JSON.parse(fs.readFileSync(ARTIFACT_PATH, "utf8")) as Record<
      string,
      Record<string, unknown>
    >;
    for (const name of SUBC_BARE_TOOL_NAMES) {
      expect(parsed[name]).toBeDefined();
      expect(parsed[name].type).toBe("object");
      expect(typeof parsed[name].description).toBe("string");
      expect((parsed[name].description as string).length).toBeGreaterThan(0);
    }
    expect(Object.keys(parsed).sort()).toEqual([...SUBC_BARE_TOOL_NAMES].sort());
    expect(parsed.patch.description).toStartWith("Use the `patch` tool to edit files.");
    expect(parsed).not.toHaveProperty("apply_patch");
    expect(parsed).not.toHaveProperty("import");
    expect(parsed).not.toHaveProperty("status");
    // The manifest is shared by trusted and untrusted subc consumers, so it must
    // retain the global gate-off surface and never advertise denied GitHub reads.
    expect(parsed.read.description).not.toContain("issue://NUMBER");
  });

  test("schemas are not bare placeholders", () => {
    const parsed = JSON.parse(fs.readFileSync(ARTIFACT_PATH, "utf8")) as Record<
      string,
      Record<string, unknown>
    >;
    for (const schema of Object.values(parsed)) {
      const serialized = JSON.stringify(schema);
      expect(serialized).not.toBe(PLACEHOLDER);
      const props = schema.properties as Record<string, unknown> | undefined;
      expect(props && Object.keys(props).length).toBeGreaterThan(0);
    }
  });

  test("consumer-set properties carry the consumer-only marker the manifest strips", () => {
    // The Rust manifest removes marked properties before serving the catalog;
    // an unmarked consumer flag would reach models and invite them to set it.
    const parsed = JSON.parse(fs.readFileSync(ARTIFACT_PATH, "utf8")) as Record<
      string,
      { properties?: Record<string, Record<string, unknown>> }
    >;
    const marked: string[] = [];
    for (const [tool, schema] of Object.entries(parsed)) {
      for (const [name, property] of Object.entries(schema.properties ?? {})) {
        const description = typeof property.description === "string" ? property.description : "";
        if (description.includes("Consumer-set")) {
          expect(property[CONSUMER_ONLY_MARKER], `${tool}.${name}`).toBe(true);
        }
        if (property[CONSUMER_ONLY_MARKER] === true) marked.push(`${tool}.${name}`);
      }
    }
    for (const tool of ["bash", "powershell"]) {
      for (const flag of ["foreground_orchestrate", "block_to_completion", "shell"]) {
        expect(marked).toContain(`${tool}.${flag}`);
      }
    }
  });
});
