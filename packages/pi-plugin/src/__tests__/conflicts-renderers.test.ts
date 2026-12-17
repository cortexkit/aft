/**
 * Renderer coverage for aft_conflicts.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { renderConflictCall, renderConflictToolResult } from "../tools/conflicts.js";
import { makeContext, makeResult, mockTheme, renderToString } from "./render-test-helpers.js";

describe("conflicts renderer", () => {
  test("renderConflictCall shows tool title", () => {
    const output = renderToString(renderConflictCall(mockTheme, makeContext({})));
    expect(output).toContain("conflicts");
  });

  test("renderConflictToolResult preserves conflict spans and read hints", () => {
    const output = renderToString(
      renderConflictToolResult(
        makeResult(
          [
            "1 file, 1 conflict",
            "",
            "── src/a.ts [1 conflict] ──",
            "── Lines 1-1004 (ours: 1000 lines, theirs: 1 line) ──",
            "   1: <<<<<<< HEAD",
            "   2: ours",
            "   3: ours",
            "   4: ours",
            "   … 994 ours lines omitted; use read on this file with startLine: 5, endLine: 998.",
            " 999: ours",
            "1000: ours",
            "1001: ours",
            "1002: =======",
            "1003: theirs",
            "1004: >>>>>>> main",
          ].join("\n"),
        ),
        mockTheme,
        makeContext({}),
      ),
    );

    expect(output).toContain("1 conflicted file");
    expect(output).toContain("src/a.ts");
    expect(output).toContain("<<<<<<< HEAD");
    expect(output).toContain("Lines 1-1004 (ours: 1000 lines, theirs: 1 line)");
    expect(output).toContain("startLine: 5, endLine: 998");
  });

  test("renderConflictToolResult handles error and empty text", () => {
    const error = renderToString(
      renderConflictToolResult(
        makeResult("git error"),
        mockTheme,
        makeContext({}, { isError: true }),
      ),
    );
    const empty = renderToString(
      renderConflictToolResult(makeResult(""), mockTheme, makeContext({})),
    );

    expect(error).toContain("git error");
    expect(empty).toContain("No merge conflicts found");
  });
});
