/**
 * Renderer coverage for aft_safety.
 */

/// <reference path="../bun-test.d.ts" />

import { describe, expect, test } from "bun:test";
import { renderSafetyCall, renderSafetyResult } from "../tools/safety.js";
import { makeContext, makeResult, mockTheme, renderToString } from "./render-test-helpers.js";

describe("safety renderer", () => {
  test("renderSafetyCall shows op and target", () => {
    const output = renderToString(
      renderSafetyCall(
        { op: "undo", path: "src/a.ts" },
        mockTheme,
        makeContext({ op: "undo", path: "src/a.ts" }),
      ),
    );
    expect(output).toContain("safety");
    expect(output).toContain("undo");
    expect(output).toContain("src/a.ts");
  });

  test("renderSafetyResult formats undo/history/checkpoint/list", () => {
    const undo = renderToString(
      renderSafetyResult(
        makeResult("", { path: "src/a.ts", backup_id: "b1" }),
        { op: "undo", path: "src/a.ts" },
        mockTheme,
        makeContext({ op: "undo", path: "src/a.ts" }),
      ),
    );
    const history = renderToString(
      renderSafetyResult(
        makeResult("", {
          file: "src/a.ts",
          entries: [{ backup_id: "b1", timestamp: 1_700_000_000, description: "pre-edit" }],
        }),
        { op: "history", path: "src/a.ts" },
        mockTheme,
        makeContext({ op: "history", path: "src/a.ts" }),
      ),
    );
    const checkpoint = renderToString(
      renderSafetyResult(
        makeResult("", {
          name: "cp1",
          file_count: 2,
          skipped: [{ file: "missing.ts", error: "not found" }],
          durability:
            "checkpoint is stored on disk across restarts for 14 days; contents may include secrets",
        }),
        { op: "checkpoint", name: "cp1" },
        mockTheme,
        makeContext({ op: "checkpoint", name: "cp1" }),
      ),
    );
    const list = renderToString(
      renderSafetyResult(
        makeResult("", {
          checkpoints: [{ name: "cp1", file_count: 2, created_at: 1_700_000_000 }],
        }),
        { op: "list" },
        mockTheme,
        makeContext({ op: "list" }),
      ),
    );

    expect(undo).toContain("backup b1");
    expect(history).toContain("pre-edit");
    expect(checkpoint).toContain("skipped");
    expect(checkpoint).toContain("checkpoint is stored on disk across restarts for 14 days");
    expect(checkpoint).toContain("contents may include secrets");
    expect(list).toContain("cp1");
  });

  test("renderSafetyResult names the checkpoint that kept the overwritten content", () => {
    const args = { op: "restore", name: "before" };
    const saved = "external-change-a.ts-1700000000000000000";
    const output = renderToString(
      renderSafetyResult(
        makeResult("", { name: "before", file_count: 1, pre_restore_checkpoint: saved }),
        args,
        mockTheme,
        makeContext(args),
      ),
    );
    expect(output).toContain(`the content before the restore is saved as checkpoint '${saved}'`);
  });

  const purgeAdvice =
    "An earlier move, archive or backup of this chat may still hold one. If the file held a secret, change that secret.";
  const completePurge =
    "This cannot be undone: the copies are gone from the undo history on this computer.";
  const partialPurge = "This cannot be undone.";
  const purgeCases = [
    {
      name: "complete with removals",
      response: { complete: true, undo_entries_removed: 3 },
      incomplete: false,
      footer: `${completePurge} ${purgeAdvice}`,
    },
    {
      name: "incomplete with undo removals",
      response: { complete: false, undo_entries_removed: 3 },
      incomplete: true,
      footer: `${partialPurge} ${purgeAdvice}`,
    },
    {
      name: "checkpoint-only removals with a reported failure",
      response: {
        complete: true,
        checkpoints_pruned: [{ name: "pre-edit", files_removed: 1 }],
      },
      incomplete: true,
      footer: `${partialPurge} ${purgeAdvice}`,
    },
    {
      name: "incomplete without removals",
      response: { complete: false },
      incomplete: true,
      footer: purgeAdvice,
    },
    {
      name: "complete without removals",
      response: { complete: true },
      incomplete: false,
      footer: purgeAdvice,
    },
  ];
  for (const { name, response, incomplete, footer } of purgeCases) {
    test(`renderSafetyResult explains local purge scope: ${name}`, () => {
      const args = { op: "purge", path: "secret.env" };
      const headerColors: string[] = [];
      const theme = {
        ...mockTheme,
        fg(color: string, text: string) {
          if (text === "purged") headerColors.push(color);
          return text;
        },
      } as typeof mockTheme;
      const output = renderToString(
        renderSafetyResult(
          makeResult("", {
            path: "secret.env",
            ...response,
            failures: incomplete
              ? [{ target: "checkpoint only-secret", error: "permission denied" }]
              : [],
          }),
          args,
          theme,
          makeContext(args),
        ),
      );
      expect(output).toContain("purged secret.env");
      expect(output).toContain(`undo backups removed ${response.undo_entries_removed ?? 0}`);
      expect(headerColors).toEqual([incomplete ? "warning" : "success"]);
      if (incomplete) {
        expect(output).toContain("purged secret.env (incomplete)");
        expect(output).toContain("not removed");
        expect(output).toContain("checkpoint only-secret: permission denied");
      } else {
        expect(output).not.toContain("(incomplete)");
        expect(output).not.toContain("not removed");
      }
      expect(output.split("\n").at(-1)?.trim()).toBe(footer);
    });
  }

  test("renderSafetyResult handles error and empty payloads", () => {
    const error = renderToString(
      renderSafetyResult(
        makeResult("no undo history"),
        { op: "undo", path: "src/a.ts" },
        mockTheme,
        makeContext({ op: "undo", path: "src/a.ts" }, { isError: true }),
      ),
    );
    const empty = renderToString(
      renderSafetyResult(
        makeResult("", {
          checkpoints: [],
          durability: "checkpoints persist on disk across restarts and expire after 14 days",
        }),
        { op: "list" },
        mockTheme,
        makeContext({ op: "list" }),
      ),
    );

    expect(error).toContain("no undo history");
    expect(empty).toContain("No checkpoints saved");
    expect(empty).toContain("checkpoints persist on disk across restarts and expire after 14 days");
  });
});
