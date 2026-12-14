/// <reference path="../../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { forgetToolCall } from "../../nested-calls.js";
import { handleToolCall } from "../../tool-hooks.js";
import { makeExtContext } from "../tool-test-utils.js";
import { type AgentToolResultLike, createHarness, prepareBinary, writeFixture } from "./helpers.js";

const binary = await prepareBinary();
const maybeDescribe = binary.binaryPath ? describe : describe.skip;

maybeDescribe("Pi code-mode Hashline reads (real bridge)", () => {
  test("a script edits with its read tag but cannot replay the patch", async () => {
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: { edit_mode: "hashline" },
    });
    try {
      const path = "target.txt";
      const file = await writeFixture(harness, path, "before\n");
      const ctx = makeExtContext(harness.tempDir, "hashline-script");
      let nextCall = 0;
      async function call(name: string, args: Record<string, unknown>) {
        const toolCallId = `hashline-script/${++nextCall}`;
        handleToolCall({ toolCallId, parentToolCallId: "hashline-script" });
        try {
          return (await harness.tools
            .get(name)!
            .execute(toolCallId, args, undefined, undefined, ctx)) as AgentToolResultLike & {
            structuredContent?: unknown;
          };
        } finally {
          forgetToolCall(toolCallId);
        }
      }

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
});
