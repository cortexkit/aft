import { expect, test } from "bun:test";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { FIXTURE_ROOT, withRoot } from "../../../../scripts/harness-display-vectors";
import { createBashStatusTool, registerBashTool } from "../tools/bash.js";
import { registerHoistedTools } from "../tools/hoisted.js";
import { registerSemanticTool } from "../tools/semantic.js";
import {
  BASH_OUTPUT_SCHEMA,
  GREP_OUTPUT_SCHEMA,
  READ_OUTPUT_SCHEMA,
  SEARCH_OUTPUT_SCHEMA,
} from "../tools/structured-results.js";
import {
  executeTool,
  type MockToolDef,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

const repo = join(import.meta.dir, "../../../..");
const vectors = join(repo, "test-vectors/harness-display-v1/pi");

async function checkVector(path: string, value: unknown) {
  const bytes = `${JSON.stringify(value, null, 2)}\n`;
  if (process.env.AFT_WRITE_HARNESS_DISPLAY_VECTORS === "1") {
    await mkdir(dirname(path), { recursive: true });
    await writeFile(path, bytes);
  }
  expect(await readFile(path, "utf8"), path).toBe(bytes);
}

test("Pi service output schemas match TypeBox except for the opt-in Hashline read", async () => {
  const [text, image, hashline] = READ_OUTPUT_SCHEMA.anyOf;
  expect(READ_OUTPUT_SCHEMA.anyOf).toHaveLength(3);
  expect(Object.keys(hashline.properties)).toEqual(["text", "hashline_tag"]);
  const schema = {
    bash: BASH_OUTPUT_SCHEMA,
    read: { ...READ_OUTPUT_SCHEMA, anyOf: [text, image] },
    grep: GREP_OUTPUT_SCHEMA,
    search: SEARCH_OUTPUT_SCHEMA,
  };
  await checkVector(join(vectors, "output-schemas.json"), schema);
  await checkVector(join(repo, "crates/aft-subc/src/subc_pi_output_schemas.json"), schema);
});

type Fields = Record<string, unknown>;
type Case = { tool: string; name: string; args: Fields; reply: Fields; late?: Fields };

const cases: Case[] = [
  {
    tool: "bash",
    name: "structured-finished",
    args: { command: "printf ok" },
    reply: {
      output: "ok\nTask: task-fixture",
      structured_output: { output: "ok", truncated: false },
      task_id: "task-fixture",
      status: "completed",
      exit_code: 0,
      duration_ms: 153,
    },
  },
  {
    tool: "bash",
    name: "structured-over-one-mib",
    args: { command: "printf 'first line\n%01100000d\n' 0" },
    reply: {
      output: "first line\n",
      structured_output: {
        output: "first line\n",
        truncated: true,
        full_output_path: `${FIXTURE_ROOT}/task-io/combined`,
      },
      status: "completed",
      exit_code: 0,
      duration_ms: 150,
    },
  },
  {
    tool: "bash",
    name: "structured-running-then-late",
    args: { command: "sleep 0.1; printf done", background: true },
    reply: { task_id: "task-fixture", status: "running", output: "Started." },
    late: { task_id: "task-fixture", status: "completed", output_preview: "done", exit_code: 0 },
  },
  {
    tool: "read",
    name: "structured-text",
    args: { path: "note.txt" },
    reply: { text: "1: Grüße 🌱", content: "1: Grüße 🌱", raw_text: "Grüße 🌱\n" },
  },
  {
    tool: "read",
    name: "structured-image",
    args: { path: "note.png" },
    reply: {
      text: "Image attachment",
      attachments: [{ kind: "image", mime: "image/png", data: "AQID", bytes: 3 }],
    },
  },
  {
    tool: "grep",
    name: "structured-capped-page",
    args: { pattern: "hello" },
    reply: {
      matches: [
        { file: "one.txt", line: 2, column: 1, line_text: "hello", match_text: "hello" },
        { file: "two.txt", line: 1, column: 1, line_text: "hello", match_text: "hello" },
      ],
      offset: 0,
      next_offset: 1,
      rendered_matches: 1,
      output_byte_capped: true,
      complete: false,
      total_matches: 2,
    },
  },
  {
    tool: "search",
    name: "structured-ranked",
    args: { query: "hello" },
    reply: {
      results: [{ file: "one.txt", start_line: 2, name: "hello", score: 0.9, internal: true }],
      query: "hello",
      status: "ready",
      complete: true,
      result_count: 1,
    },
  },
];

type Result = {
  content?: Array<{ type: string }>;
  details?: unknown;
  structuredContent?: unknown;
};

test("Pi service result vectors are recorded from the plugin's tools", async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), "aft-structured-")));
  try {
    for (const fixture of cases) {
      const { tool, name, args, reply, late } = fixture;
      const native = { id: "fixture", success: true, text: "Fixture reply", ...reply };
      const nativeLate = late && { id: "fixture", success: true, ...late };
      const { bridge } = makeMockBridge((command) =>
        withRoot(command === "bash_status" && nativeLate ? nativeLate : native, FIXTURE_ROOT, root),
      );
      const ctx = makePluginContext(bridge, { storageDir: root });
      const { api, tools } = makeMockApi();
      registerHoistedTools(api, ctx, {
        hoistRead: true,
        hoistWrite: false,
        hoistEdit: false,
        hoistGrep: true,
        restrictToProjectRoot: true,
      });
      registerSemanticTool(api, ctx);
      registerBashTool(api, ctx);
      const model = {
        ...makeExtContext(root, name),
        model: { input: ["text", "image"] },
      } as ExtensionContext;
      const def = tools.get(tool === "search" ? "aft_search" : tool)!;
      const result = (await executeTool(def, args, model)) as Result;
      let structured = result.structuredContent;
      if (result.content?.some((part) => part.type === "image")) {
        // The wire carries the pixels in content. The receiving plugin puts
        // them back into the script value, whose schema still requires data.
        const { data: _data, ...descriptor } = structured as Fields;
        structured = descriptor;
      }
      let terminal: object | undefined;
      if (nativeLate) {
        const status = (await executeTool(
          createBashStatusTool(ctx) as MockToolDef,
          { task_id: nativeLate.task_id },
          model,
        )) as Result;
        expect(status.structuredContent).toBeUndefined();
        terminal = {
          tool: "bash_status",
          reply: nativeLate,
          display: { details: status.details },
          structured: status.structuredContent,
        };
      }
      const vector = withRoot(
        {
          tool,
          name,
          root: FIXTURE_ROOT,
          args,
          reply: native,
          display: { details: result.details },
          structured,
          terminal,
        },
        root,
        FIXTURE_ROOT,
      );
      await checkVector(join(vectors, tool, `${name}.json`), vector);
    }
  } finally {
    await rm(root, { force: true, recursive: true });
  }
});
