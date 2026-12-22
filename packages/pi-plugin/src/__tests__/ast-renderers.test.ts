/**
 * Renderer coverage for AST search/replace Pi tool views.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { renderAstCall, renderAstResult } from "../tools/ast.js";
import { makeContext, makeResult, mockTheme, renderToString } from "./render-test-helpers.js";

describe("AST renderers", () => {
  test("renderAstCall shows search and replace summaries", () => {
    const search = renderToString(
      renderAstCall(
        "ast_grep_search",
        { pattern: "console.log($MSG)", lang: "typescript" },
        mockTheme,
        makeContext({ pattern: "console.log($MSG)", lang: "typescript" }),
      ),
    );
    const replace = renderToString(
      renderAstCall(
        "ast_grep_replace",
        { pattern: "console.log($MSG)", rewrite: "logger.info($MSG)", lang: "typescript" },
        mockTheme,
        makeContext({
          pattern: "console.log($MSG)",
          rewrite: "logger.info($MSG)",
          lang: "typescript",
        }),
      ),
    );

    expect(search).toContain("ast search");
    expect(search).toContain("console.log($MSG)");
    expect(replace).toContain("ast replace");
    expect(replace).toContain("logger.info($MSG)");
  });

  test("renderAstResult shows structured matches and diffs", () => {
    const search = renderToString(
      renderAstResult(
        "ast_grep_search",
        makeResult("", {
          matches: [
            {
              file: "/repo/src/a.ts",
              line: 4,
              column: 2,
              text: "console.log(alpha)",
              meta_variables: { $MSG: "alpha" },
            },
          ],
          total_matches: 1,
          files_with_matches: 1,
          files_searched: 2,
        }),
        mockTheme,
        makeContext({ pattern: "console.log($MSG)", lang: "typescript" }),
      ),
    );
    const replace = renderToString(
      renderAstResult(
        "ast_grep_replace",
        makeResult("", {
          dry_run: true,
          total_replacements: 1,
          total_files: 1,
          files: [
            {
              file: "/repo/src/a.ts",
              replacements: 1,
              diff: [
                "--- a/src/a.ts",
                "+++ b/src/a.ts",
                "@@ -1 +1 @@",
                "-console.log(alpha)",
                "+logger.info(alpha)",
              ].join("\n"),
            },
          ],
        }),
        mockTheme,
        makeContext({
          pattern: "console.log($MSG)",
          rewrite: "logger.info($MSG)",
          lang: "typescript",
        }),
      ),
    );

    expect(search).toContain("1 match");
    expect(search).toContain("src/a.ts");
    expect(search).toContain("$MSG = alpha");
    expect(replace).toContain("[dry run]");
    expect(replace).toContain("-1 console.log(alpha)");
    expect(replace).toContain("+1 logger.info(alpha)");
    expect(replace).not.toContain("a/src/a.ts");
    expect(replace).not.toContain("b/src/a.ts");
  });

  test("renderAstResult shows a variadic capture as its source text", () => {
    const match = {
      file: "/repo/src/a.ts",
      line: 1,
      column: 0,
      text: "foo(1, 2)",
      meta_variables: { $A: ["1", ",", "2"] },
    };
    const render = (payloadMatch: Record<string, unknown>) =>
      renderToString(
        renderAstResult(
          "ast_grep_search",
          makeResult("", {
            matches: [payloadMatch],
            total_matches: 1,
            files_with_matches: 1,
            files_searched: 1,
          }),
          mockTheme,
          makeContext({ pattern: "foo($$$A)", lang: "typescript" }),
        ),
      );

    const withText = render({ ...match, meta_variable_text: { $A: "1, 2" } });
    expect(withText).toContain("$A = 1, 2");
    expect(withText).not.toContain("1, ,, 2");

    // An older engine without the source text still renders the node list.
    expect(render(match)).toContain("$A = 1, ,, 2");
  });

  test("renderAstResult distinguishes a zero-hit HDL search from incomplete coverage", () => {
    const rendered = renderToString(
      renderAstResult(
        "ast_grep_search",
        makeResult("", {
          matches: [],
          total_matches: 0,
          files_searched: 1,
          complete: false,
          skipped_files: [{ file: "large.sv", code: "file_too_large", reason: "file_too_large" }],
        }),
        mockTheme,
        makeContext({ pattern: "assign $LHS = $RHS;", lang: "systemverilog" }),
      ),
    );
    expect(rendered).toContain("Incomplete: skipped 1 file(s)");
    expect(rendered).toContain("large.sv: file_too_large");
  });

  test("renderAstResult honors collapsed and expanded result views", () => {
    const payload = {
      matches: Array.from({ length: 6 }, (_, index) => ({
        file: "/repo/src/large.ts",
        line: index + 1,
        column: 1,
        text: `console.log(value${index})`,
      })),
      total_matches: 6,
      files_with_matches: 1,
      files_searched: 1,
    };
    const result = makeResult("", payload);

    const collapsed = renderToString(
      renderAstResult(
        "ast_grep_search",
        result,
        mockTheme,
        makeContext({ pattern: "console.log($MSG)", lang: "typescript" }),
        { expanded: false },
      ),
    );
    expect(collapsed).toContain("6 matches");
    expect(collapsed).not.toContain("value5");

    const expanded = renderToString(
      renderAstResult(
        "ast_grep_search",
        result,
        mockTheme,
        makeContext({ pattern: "console.log($MSG)", lang: "typescript" }),
        { expanded: true },
      ),
    );
    expect(expanded).toContain("value5");
  });

  test("renderAstResult handles error and empty payloads", () => {
    const error = renderToString(
      renderAstResult(
        "ast_grep_search",
        makeResult("bad pattern"),
        mockTheme,
        makeContext({ pattern: "x", lang: "typescript" }, { isError: true }),
      ),
    );
    const empty = renderToString(
      renderAstResult(
        "ast_grep_replace",
        makeResult("", { dry_run: true, total_replacements: 0, total_files: 0, files: [] }),
        mockTheme,
        makeContext({ pattern: "x", rewrite: "y", lang: "typescript" }),
      ),
    );

    expect(error).toContain("bad pattern");
    expect(empty).toContain("No files changed");
  });
});
