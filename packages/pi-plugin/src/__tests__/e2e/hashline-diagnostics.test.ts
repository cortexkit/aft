/// <reference path="../../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { createHarness, prepareBinary, writeFixture } from "./helpers.js";

const binary = await prepareBinary();
const stagedFakeLsp = process.env.AFT_TEST_FAKE_LSP_BINARY;
const fakeLsp =
  stagedFakeLsp ??
  resolve(
    dirname(binary.binaryPath ?? "."),
    process.platform === "win32" ? "fake-lsp-server.exe" : "fake-lsp-server",
  );
const maybeDescribe =
  binary.binaryPath && (stagedFakeLsp || existsSync(fakeLsp)) ? describe : describe.skip;

// Build aft-test-fake-lsp-server alongside aft, or point AFT_TEST_FAKE_LSP_BINARY at it.
maybeDescribe("Pi hashline diagnostics (standalone bridge)", () => {
  test("the hoisted edit puts fresh diagnostics next to the returned tag", async () => {
    expect(existsSync(fakeLsp), `fake LSP binary not found: ${fakeLsp}`).toBe(true);
    const harness = await createHarness(binary, {
      noFixtures: true,
      config: {
        edit_mode: "hashline",
        lsp: {
          diagnostics_on_edit: true,
          servers: {
            "hashline-test": {
              binary: fakeLsp,
              extensions: ["hashline-test"],
              args: [],
              root_markers: ["package.json"],
              disabled: false,
            },
          },
        },
      },
    });
    try {
      const path = "target.hashline-test";
      await writeFixture(harness, "package.json", "{}\n");
      const initial = await harness.callTool("write", { path, content: "before\n" });
      expect(harness.text(initial)).toContain("test diagnostic error");
      const read = await harness.callTool("read", { path, with_hashline_tag: true });
      const { hashline_tag: tag } = read.details as { hashline_tag: string };
      expect(tag).toMatch(/^[0-9A-F]{4}$/);

      const reply = await harness.callTool("edit", { patch: `[${path}#${tag}]\nPUT 1:\n+after` });
      const text = harness.text(reply);
      expect(text).toMatch(/\[target\.hashline-test#[0-9A-F]{4}\]/);
      expect(text).toContain(
        "LSP errors detected, please fix:\n  Line 3: test diagnostic after change",
      );
      expect(text).not.toContain("test diagnostic error");
    } finally {
      await harness.cleanup();
    }
  });
});
