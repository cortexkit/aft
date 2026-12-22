/// <reference path="../../bun-test.d.ts" />

import { afterEach, beforeAll, describe, expect, test } from "bun:test";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import type { ToolContext } from "@opencode-ai/plugin";
import { Effect } from "effect";
import { projectV2Tool } from "../../tools/definitions/v2.js";
import { hoistedTools } from "../../tools/hoisted.js";
import type { PluginContext } from "../../types.js";
import { noopAsk, toolResultText } from "../test-helpers";
import {
  BIOME_TS_EXCLUDED_PRESET,
  BIOME_TS_PRESET,
  createFormatHarness,
  type FakeFormatterShim,
  type FormatPreset,
} from "./format-helpers.js";
import {
  cleanupHarnesses,
  type E2EHarness,
  type PreparedBinary,
  prepareBinary,
} from "./helpers.js";

const initialBinary = await prepareBinary();
const maybeDescribe = describe.skipIf(!initialBinary.binaryPath);

const BASE_TS = `export function foo(a: number, b: number) {
  return a + b;
}

export const alpha = 1;
export const beta = 1;
`;

function createMockClient(): any {
  return {
    lsp: { status: async () => ({ data: [] }) },
    find: { symbols: async () => ({ data: [] }) },
  };
}

function createPluginContext(pool: PluginContext["pool"], storageDir: string): PluginContext {
  return { pool, client: createMockClient(), config: {} as PluginContext["config"], storageDir };
}

function createSdkContext(directory: string): ToolContext {
  return {
    sessionID: "format-on-edit-edit-e2e",
    messageID: "format-on-edit-edit-message",
    agent: "test",
    directory,
    worktree: directory,
    abort: new AbortController().signal,
    metadata: () => {},
    ask: noopAsk,
  };
}

function formatterPreset(tool: string): FormatPreset {
  return { configFiles: [], explicitFormatter: { typescript: tool, rust: tool } };
}

function countingTsShim(name = "biome"): FakeFormatterShim {
  return {
    name,
    script: `#!/bin/sh
for file; do file="\${file#--stdin-file-path=}"; done
dir="$(dirname "$file")"
echo "$file" >> "$dir/formatter-count.log"
python3 -c '
import re, sys
s=sys.stdin.read().rstrip("\\n")+"\\n"
s=re.sub(r"export\\s+const\\s+(\\w+)\\s*=\\s*([^;\\n]+);?", r"export const \\1 = \\2;", s)
s=s.replace("return a+b;", "return a + b;")
s=s.replace("function foo( a:number,b:number )", "function foo(a: number, b: number)")
sys.stdout.write(s)
'
exit 0
`,
  };
}

maybeDescribe("e2e format_on_edit edit tool", () => {
  let preparedBinary: PreparedBinary = initialBinary;
  const harnesses: E2EHarness[] = [];

  beforeAll(async () => {
    preparedBinary = await prepareBinary();
  });

  afterEach(async () => {
    await Promise.allSettled(
      harnesses.splice(0, harnesses.length).map((harness) => harness.cleanup()),
    );
  });

  async function formatHarness(preset: FormatPreset, shims: FakeFormatterShim[] = []) {
    const h = await createFormatHarness(preparedBinary, preset, shims);
    harnesses.push(h);
    return h;
  }

  async function seedFile(filePath: string, content = BASE_TS) {
    await mkdir(filePath.slice(0, filePath.lastIndexOf("/")), { recursive: true });
    await writeFile(filePath, content, "utf8");
  }

  function editTool(h: E2EHarness) {
    let data: Record<string, unknown> | undefined;
    const pool = {
      getBridge: () => ({
        send: async (command: string, params: Record<string, unknown>) => {
          const response = await h.bridge.send(command, params);
          data = response;
          return response;
        },
        toolCall: async (
          sessionID: string | undefined,
          name: string,
          rawArgs: Record<string, unknown> = {},
          options?: Record<string, unknown>,
        ) => {
          const response = await h.bridge.toolCall(sessionID, name, rawArgs, options);
          if (options?.preview !== true) data = response;
          return response;
        },
      }),
    } as unknown as PluginContext["pool"];
    const tools = hoistedTools(createPluginContext(pool, h.path(".storage")));
    return {
      execute: async (args: Record<string, unknown>) => {
        const output = toolResultText(await tools.edit.execute(args, createSdkContext(h.tempDir)));
        if (!data) throw new Error("edit response was not captured");
        return { output, data };
      },
    };
  }

  function expectEditOutcome(
    output: string,
    data: Record<string, unknown>,
    formatted: boolean,
    reason?: string,
  ) {
    expect(data.formatted).toBe(formatted);
    if (reason) expect(data.format_skipped_reason).toBe(reason);
    else expect(data.format_skipped_reason).toBeUndefined();
    if (formatted) expect(output).toMatch(/Auto-formatted/);
    else expect(output).not.toMatch(/Auto-formatted/);
  }

  test("edit oldString/newString triggers formatter", async () => {
    const h = await formatHarness(BIOME_TS_PRESET);
    const filePath = h.path("src", "one.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      oldString: "return a + b;",
      newString: "return a+b;",
    });

    expect(await readFile(filePath, "utf8")).toContain("return a + b;");
    expectEditOutcome(output, data, true);
  });

  test("edit replaceAll triggers formatter once per file", async () => {
    const h = await formatHarness(formatterPreset("biome"), [countingTsShim()]);
    const filePath = h.path("src", "replace-all.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      oldString: "= 1;",
      newString: "=    2",
      replaceAll: true,
    });

    expect(await readFile(filePath, "utf8")).toContain("export const alpha = 2;");
    expect(
      (await readFile(h.path("src", "formatter-count.log"), "utf8")).trim().split("\n"),
    ).toHaveLength(1);
    expectEditOutcome(output, data, true);
  });

  test("edit on already-formatted file with formatted replacement", async () => {
    const h = await formatHarness(BIOME_TS_PRESET);
    const filePath = h.path("src", "formatted.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      oldString: "alpha",
      newString: "gamma",
    });

    expect(await readFile(filePath, "utf8")).toContain("export const gamma = 1;");
    expectEditOutcome(output, data, true);
  });

  test("edit appendContent triggers formatter", async () => {
    const h = await formatHarness(BIOME_TS_PRESET);
    const filePath = h.path("src", "append.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      appendContent: "export   const z=3\n",
    });

    // Bug #4 fix (v0.18.3): append now runs through auto_format like
    // write/edit do. Biome reformats `export   const z=3` to
    // `export const z = 3;` and the response carries `formatted: true`.
    // Before the fix, append hardcoded `formatted: false, format_skipped_reason: None`
    // and the messy text landed verbatim.
    const finalContent = await readFile(filePath, "utf8");
    expect(finalContent).toContain("export const z = 3;");
    expect(finalContent).not.toContain("export   const z=3");
    expect(data.formatted).toBe(true);
    expect(data.format_skipped_reason).toBeUndefined();
    // The edit tool returns the server's summary text, which contains the
    // auto-formatting note indicated by the raw response's `formatted` field.
    expect(output).toContain("Auto-formatted.");
  });

  test("edit symbol replace triggers formatter", async () => {
    const h = await formatHarness(BIOME_TS_PRESET);
    const filePath = h.path("src", "symbol.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      symbol: "foo",
      content: "function foo( a:number,b:number ){return a+b;}",
    });

    expect(await readFile(filePath, "utf8")).toContain("return a + b;");
    expectEditOutcome(output, data, true);
  });

  test("edit edits[] (batch) — single file", async () => {
    const h = await formatHarness(formatterPreset("biome"), [countingTsShim()]);
    const filePath = h.path("src", "batch.ts");
    await seedFile(filePath);

    const { data } = await editTool(h).execute({
      filePath,
      edits: [
        { oldString: "alpha = 1", newString: "alpha=  2" },
        { oldString: "beta = 1", newString: "beta=  3" },
      ],
    });

    expect(await readFile(filePath, "utf8")).toContain("export const alpha = 2;");
    expect(
      (await readFile(h.path("src", "formatter-count.log"), "utf8")).trim().split("\n"),
    ).toHaveLength(1);
    expect(data.formatted).toBe(true);
  });

  test("edit on file outside formatter scope", async () => {
    const h = await formatHarness(BIOME_TS_EXCLUDED_PRESET);
    const filePath = h.path("scratch", "foo.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      oldString: "alpha",
      newString: "gamma",
    });

    expect(await readFile(filePath, "utf8")).toContain("export const gamma = 1;");
    expectEditOutcome(output, data, false, "formatter_excluded_path");
  });

  test("edit with line range", async () => {
    const h = await formatHarness(BIOME_TS_PRESET);
    const filePath = h.path("src", "line-range.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      edits: [{ startLine: 5, endLine: 5, content: "export   const alpha=  2" }],
    });

    expect(await readFile(filePath, "utf8")).toContain("export const alpha = 2;");
    expectEditOutcome(output, data, true);
  });

  test("edit with formatter_excluded_path response — agent-facing output", async () => {
    const h = await formatHarness(BIOME_TS_EXCLUDED_PRESET);
    const filePath = h.path("scratch", "agent.ts");
    await seedFile(filePath);

    const { output, data } = await editTool(h).execute({
      filePath,
      oldString: "alpha",
      newString: "delta",
    });

    expect(data.format_skipped_reason).toBe("formatter_excluded_path");
    expect(output).not.toContain("Auto-formatted.");
  });
});

const NEWER_VERSION_SESSION = "ses_format_newer_version";
const NEWER_VERSION_NOTICE =
  "The file changed before it could be formatted, so the newer version was kept. Read it before editing it again.";
const THEIRS = "export const typedByThePerson = true;\n";

/** Someone saves their own version of the file while the formatter runs. */
const savingFormatter: FakeFormatterShim = {
  name: "biome",
  script: `#!/bin/sh
for file; do file="\${file#--stdin-file-path=}"; done
cat > /dev/null
printf 'export const typedByThePerson = true;\\n' > "$file"
printf 'export const formatted = 1;\\n'
`,
};

describe.skipIf(!initialBinary.binaryPath)("replies when a newer version was kept", () => {
  const harnesses: E2EHarness[] = [];
  afterEach(async () => cleanupHarnesses(harnesses));

  for (const host of ["V1", "V2"] as const) {
    test(`${host} write, edit, append and patch say so once`, async () => {
      const h = await createFormatHarness(
        initialBinary,
        { configFiles: [], explicitFormatter: { typescript: "biome" } },
        [savingFormatter],
      );
      harnesses.push(h);
      const tools = hoistedTools({
        pool: { getBridge: () => h.bridge, toolCall: h.bridge.toolCall.bind(h.bridge) },
        client: {},
        config: {},
        storageDir: h.path(".storage"),
      } as unknown as PluginContext);
      const run = async (name: string, args: Record<string, unknown>): Promise<string> => {
        if (host === "V1") {
          return JSON.stringify(
            await tools[name].execute(args, {
              directory: h.tempDir,
              worktree: h.tempDir,
              sessionID: NEWER_VERSION_SESSION,
              messageID: "msg_newer_version",
              agent: "build",
              abort: new AbortController().signal,
              metadata: () => {},
              ask: noopAsk,
            } as ToolContext),
          );
        }
        const { filePath, ...rest } = args;
        const projected = projectV2Tool(
          name,
          tools[name],
          { directory: h.tempDir },
          { requestPermission: async () => {} },
        );
        const value = await Effect.runPromise(
          projected.execute(filePath === undefined ? rest : { path: filePath, ...rest }, {
            sessionID: NEWER_VERSION_SESSION,
            messageID: "msg_newer_version",
            id: `call_${name}`,
            agent: "build",
            progress: () => Effect.void,
          }),
        );
        return JSON.stringify(value);
      };

      const routes: Array<[string, string, (file: string) => Record<string, unknown>]> = [
        ["write", "write", (filePath) => ({ filePath, content: "export const a = 2;\n" })],
        ["edit", "edit", (filePath) => ({ filePath, oldString: "a = 1", newString: "a = 2" })],
        ["append", "edit", (filePath) => ({ filePath, appendContent: "export const b = 2;\n" })],
        [
          "patch",
          "apply_patch",
          () => ({
            patchText:
              "*** Begin Patch\n*** Update File: patch.ts\n@@\n-export const a = 1;\n+export const a = 2;\n*** End Patch",
          }),
        ],
      ];
      for (const [route, name, args] of routes) {
        const file = h.path(`${route}.ts`);
        await writeFile(file, "export const a = 1;\n");
        const reply = await run(name, args(file));
        expect(await readFile(file, "utf8")).toBe(THEIRS);
        expect(reply.split(NEWER_VERSION_NOTICE)).toHaveLength(2);
        // Neither this edit nor the unused formatter result is in the file.
        expect(reply).not.toContain("= 2;");
        expect(reply).not.toContain("formatted = 1");
      }
    }, 60_000);
  }
});
