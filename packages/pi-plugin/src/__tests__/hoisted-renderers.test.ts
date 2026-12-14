/**
 * Renderer coverage for hoisted write/edit call + result summaries.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import type { AgentToolResult } from "@earendil-works/pi-coding-agent";
import type { Component } from "@earendil-works/pi-tui";
import {
  buildMutationResult,
  registerHoistedTools,
  renderMutationCall,
  renderMutationResult,
} from "../tools/hoisted.js";
import { makeContext, makeResult, mockTheme, renderToString } from "./render-test-helpers.js";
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
});
