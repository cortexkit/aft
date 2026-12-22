/**
 * Unit tests for `buildMutationResult` — the bridge-response-to-Pi-tool-result
 * shaper used by hoisted write/edit. Exercises truncation, diagnostics, and
 * no-op paths without spinning up a real bridge.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { buildMutationResult } from "../tools/hoisted.js";

describe("buildMutationResult", () => {
  test("surfaces truncation in both text and details", () => {
    const result = buildMutationResult({
      replacements: 1,
      diff: {
        additions: 42,
        deletions: 17,
        truncated: true,
        // before/after omitted because Rust skips them on truncated diffs.
      },
    });

    // Agent text is the compact summary only. The diff body (and therefore any
    // truncation of it) is a TUI/details concern now — never echoed to the agent.
    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toContain("Edited (+42/-17).");
    expect(text).not.toContain("src/big.ts"); // path no longer echoed
    expect(text).not.toContain("diff truncated");
    expect(text).not.toContain("\n+"); // no actual diff lines leaked

    // Details expose the truncation flag so the TUI renderer can surface it.
    expect(result.details?.truncated).toBe(true);
    expect(result.details?.diff).toBeUndefined();
    expect(result.details?.firstChangedLine).toBeUndefined();
    expect(result.details?.additions).toBe(42);
    expect(result.details?.deletions).toBe(17);
  });

  test("says once that a newer version was kept, with or without the server's text", () => {
    const notice =
      "The file changed before it could be formatted, so the newer version was kept. Read it before editing it again.";
    const response = {
      replacements: 1,
      no_op: true,
      formatted: false,
      format_skipped_reason: "file_changed",
      diff: { additions: 0, deletions: 0 },
    };
    const serverText = `Edited (+0/-0).\n\n${notice}`;
    for (const reply of [response, { ...response, text: serverText }]) {
      expect(buildMutationResult(reply).content).toEqual([{ type: "text", text: serverText }]);
    }
  });

  test("says once that the file was deleted, with or without the server's text", () => {
    const response = {
      replacements: 1,
      formatted: false,
      format_skipped_reason: "file_deleted",
      diff: { additions: 0, deletions: 1 },
    };
    const serverText =
      "Edited (+0/-1).\n\nThe file was deleted before it could be formatted, so the edit is gone.";
    for (const reply of [response, { ...response, text: serverText }]) {
      expect(buildMutationResult(reply).content).toEqual([{ type: "text", text: serverText }]);
    }
  });

  test("produces a real Pi-style diff when before/after are present", () => {
    const result = buildMutationResult({
      replacements: 1,
      diff: {
        additions: 1,
        deletions: 1,
        truncated: false,
        before: "const a = 1;\n",
        after: "const a = 2;\n",
      },
    });

    // Diff body lives in details (TUI renderer) — NOT in agent-facing text.
    expect(result.details?.truncated).toBeUndefined();
    expect(result.details?.firstChangedLine).toBe(1);
    expect(result.details?.diff).toMatch(/^-\s*1 const a = 1;$/m);
    expect(result.details?.diff).toMatch(/^\+\s*1 const a = 2;$/m);

    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    // Agent text is the compact summary only — the diff body is intentionally
    // omitted so the payload doesn't scale with file size (the agent already
    // knows what it changed).
    expect(text).toContain("Edited (+1/-1).");
    expect(text).not.toContain("src/small.ts"); // path no longer echoed
    expect(text).not.toContain("const a = 1;");
    expect(text).not.toContain("const a = 2;");
    expect(text).not.toContain("diff truncated");
  });

  test("write path (created file) produces the 'Created file …' header", () => {
    const result = buildMutationResult({
      created: true,
      diff: {
        additions: 10,
        deletions: 0,
        truncated: false,
        before: "",
        after: "line1\nline2\nline3\n",
      },
    });

    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toMatch(/^Created file \(\+10\/-0\)/);
    expect(text).not.toContain("src/new.ts"); // path no longer echoed
    expect(result.details?.replacements).toBeUndefined();
  });

  test("preserves edits_applied for batch renderer summaries", () => {
    const result = buildMutationResult({
      text: "Edited (+4/-4, 2 edits).",
      edits_applied: 2,
      diff: {
        additions: 4,
        deletions: 4,
        truncated: true,
      },
    });

    expect(result.details?.editsApplied).toBe(2);
    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toContain("2 edits");
  });

  test("appends LSP diagnostics in a human-readable block", () => {
    const result = buildMutationResult({
      replacements: 1,
      diff: {
        additions: 1,
        deletions: 1,
        truncated: false,
        before: "const x: number = 1;\n",
        after: "const x: string = 1;\n",
      },
      lsp_diagnostics: [
        {
          line: 1,
          severity: "error",
          message: "Type 'number' is not assignable to type 'string'.",
        },
      ],
    });

    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toContain("LSP diagnostics:");
    expect(text).toContain("[error] line 1: Type 'number'");
  });

  test("no-op edit returns zero counts without a diff block", () => {
    const result = buildMutationResult({
      replacements: 0,
      diff: {
        additions: 0,
        deletions: 0,
        truncated: false,
        before: "const a = 1;\n",
        after: "const a = 1;\n",
      },
    });

    expect(result.details?.diff).toBe("");
    expect(result.details?.additions).toBe(0);
    expect(result.details?.deletions).toBe(0);
    expect(result.details?.truncated).toBeUndefined();
  });

  // ---------------------------------------------------------------------------
  // no_op honest reporting (v0.27.1, GitHub #45)
  // ---------------------------------------------------------------------------

  test("surfaces no_op:true in details + adds note to agent text", () => {
    // Rust returns no_op:true when post-write content is byte-identical to
    // pre-write (identity edit, formatter-normalized away, or replacement
    // matched existing content). The UI must distinguish this from a real
    // failed-edit +0/-0 so the user/agent knows what actually happened.
    const result = buildMutationResult({
      replacements: 1,
      no_op: true,
      diff: {
        additions: 0,
        deletions: 0,
        truncated: false,
        before: "const a = 1;\n",
        after: "const a = 1;\n",
      },
    });

    expect(result.details?.noOp).toBe(true);

    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toContain("Edited (+0/-0).");
    expect(text).toContain("no net file change");
    expect(text).toContain("byte-identical");
  });

  test("syntax rollback omits the no-net-change hint", () => {
    const result = buildMutationResult({ rolled_back: true, no_op: true, syntax_valid: false });
    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).toStartWith("Edit rolled back:");
    expect(text).not.toContain("Likely causes");
    expect(text).toBe(
      "Edit rolled back: the change produced invalid syntax, so the file was left unchanged.",
    );
  });

  test("absent no_op leaves details.noOp unset and no note in text", () => {
    // Real change must NOT trigger the no-op note path.
    const result = buildMutationResult({
      replacements: 1,
      diff: {
        additions: 1,
        deletions: 1,
        truncated: false,
        before: "const a = 1;\n",
        after: "const a = 2;\n",
      },
    });

    expect(result.details?.noOp).toBeUndefined();

    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).not.toContain("no net file change");
    expect(text).not.toContain("byte-identical");
  });

  test("no_op:false (explicit) is treated as not-a-no-op", () => {
    // Defensive: Rust never sets no_op:false (the field is absent on real
    // changes), but the typed-as-unknown response field could in theory be
    // false from a misbehaving caller. The note must NOT fire.
    const result = buildMutationResult({
      replacements: 1,
      no_op: false,
      diff: {
        additions: 1,
        deletions: 0,
        truncated: false,
        before: "a\n",
        after: "a\nb\n",
      },
    });

    expect(result.details?.noOp).toBeUndefined();
    const text = result.content
      .filter((c) => c.type === "text")
      .map((c) => (c as { text?: string }).text ?? "")
      .join("");
    expect(text).not.toContain("no net file change");
  });
});
