/**
 * Renderer coverage for hoisted write/edit call + result summaries.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, spyOn, test } from "bun:test";
import type { AgentToolResult } from "@earendil-works/pi-coding-agent";
import * as piHost from "@earendil-works/pi-coding-agent";
import type { Component } from "@earendil-works/pi-tui";
import { Text } from "@earendil-works/pi-tui/dist/components/text.js";
import {
  buildMutationResult,
  registerHoistedTools,
  renderMutationCall,
  renderMutationResult,
} from "../tools/hoisted.js";
import {
  makeContext,
  makeResult,
  mockTheme,
  renderToString,
  stripAnsi,
} from "./render-test-helpers.js";
import {
  executeTool,
  makeExtContext,
  makeMockApi,
  makeMockBridge,
  makePluginContext,
} from "./tool-test-utils.js";

describe("hoisted renderers", () => {
  test("renderMutationCall shows the tool name and path", () => {
    const out = renderToString(
      renderMutationCall(
        "edit",
        "src/batch.ts",
        mockTheme,
        makeContext({ filePath: "src/batch.ts" }),
      ),
    );

    expect(out).toContain("edit");
    expect(out).toContain("src/batch.ts");
  });

  test("renderMutationResult keeps CRLF diffs visible and terminal-safe", () => {
    const unchanged = Array.from({ length: 10 }, (_, index) => `context ${index}`).join("\r\n");
    const result = buildMutationResult({
      text: "Edited",
      diff: {
        before: `old line\r\n${unchanged}\r\n`,
        after: `new line\r\n${unchanged}\r\n`,
        additions: 1,
        deletions: 1,
      },
    });
    const context = makeContext({ path: "src/crlf.ts" });

    const collapsed = renderToString(
      renderMutationResult(result, mockTheme, context, { expanded: false }),
    );
    expect(collapsed).toContain("edited src/crlf.ts (+1/-1)");
    expect(collapsed).not.toContain("old line");
    expect(collapsed).not.toContain("\r");

    const expanded = renderToString(
      renderMutationResult(result, mockTheme, context, { expanded: true }),
    );
    expect(expanded).toContain("old line");
    expect(expanded).toContain("new line");
    expect(expanded).not.toContain("\r");
  });

  test("renderMutationResult keeps batch edit counts when only summary counts are available", () => {
    const out = renderToString(
      renderMutationResult(
        makeResult("Edited (+4/-4, 2 edits).", {
          additions: 4,
          deletions: 4,
          editsApplied: 2,
          truncated: true,
        }),
        mockTheme,
        makeContext({ filePath: "src/batch.ts" }),
      ),
    );

    expect(out).toContain("+4/-4, 2 edits");
    expect(out).toContain("diff truncated");
  });

  test.each([
    ["default", "issue"],
    ["default", "pr"],
    ["hashline", "issue"],
    ["hashline", "pr"],
  ])("%s edit shows the saved %s comment diff", async (mode: string, scheme: string) => {
    const { api, tools } = makeMockApi();
    const resource = `${scheme}://1/comments/1`;
    const commentUrl = "https://example.invalid/comment";
    const text = `${commentUrl}\nComment ordinal: 1\nNotice`;
    const hashline = mode === "hashline";
    const args = hashline
      ? { patch: `[${resource}#2543]\nPUT 1:\n+two` }
      : { path: resource, edits: [{ oldString: "one", newString: "two" }] };
    const { bridge, calls } = makeMockBridge((command) => {
      if (command === "hashline_preflight") {
        return { success: true, affected_paths: [resource], mv_destinations: [] };
      }
      expect(command).toBe("edit");
      if (calls.at(-1)?.params.preview === true) {
        return { success: true, preview_diff: "two\n" };
      }
      return {
        success: true,
        resource,
        ordinal: 1,
        comment_url: commentUrl,
        text,
        replacements: 1,
        diff: { before: "one\n", after: "two\n", additions: 1, deletions: 1 },
        metadata: {
          diff: `Index: ${resource}\n===================================================================\n--- ${resource}\n+++ ${resource}\n@@ -1 +1 @@\n-one\n+two\n`,
        },
      };
    });
    registerHoistedTools(
      api,
      makePluginContext(bridge, {
        config: { ...(hashline && { edit_mode: "hashline" }), github: { read: true, write: true } },
        hashlineEffective: hashline,
      }),
      {
        hoistRead: false,
        hoistWrite: false,
        hoistEdit: true,
        hoistGrep: false,
        restrictToProjectRoot: true,
      },
    );
    const extCtx = {
      ...makeExtContext(),
      hasUI: true,
      ui: {
        confirm: async (title: string, body: string) => {
          expect(title).toBe("Edit GitHub comment?");
          expect(body).toBe("two\n");
          return true;
        },
      },
    } as ReturnType<typeof makeExtContext>;

    const tool = tools.get("edit")!;
    const result = (await executeTool(tool, args, extCtx)) as AgentToolResult<unknown>;
    expect(result.content).toEqual([{ type: "text", text }]);
    const savedResult = JSON.parse(JSON.stringify(result));
    expect(savedResult.details).toMatchObject({
      additions: 1,
      deletions: 1,
      replacements: 1,
      diff: "-1 one\n+1 two",
    });
    for (const expanded of [false, true]) {
      const view = tool.renderResult?.(
        savedResult,
        { expanded, isPartial: false },
        mockTheme,
        makeContext(args),
      ) as Component;
      const rendered = renderToString(view);
      expect(rendered).toContain("-1 one");
      expect(rendered).toContain("+1 two");
    }
  });

  test("shows syntax rollback instead of success for both line and symbol edits", async () => {
    const notice =
      "Edit rolled back: the change produced invalid syntax, so the file was left unchanged.";
    const text = `${notice}\n\nLSP diagnostics:\nerror: expected expression`;
    const { api, tools } = makeMockApi();
    const { bridge } = makeMockBridge((_command, args) => ({
      success: true,
      rolled_back: true,
      no_op: typeof args.symbol === "string",
      diff: { before: "const foo = 1;\n", after: "const foo = 1;\n", additions: 0, deletions: 0 },
      text,
    }));
    registerHoistedTools(api, makePluginContext(bridge), {
      hoistRead: false,
      hoistWrite: false,
      hoistEdit: true,
      hoistGrep: false,
      restrictToProjectRoot: true,
    });
    const tool = tools.get("edit")!;
    const colors: string[] = [];
    const theme = {
      ...mockTheme,
      fg(color: string, value: string) {
        colors.push(color);
        return value;
      },
    } as typeof mockTheme;

    for (const mode of [
      { edits: [{ startLine: 1, endLine: 1, content: "const foo = ;" }] },
      { symbol: "foo", content: "const foo = ;" },
    ]) {
      const args = { path: "src/example.ts", ...mode };
      const result = (await executeTool(tool, args)) as AgentToolResult<{ rolledBack?: boolean }>;
      expect(result.content).toEqual([{ type: "text", text }]);
      expect(result.details.rolledBack).toBe(true);
      for (const expanded of [false, true]) {
        const view = tool.renderResult?.(
          result,
          { expanded, isPartial: false },
          theme,
          makeContext(args),
        ) as Component;
        expect(renderToString(view)).toBe(notice);
      }
    }
    expect(colors).not.toContain("success");
  });

  test("renderMutationResult collapses large diffs and preserves tiny diffs", () => {
    const diff = [
      "@@ -1,8 +1,8 @@",
      "-old line 1",
      "+new line 1",
      " context 1",
      "-old line 2",
      "+new line 2",
      " context 2",
      " context 3",
      " context 4",
    ].join("\n");
    const result = makeResult("Edited", { diff, additions: 1, deletions: 1 });

    const collapsed = renderToString(
      renderMutationResult(result, mockTheme, makeContext({ path: "src/batch.ts" }), {
        expanded: false,
      }),
    );
    expect(collapsed).toContain("edited src/batch.ts (+1/-1)");
    expect(collapsed).not.toContain("old line");

    const expanded = renderToString(
      renderMutationResult(result, mockTheme, makeContext({ path: "src/batch.ts" }), {
        expanded: true,
      }),
    );
    expect(expanded).toContain("old line");
    expect(expanded).toContain("new line");

    const tiny = renderToString(
      renderMutationResult(
        makeResult("Edited", {
          diff: "@@ -1 +1 @@\n-old\n+new",
          additions: 1,
          deletions: 1,
        }),
        mockTheme,
        makeContext({ path: "src/tiny.ts" }),
        { expanded: false },
      ),
    );
    expect(tiny).toContain("old");
    expect(tiny).toContain("new");
  });

  test("collapsed mutation keeps five physical rows and still probes short diffs that wrap", () => {
    const render = (diff: string, expanded: boolean) =>
      renderMutationResult(
        { content: [], details: { diff, additions: 3, deletions: 0 } },
        mockTheme,
        makeContext({ path: "src/boundary.ts" }),
        { expanded },
      );
    const boundary = "+1 first\r\n+2 \r\n\r\n+3 last\r";
    const full = render(boundary, true).render(200);
    expect(full).toHaveLength(5);
    expect(full.join("\n")).not.toContain("\r");
    expect(render(boundary, false).render(200)).toEqual(full);

    const summary = "edited src/boundary.ts (+3/-0)";
    expect(renderToString(render(`${boundary}\n 4 context`, false))).toBe(summary);
    expect(renderToString(render(`+1 ${"word ".repeat(240)}`, false))).toBe(summary);
  });

  test("collapsed long mutation skips styling and line layout", () => {
    const body = Array.from({ length: 5000 }, (_, i) => `+${i + 1} line`);
    const diff = body.join("\n");
    const result = {
      content: [],
      details: {
        diff,
        additions: 5001,
        deletions: 0,
        files: [
          { path: "src/large.ts", diff, additions: 5000, deletions: 0 },
          { path: "src/small.ts", diff: "+1 tail", additions: 1, deletions: 0 },
        ],
      },
    };
    let styleCalls = 0;
    const theme = {
      ...mockTheme,
      fg(_color: string, text: string) {
        styleCalls++;
        return text;
      },
    } as typeof mockTheme;
    let laidOutRows = 0;
    let styledDiffs = 0;
    const renderHostDiff = piHost.renderDiff;
    const diffStyleSpy = spyOn(piHost, "renderDiff").mockImplementation((diffText: string) => {
      styledDiffs++;
      return renderHostDiff(diffText);
    });
    const originalRender = Text.prototype.render;
    const renderSpy = spyOn(Text.prototype, "render").mockImplementation(function (
      this: Text,
      width: number,
    ) {
      const rows = originalRender.call(this, width);
      laidOutRows += rows.length;
      return rows;
    });
    try {
      const expanded = renderMutationResult(result, theme, makeContext({}), { expanded: true });
      expect(styleCalls).toBeGreaterThanOrEqual(4);
      expect(styledDiffs).toBe(2);
      expect(laidOutRows).toBeGreaterThanOrEqual(5000);
      expect(
        expanded
          .render(200)
          .map((row) => stripAnsi(row).trim())
          .filter(Boolean),
      ).toEqual(["src/large.ts (+5000/-0)", ...body, "src/small.ts (+1/-0)", "+1 tail"]);

      styleCalls = 0;
      styledDiffs = 0;
      laidOutRows = 0;
      const collapsed = renderMutationResult(
        result,
        theme,
        makeContext({}, { lastComponent: expanded }),
        { expanded: false },
      );
      const repeated = renderMutationResult(
        result,
        theme,
        makeContext({}, { lastComponent: collapsed }),
        { expanded: false },
      );
      expect(styleCalls).toBe(0);
      expect(styledDiffs).toBe(0);
      expect(laidOutRows).toBe(0);
      expect(repeated).toBe(collapsed);
      expect(renderToString(collapsed)).toBe("edited src/large.ts and 1 more (+5001/-0)");
    } finally {
      renderSpy.mockRestore();
      diffStyleSpy.mockRestore();
    }
  });
});
