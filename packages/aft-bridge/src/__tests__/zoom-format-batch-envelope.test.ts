import { describe, expect, test } from "bun:test";
import {
  formatZoomText,
  isRustZoomBatchEnvelope,
  unwrapRustZoomBatchEnvelope,
} from "../zoom-format.js";

describe("Rust zoom batch envelope", () => {
  test("isRustZoomBatchEnvelope accepts valid batch shape", () => {
    const response = {
      success: true,
      complete: true,
      symbols: [
        { name: "a", response: { success: true, name: "a", content: "x" } },
        { name: "b", response: { success: false, message: "nope" } },
      ],
    };
    expect(isRustZoomBatchEnvelope(response)).toBe(true);
    expect(unwrapRustZoomBatchEnvelope(response)).toEqual({
      names: ["a", "b"],
      responses: [
        { success: true, name: "a", content: "x" },
        { success: false, message: "nope" },
      ],
    });
  });

  test("isRustZoomBatchEnvelope rejects single-symbol zoom shape", () => {
    expect(
      isRustZoomBatchEnvelope({
        success: true,
        name: "foo",
        content: "body",
      }),
    ).toBe(false);
  });
});

describe("formatZoomText call annotations", () => {
  test("renders other calls once with or without followable calls", () => {
    for (const calls of [[], [{ name: "lock", line: 2 }]]) {
      const text = formatZoomText("fixture.ts", {
        name: "A",
        kind: "function",
        content: "body",
        annotations: { calls_out: calls, other_calls: 3 },
      });
      const expectedCalls = calls.length ? "  lock (line 2)\n" : "";
      expect(text).toBe(
        `fixture.ts:1-1 [function A]\n\n1: body\n\n──── calls_out\n${expectedCalls}  +3 other calls`,
      );
    }
  });

  test("renders folded call-site counts compactly", () => {
    const text = formatZoomText("src/calls.ts", {
      name: "caller",
      kind: "function",
      range: { start_line: 10, end_line: 12 },
      content: `function caller() {
  helper();
}`,
      annotations: {
        calls_out: [{ name: "helper", line: 11, extra_count: 1 }],
        called_by: [{ name: "orchestrate", line: 20 }],
      },
    });

    expect(text).toContain("helper (line 11) +1");
    expect(text).toContain("orchestrate (line 20)");
  });
});

test("document cells keep their table gutter and explain an incomplete range", () => {
  expect(
    formatZoomText("costs.xlsx", {
      name: "Budget!B12",
      kind: "document_cells",
      range: { start_line: 15, end_line: 15 },
      content: "| Row | B |\n| --- | --- |\n| 12 | 42 |\n",
      document_notice: "Shown: B12. The sheet has no cells beyond that.",
    }),
  ).toBe(
    "costs.xlsx [Budget!B12]\n\n| Row | B |\n| --- | --- |\n| 12 | 42 |\nShown: B12. The sheet has no cells beyond that.",
  );
});

test("document scan warning sits under the page marker without shifting the gutter", () => {
  expect(
    formatZoomText("receipt.pdf", {
      name: "page 4",
      kind: "document",
      range: { start_line: 20, end_line: 21 },
      content: "── [page 4, read from a scan] ──\nAlder lanterns\n",
      document_scan_warning_line: 20,
      document_scan_warning: "Text from a scan can have wrong letters and numbers.",
    }),
  ).toBe(
    "receipt.pdf:20-21 [document page 4]\n\n20: ── [page 4, read from a scan] ──\nText from a scan can have wrong letters and numbers.\n21: Alder lanterns",
  );
});
