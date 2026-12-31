/// <reference path="../bun-test.d.ts" />

import { afterEach, describe, expect, test } from "bun:test";
import { watchClock } from "@cortexkit/aft-bridge";
import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import {
  __resetBgNotificationStateForTests,
  ingestBgCompletions,
  trackBgTask,
} from "../bg-notifications.js";
import { __resetNestedToolCallsForTests, isNestedToolCall } from "../nested-calls.js";
import { handleToolCall, handleToolResult } from "../tool-hooks.js";
import { registerBashTool } from "../tools/bash.js";
import { registerHoistedTools } from "../tools/hoisted.js";
import { registerSemanticTool } from "../tools/semantic.js";
import {
  BASH_OUTPUT_SCHEMA,
  GREP_OUTPUT_SCHEMA,
  grepStructuredContent,
  READ_OUTPUT_SCHEMA,
  SEARCH_OUTPUT_SCHEMA,
} from "../tools/structured-results.js";
import type { PluginContext } from "../types.js";
import {
  type MockToolDef,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
} from "./tool-test-utils.js";

type Handler = (
  command: string,
  params: Record<string, unknown>,
) => Promise<Record<string, unknown>> | Record<string, unknown>;

interface ToolResult {
  content: Array<{ type: string; text?: string; data?: string; mimeType?: string }>;
  details?: Record<string, unknown>;
  structuredContent?: unknown;
}

const PARENT = "call_parent";
const NESTED = `${PARENT}/1`;

function context(handler: Handler): {
  ctx: PluginContext;
  calls: Array<{ command: string; params: Record<string, unknown> }>;
} {
  const { bridge, calls } = makeMockBridge(handler);
  const ctx = {
    pool: { getBridge: () => bridge, getActiveBridgeForRoot: () => bridge },
    config: {},
    storageDir: "/tmp/aft-pi-tests",
  } as unknown as PluginContext;
  return { ctx, calls };
}

function bashTool(handler: Handler) {
  const { api, tools } = makeMockApi();
  const harness = context(handler);
  registerBashTool(api, harness.ctx, false, "bash", false);
  return { tool: tools.get("bash") as MockToolDef & { outputSchema?: unknown }, ...harness };
}

function markNested(toolCallId = NESTED): void {
  handleToolCall({ toolCallId, parentToolCallId: PARENT });
}

async function run(
  tool: MockToolDef,
  params: Record<string, unknown>,
  toolCallId = NESTED,
  extCtx: ExtensionContext = makeExtContext(process.cwd(), "s-structured"),
): Promise<ToolResult> {
  return (await tool.execute(toolCallId, params, undefined, undefined, extCtx)) as ToolResult;
}

function finished(output: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    success: true,
    task_id: "bash-0000000000000001",
    status: "completed",
    exit_code: 0,
    duration_ms: 1234,
    output,
    structured_output: { output, truncated: false },
    ...extra,
  };
}

afterEach(() => {
  __resetNestedToolCallsForTests();
  __resetBgNotificationStateForTests();
});

describe("nested tool calls", () => {
  test("the tool_call handler records only calls another tool made", () => {
    handleToolCall({ toolCallId: "call_top" });
    markNested();
    expect(isNestedToolCall("call_top")).toBe(false);
    expect(isNestedToolCall(NESTED)).toBe(true);
  });
});

describe("bash structured results", () => {
  test("a nested remote result carries its warning with the exit code", async () => {
    const warning = "Some job output is missing. Do not rely on the result.";
    const { tool } = bashTool(() => finished("ok", { remote_result_warning: warning }));
    markNested();
    const result = await run(tool, { command: "printf ok" });
    expect(result.structuredContent).toMatchObject({
      exit_code: 0,
      remote_result_warning: warning,
    });
  });

  test("declares Pi's bash output schema with Pi's field descriptions", () => {
    const { tool } = bashTool(() => finished("ok"));
    expect(tool.outputSchema).toBe(BASH_OUTPUT_SCHEMA);
    const finishedSchema = (BASH_OUTPUT_SCHEMA as { anyOf: Array<Record<string, unknown>> })
      .anyOf[0] as { properties: Record<string, { description?: string }>; required: string[] };
    expect(finishedSchema.properties.output.description).toBe(
      "Combined stdout and stderr, possibly truncated",
    );
    expect(finishedSchema.properties.full_output_path.description).toBe(
      "Full output, when truncated",
    );
    expect(finishedSchema.properties.full_output_error.description).toBe(
      "Why the full output could not be saved, when truncated and saving failed",
    );
    expect([...finishedSchema.required].sort()).toEqual(
      ["exit_code", "output", "truncated", "wall_time_seconds"].sort(),
    );
  });

  test("a nested printf ok resolves to the finished object and runs to completion", async () => {
    const { tool, calls } = bashTool(() => finished("ok"));
    markNested();
    const result = await run(tool, { command: "printf ok" });

    const request = calls[0].params;
    expect(request.block_to_completion).toBe(true);
    expect(request.background).toBe(false);
    expect(request.structured_output).toBe(true);
    expect(result.structuredContent).toEqual({
      output: "ok",
      truncated: false,
      exit_code: 0,
      wall_time_seconds: 1.2,
    });
    // The model-facing content is the reply's output, byte for byte.
    expect(result.content).toEqual([{ type: "text", text: "ok" }]);
  });

  test("a top-level call keeps its foreground window and still carries the object", async () => {
    const { tool, calls } = bashTool(() => finished("ok"));
    const result = await run(tool, { command: "printf ok" }, "call_top");
    expect(calls[0].params.block_to_completion).toBe(false);
    expect((result.structuredContent as { output: string }).output).toBe("ok");
  });

  test("a non-zero exit keeps today's text and still resolves to the object", async () => {
    const text = "no\n[exit code: 3]";
    const { tool } = bashTool(() =>
      finished(text, {
        status: "failed",
        exit_code: 3,
        structured_output: { output: "no", truncated: false },
      }),
    );
    markNested();
    const result = await run(tool, { command: "printf no; exit 3" });
    expect(result.content).toEqual([{ type: "text", text }]);
    expect(result.structuredContent).toMatchObject({ output: "no", exit_code: 3 });
  });

  test("a long output keeps its head, tail and full output path", async () => {
    const output = `${"a".repeat(512)}\n\n[... 76 bytes omitted ...]\n\n${"b".repeat(512)}`;
    const { tool } = bashTool(() =>
      finished("model text", {
        structured_output: { output, truncated: true, full_output_path: "/tasks/io/combined" },
      }),
    );
    markNested();
    const result = await run(tool, { command: "big" });
    expect(result.structuredContent).toEqual({
      output,
      truncated: true,
      full_output_path: "/tasks/io/combined",
      exit_code: 0,
      wall_time_seconds: 1.2,
    });
    expect(result.content).toEqual([{ type: "text", text: "model text" }]);
  });

  test("an explicit background call resolves to the started object", async () => {
    const { tool, calls } = bashTool(() => ({
      success: true,
      task_id: "bash-0000000000000002",
      status: "running",
      output: "started",
    }));
    markNested();
    const result = await run(tool, { command: "sleep 60", background: true });
    expect(calls[0].params.background).toBe(true);
    expect(result.structuredContent).toEqual({
      task_id: "bash-0000000000000002",
      status: "running",
    });
  });

  test("a nested call handed back still running is waited out, not detached", async () => {
    const originalSleep = watchClock.sleep;
    watchClock.sleep = async () => {};
    try {
      let polls = 0;
      const { tool, calls } = bashTool((command) => {
        if (command === "bash") {
          return {
            success: true,
            task_id: "bash-0000000000000003",
            status: "running",
            output: "still running",
          };
        }
        if (command === "bash_status") {
          polls += 1;
          return polls < 2
            ? { success: true, task_id: "bash-0000000000000003", status: "running" }
            : {
                success: true,
                task_id: "bash-0000000000000003",
                status: "completed",
                exit_code: 0,
                duration_ms: 90_000,
                output_preview: "done",
                structured_output: { output: "done", truncated: false },
              };
        }
        return { success: true, acked_task_ids: ["bash-0000000000000003"] };
      });
      markNested();
      const result = await run(tool, { command: "long" });
      expect(result.structuredContent).toEqual({
        output: "done",
        truncated: false,
        exit_code: 0,
        wall_time_seconds: 90,
      });
      const statusCalls = calls.filter((call) => call.command === "bash_status");
      expect(statusCalls.length).toBe(2);
      expect(statusCalls[0].params.structured_output).toBe(true);
    } finally {
      watchClock.sleep = originalSleep;
    }
  });
});

function hoisted(handler: Handler, flags: { read?: boolean; grep?: boolean }) {
  const { api, tools } = makeMockApi();
  const harness = context(handler);
  registerHoistedTools(api, harness.ctx, {
    hoistRead: flags.read ?? false,
    hoistWrite: false,
    hoistEdit: false,
    hoistGrep: flags.grep ?? false,
    restrictToProjectRoot: false,
  });
  return { tools, ...harness };
}

describe("read structured results", () => {
  const long = "x".repeat(2_100);
  const raw = `{"long": "${long}"}\nEND_MARKER\n`;
  const modelText = `1: {"long": "${"x".repeat(1_990)}... (truncated)\n2: END_MARKER\n`;

  test("a nested read of JSON gets the raw text, and the model text is unchanged", async () => {
    const { tools, calls } = hoisted(() => ({ success: true, text: modelText, raw_text: raw }), {
      read: true,
    });
    const tool = tools.get("read") as MockToolDef & { outputSchema?: unknown };
    expect(tool.outputSchema).toBe(READ_OUTPUT_SCHEMA);
    markNested();
    const result = await run(tool, { path: "data.json" });

    expect((calls[0].params.arguments as Record<string, unknown>).raw_text).toBe(true);
    const value = result.structuredContent as string;
    expect(value).toBe(raw);
    expect(JSON.parse(value.split("\n")[0]).long).toBe(long);
    expect(value.split("\n")[1]).toBe("END_MARKER");
    expect(result.content).toEqual([{ type: "text", text: modelText }]);
    // The raw copy is not kept in the result's details.
    expect(result.details).not.toHaveProperty("raw_text");
  });

  test("a read without raw text resolves to the model text, as Pi's read does", async () => {
    const { tools } = hoisted(() => ({ success: true, text: "issue body" }), { read: true });
    const result = await run(tools.get("read")!, { path: "issue://1" });
    expect(result.structuredContent).toBe("issue body");
  });

  test("tagged read is opt-in and does not pair an unchecked raw read with a tag", async () => {
    const { tools, calls } = hoisted(
      () => ({
        success: true,
        text: "[target.txt#ABCD]\n1:before\n",
        raw_text: "later\n",
        hashline_tag: "ABCD",
      }),
      { read: true },
    );
    const tool = tools.get("read")!;
    expect(tool.parameters).toMatchObject({
      properties: { with_hashline_tag: { type: "boolean" } },
    });
    const plain = await run(tool, { path: "target.txt", with_hashline_tag: false });
    expect(plain.structuredContent).toBe("later\n");
    expect(calls[0].params.arguments).toMatchObject({ raw_text: true });
    await expect(run(tool, { path: "target.txt", with_hashline_tag: true })).rejects.toThrow(
      "Hashline tag unavailable",
    );
    expect(calls[1].params.arguments).toMatchObject({ raw_text: "hashline" });
    expect(calls[1].params.arguments).not.toHaveProperty("with_hashline_tag");
  });

  test("tagless results fail an explicit request instead of falling back to text", async () => {
    const { tools } = hoisted(
      () => ({
        success: true,
        text: "Read image",
        attachments: [{ kind: "image", mime: "image/png", data: "iVBORw0K" }],
      }),
      { read: true },
    );
    await expect(
      run(tools.get("read")!, { path: "image.png", with_hashline_tag: true }),
    ).rejects.toThrow("Hashline tag unavailable");
  });

  test("a document read keeps plain numbers even when line tags are requested", async () => {
    const text = "1: ── slide 1: Milestones ──\n(PowerPoint, 1 slide, 1 lines of text)";
    const { tools } = hoisted(
      () => ({ success: true, kind: "document", format: "power_point", text }),
      { read: true },
    );
    const result = await run(tools.get("read")!, { path: "slides.pptx", with_hashline_tag: true });
    expect(result.content).toEqual([{ type: "text", text }]);
    expect(result.structuredContent).toBe(text);
  });

  test("an image resolves to Pi's image object with the model's note", async () => {
    const { tools } = hoisted(
      () => ({
        success: true,
        text: "Read image (image/png, 1×1).",
        attachments: [{ kind: "image", mime: "image/png", data: "iVBORw0K" }],
      }),
      { read: true },
    );
    const extCtx = {
      ...makeExtContext(process.cwd(), "s-image"),
      model: { input: ["text", "image"] },
    } as ExtensionContext;
    const result = await run(tools.get("read")!, { path: "pixel.png" }, NESTED, extCtx);
    expect(result.structuredContent).toEqual({
      type: "image",
      data: "iVBORw0K",
      mimeType: "image/png",
      note: "Read image (image/png, 1×1).",
    });
    expect(result.content).toEqual([
      { type: "text", text: "Read image (image/png, 1×1)." },
      { type: "image", data: "iVBORw0K", mimeType: "image/png" },
    ]);
  });
});

describe("grep and aft_search structured results", () => {
  const fullLine = `const value = "${"y".repeat(400)}"; // needle`;
  const fullMatch = {
    file: "src/a.ts",
    line: 12,
    column: 422,
    line_text: fullLine,
    match_text: "needle",
  };
  const grepReply = {
    success: true,
    text: `src/a.ts\n12: ${fullLine}`,
    matches: [fullMatch],
    offset: 0,
    next_offset: null,
    total_matches: 1,
    complete: true,
    truncated: false,
    lines_truncated: 0,
    rendered_matches: 1,
    index: { trigram: { status: "ready" } },
    matches_list_envelope: { shown: 1 },
  };

  test("a nested grep exposes paging and full match lines; the model text is unchanged", async () => {
    const { tools } = hoisted(() => grepReply, { grep: true });
    const tool = tools.get("grep") as MockToolDef & { outputSchema?: unknown };
    expect(tool.outputSchema).toBe(GREP_OUTPUT_SCHEMA);
    markNested();
    const result = await run(tool, { pattern: "needle" });
    expect(result.structuredContent).toEqual({
      matches: [fullMatch],
      offset: 0,
      next_offset: null,
      total_matches: 1,
      complete: true,
      truncated: false,
      lines_truncated: 0,
    });
    expect(result.content).toEqual([{ type: "text", text: grepReply.text }]);
  });

  test("a nested document grep preserves its place separately from the line", async () => {
    const match = {
      file: "Budget.xlsx",
      line: 14,
      column: 8,
      line_text: "| 12 | Rent |",
      match_text: "Rent",
      place: "Budget!B12",
    };
    const text = "Budget.xlsx:14: | 12 | Rent | [Budget!B12]";
    const { tools } = hoisted(() => ({ ...grepReply, matches: [match], text }), { grep: true });
    markNested();
    const result = await run(tools.get("grep")!, { pattern: "Rent" }, NESTED);
    expect(result.structuredContent?.matches).toEqual([match]);
    expect(result.content).toEqual([{ type: "text", text }]);
  });

  test("a byte-capped grep page and its continuation visit each matching line once", async () => {
    const clipped = {
      ...fullMatch,
      line: 14,
      column: 701,
      line_text: `${"z".repeat(500)}… [line truncated]`,
      line_truncated: true,
    };
    const candidates = [fullMatch, { ...fullMatch, line: 13 }, clipped];
    const first = {
      ...grepReply,
      text: `src/a.ts\n12: ${fullLine}\n13: ${fullLine}\n\n(More lines; continue with offset=2.)`,
      matches: candidates,
      next_offset: 2,
      total_matches: 3,
      rendered_matches: 2,
      output_byte_capped: true,
    };
    const second = {
      ...grepReply,
      text: `src/a.ts\n14: ${clipped.line_text}`,
      matches: [clipped],
      offset: 2,
      total_matches: 3,
      lines_truncated: 1,
      output_byte_capped: false,
    };
    const { tools } = hoisted((_command, params) => (params.offset === 2 ? second : first), {
      grep: true,
    });
    const tool = tools.get("grep")!;
    markNested();
    const a = await run(tool, { pattern: "needle" });
    const aPage = a.structuredContent as typeof first;
    const bPage = (await run(tool, { pattern: "needle", offset: aPage.next_offset }))
      .structuredContent as typeof second;

    expect([...aPage.matches, ...bPage.matches].map((row) => row.line)).toEqual([12, 13, 14]);
    expect(aPage).toMatchObject({
      next_offset: 2,
      total_matches: 3,
      output_byte_capped: true,
      lines_truncated: 0,
    });
    expect(bPage).toMatchObject({
      next_offset: null,
      total_matches: 3,
      output_byte_capped: false,
      lines_truncated: 1,
    });
    expect(a.content).toEqual([{ type: "text", text: first.text }]);
    expect(a.details?.matches).toEqual(candidates);
  });

  test("grep slices a capped page only for a valid rendered count, including zero", () => {
    for (const rendered_matches of [undefined, -1, 0.5, 2, "0", Number.NaN]) {
      expect(
        grepStructuredContent({ ...grepReply, output_byte_capped: true, rendered_matches }).matches,
      ).toEqual([fullMatch]);
    }
    expect(
      grepStructuredContent({ ...grepReply, output_byte_capped: false, rendered_matches: 0 })
        .matches,
    ).toEqual([fullMatch]);
    expect(
      grepStructuredContent({ ...grepReply, output_byte_capped: true, rendered_matches: 0 })
        .matches,
    ).toEqual([]);
  });

  test("the registered grep schema declares the numeric lines_truncated count", () => {
    const { tools } = hoisted(() => grepReply, { grep: true });
    const tool = tools.get("grep") as MockToolDef & {
      outputSchema?: { properties: Record<string, unknown> };
    };
    expect(tool.outputSchema?.properties.lines_truncated).toMatchObject({ type: "number" });
  });

  test("grep distinguishes an empty file scope from searching files with no hits", async () => {
    const { tools } = hoisted(
      (_command, params) => ({
        ...grepReply,
        matches: [],
        total_matches: 0,
        rendered_matches: 0,
        no_files_matched_scope: params.include === "*.zzz",
      }),
      { grep: true },
    );
    const tool = tools.get("grep")!;
    markNested();
    const noHits = await run(tool, { pattern: "absent", include: "*.txt" });
    const noFiles = await run(tool, { pattern: "absent", include: "*.zzz" });
    expect(noHits.structuredContent).toMatchObject({
      matches: [],
      complete: true,
      no_files_matched_scope: false,
    });
    expect(noFiles.structuredContent).toMatchObject({
      matches: [],
      complete: true,
      no_files_matched_scope: true,
    });
  });

  test("grep exposes counted-only files without adding their lines to matches", async () => {
    const log = { file: "group/build.log", lines: 12, kind: "log or command output" };
    const { tools } = hoisted(
      () => ({
        ...grepReply,
        total_matches: 13,
        files_with_matches: 2,
        counted_matches: 12,
        counted_files: [{ ...log, internal: true }],
      }),
      { grep: true },
    );
    markNested();
    const result = await run(tools.get("grep")!, { pattern: "needle" });
    expect(result.structuredContent).toMatchObject({
      matches: [fullMatch],
      total_matches: 13,
      files_with_matches: 2,
      counted_matches: 12,
    });
    expect((result.structuredContent as Record<string, unknown>).counted_files).toEqual([log]);
  });

  test("grep passes through the optional match window and keeps the original prefix and column", async () => {
    const row = {
      ...fullMatch,
      column: 701,
      line_text: `${"a".repeat(500)}… [line truncated]`,
      line_truncated: true,
      line_window: `…${"a".repeat(493)}needle`,
    };
    const { tools } = hoisted(() => ({ ...grepReply, matches: [row], lines_truncated: 1 }), {
      grep: true,
    });
    markNested();
    const result = await run(tools.get("grep")!, { pattern: "needle" });
    expect(result.structuredContent).toMatchObject({ lines_truncated: 1 });
    expect((result.structuredContent as Record<string, unknown>).matches).toEqual([row]);
  });

  test("aft_search exposes its ranked rows; the model text is unchanged", async () => {
    const reply = {
      success: true,
      text: "ranked text",
      status: "ready",
      complete: true,
      query: "where is x",
      result_count: 1,
      more_available: false,
      engine_capped: false,
      semantic_status: "ready",
      results: [
        {
          file: "src/x.ts",
          name: "loadX",
          kind: "function",
          start_line: 3,
          end_line: 9,
          score: 0.9,
          source: "semantic",
          snippet: "function loadX() {}",
          semantic_score: 0.8,
        },
      ],
      interpreted_as: "concept",
    };
    const { api, tools } = makeMockApi();
    registerSemanticTool(api, context(() => reply).ctx);
    const tool = tools.get("aft_search") as MockToolDef & { outputSchema?: unknown };
    expect(tool.outputSchema).toBe(SEARCH_OUTPUT_SCHEMA);
    const result = await run(tool, { query: "where is x" });
    expect(result.structuredContent).toEqual({
      results: [
        {
          file: "src/x.ts",
          name: "loadX",
          kind: "function",
          start_line: 3,
          end_line: 9,
          score: 0.9,
          source: "semantic",
          snippet: "function loadX() {}",
        },
      ],
      query: "where is x",
      status: "ready",
      semantic_status: "ready",
      complete: true,
      result_count: 1,
      more_available: false,
      engine_capped: false,
    });
    expect(result.content).toEqual([{ type: "text", text: "ranked text" }]);
  });
  test("aft_search keeps every listed match of a ranked file and its remaining count", async () => {
    const lines = [
      { line: 4, column: 3, line_text: "  needle();", match_text: "needle" },
      { line: 9, column: 7, line_text: "  call(needle);", match_text: "needle" },
      {
        line: 15,
        column: 1,
        line_text: "needle = 1;",
        match_text: "needle",
        line_truncated: true,
        line_original_bytes: 4096,
      },
    ];
    const reply = {
      success: true,
      text: "ranked regex text",
      complete: true,
      more_available: false,
      result_count: 1,
      results: [
        {
          file: "src/a.ts",
          kind: "GrepLine",
          source: "regex",
          ...lines[0],
          lines,
          more_in_file: 4,
        },
      ],
    };
    const { api, tools } = makeMockApi();
    registerSemanticTool(api, context(() => reply).ctx);
    const result = await run(tools.get("aft_search")!, { query: "needle", pattern: "needle" });
    const [row] = (result.structuredContent as { results: Array<Record<string, unknown>> }).results;
    expect(row.lines).toEqual([
      lines[0],
      lines[1],
      { line: 15, column: 1, line_text: "needle = 1;", match_text: "needle", line_truncated: true },
    ]);
    expect(row.more_in_file).toBe(4);
    expect(result.content).toEqual([{ type: "text", text: "ranked regex text" }]);
  });
});

describe("background notices around nested calls", () => {
  test("a pending notice skips a nested result and arrives on the next top-level one", async () => {
    const { ctx } = context((command) =>
      command === "bash_ack_completions"
        ? { success: true, acked_task_ids: ["task-1"] }
        : { success: true, bg_completions: [] },
    );
    const extCtx = { ...makeExtContext(process.cwd(), "s-notice"), cwd: process.cwd() } as never;
    trackBgTask("s-notice", "task-1");
    ingestBgCompletions("s-notice", [
      { task_id: "task-1", status: "completed", exit_code: 0, command: "npm test" },
    ]);

    const nested = await handleToolResult(
      ctx,
      {
        toolCallId: NESTED,
        parentToolCallId: PARENT,
        content: [{ type: "text", text: "nested" }],
        details: {},
        isError: false,
        structuredContent: { output: "x" },
      },
      extCtx,
    );
    expect(nested).toBeUndefined();

    const structuredContent = { output: "y", truncated: false };
    const top = await handleToolResult(
      ctx,
      {
        toolCallId: "call_top",
        content: [{ type: "text", text: "top" }],
        details: {},
        isError: false,
        structuredContent,
      },
      extCtx,
    );
    expect(top?.content[0]).toEqual({ type: "text", text: "top" });
    expect(top?.content[1]?.type === "text" ? top.content[1].text : "").toContain(
      "[BACKGROUND BASH COMPLETED]",
    );
    // Replacing the content keeps the structured value.
    expect(top?.structuredContent).toBe(structuredContent);
  });
});
