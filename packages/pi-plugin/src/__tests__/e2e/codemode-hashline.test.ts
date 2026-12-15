/// <reference path="../../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { forgetToolCall } from "../../nested-calls.js";
import { handleToolCall } from "../../tool-hooks.js";
import { makeExtContext } from "../tool-test-utils.js";
import {
  type AgentToolResultLike,
  createHarness,
  type Harness,
  prepareBinary,
  writeFixture,
} from "./helpers.js";

const binary = await prepareBinary();
const maybeDescribe = binary.binaryPath ? describe : describe.skip;

function toolCaller(harness: Harness, parentToolCallId: string) {
  const ctx = makeExtContext(harness.tempDir, parentToolCallId);
  let nextCall = 0;
  return async (name: string, args: Record<string, unknown>) => {
    const toolCallId = `${parentToolCallId}/${++nextCall}`;
    handleToolCall({ toolCallId, parentToolCallId });
    try {
      return (await harness.tools
        .get(name)!
        .execute(toolCallId, args, undefined, undefined, ctx)) as AgentToolResultLike & {
        structuredContent?: unknown;
      };
    } finally {
      forgetToolCall(toolCallId);
    }
  };
}

maybeDescribe("Pi code-mode Hashline reads (real bridge)", () => {
  test("a script edits with its read tag but cannot replay the patch", async () => {
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: { edit_mode: "hashline" },
    });
    try {
      const path = "target.txt";
      const file = await writeFixture(harness, path, "before\n");
      const call = toolCaller(harness, "hashline-script");

      expect((await call("read", { path })).structuredContent).toBe("before\n");
      const reply = await call("read", { path, with_hashline_tag: true });
      const { text, hashline_tag } = reply.structuredContent as {
        text: string;
        hashline_tag: string;
      };
      expect(text).toBe("before\n");
      expect(hashline_tag).toMatch(/^[0-9A-F]{4}$/);
      expect(reply.details).toMatchObject({ hashline_tag });
      expect(harness.text(reply)).toContain(`target.txt#${hashline_tag}]\n1:before`);

      const patch = `[${path}#${hashline_tag}]\nPUT 1:\n+after`;
      await call("edit", { patch });
      expect(await readFile(file, "utf8")).toBe("after\n");
      await expect(call("edit", { patch })).rejects.toThrow("Phase-1 baseline");
      expect(await readFile(file, "utf8")).toBe("after\n");
    } finally {
      await harness.cleanup();
    }
  });

  test("a script edits the last returned row of a truncated tagged read", async () => {
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: { edit_mode: "hashline" },
    });
    try {
      const path = "many.txt";
      const payload = "x".repeat(95);
      const rows = Array.from(
        { length: 500 },
        (_, index) => `${String(index + 1).padStart(3, "0")} ${payload}`,
      );
      const file = await writeFixture(harness, path, `${rows.join("\n")}\n`);
      const call = toolCaller(harness, "hashline-last-row");

      const reply = await call("read", {
        path,
        startLine: 1,
        endLine: rows.length,
        with_hashline_tag: true,
      });
      const { text, hashline_tag } = reply.structuredContent as {
        text: string;
        hashline_tag: string;
      };
      const returnedRows = text.split("\n").filter((line) => line.endsWith(payload));
      expect(returnedRows.length).toBeGreaterThan(0);
      expect(returnedRows.length).toBeLessThan(rows.length);
      expect(reply.details).toMatchObject({
        start_line: 1,
        end_line: returnedRows.length,
        lines_read: returnedRows.length,
        truncated: true,
        complete: false,
      });

      const last = returnedRows.length;
      await call("edit", {
        patch: `[${path}#${hashline_tag}]\nPUT ${last}:\n+after`,
      });
      const saved = (await readFile(file, "utf8")).split("\n");
      expect(saved[last - 1]).toBe("after");
      expect(saved[last]).toBe(rows[last]);
    } finally {
      await harness.cleanup();
    }
  });

  test("raw-text truncation continues after the text's last row", async () => {
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: { edit_mode: "hashline" },
    });
    try {
      const path = "budget.txt";
      const wide = "w".repeat(1024 * 1024 - 4);
      await writeFixture(harness, path, `before\r\n${wide}\r\nafter\n`);
      const call = toolCaller(harness, "hashline-raw-budget");

      const reply = await call("read", { path, with_hashline_tag: true });
      const { text } = reply.structuredContent as { text: string };
      expect(text).toBe(
        "before\r\n... (output truncated at 1024KB, use startLine/endLine to read sections)",
      );
      expect(reply.details).toMatchObject({
        start_line: 1,
        end_line: 1,
        lines_read: 1,
        truncated: true,
        complete: false,
      });
    } finally {
      await harness.cleanup();
    }
  });

  test("an oversized first row leaves the tagged read at the requested offset", async () => {
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: { edit_mode: "hashline" },
    });
    try {
      const path = "oversized.txt";
      await writeFixture(harness, path, `${"before\n".repeat(9)}${"x".repeat(2 * 1024 * 1024)}\n`);
      const call = toolCaller(harness, "hashline-empty-page");

      const reply = await call("read", { path, offset: 10, limit: 1, with_hashline_tag: true });
      expect(reply.structuredContent).toMatchObject({
        text: "... (output truncated at 1024KB, use startLine/endLine to read sections)",
      });
      expect(reply.details).toMatchObject({
        start_line: 10,
        end_line: 9,
        lines_read: 0,
        truncated: true,
        complete: false,
      });
      const agentText = harness.text(reply);
      expect(agentText).toContain("lines 10-10 are not addressable)");
      expect(agentText).not.toContain("10-9");
    } finally {
      await harness.cleanup();
    }
  });
});
