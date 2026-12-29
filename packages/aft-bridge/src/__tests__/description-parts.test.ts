import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  type DescriptionParts,
  deleteBackupParts,
  renderDescription,
  writeBackupParts,
} from "../description-parts.js";

const vectors = JSON.parse(
  readFileSync(
    new URL("../../../../test-vectors/tool-description-parts.json", import.meta.url),
    "utf8",
  ),
) as { served: string[]; parts: DescriptionParts; expected: string }[];

for (const { served, parts, expected } of vectors) {
  test(`description parts with [${served.join(", ")}]`, () => {
    const alias: Record<string, string> = { ast_search: "ast_grep_search" };
    const actual = renderDescription(parts, (key) =>
      served.find((name) => name === key || name === alias[key] || name === `aft_${key}`),
    );
    expect(actual).toBe(expected);
  });
}

test("write and delete mention local history without naming an unoffered recovery tool", () => {
  const omitSafety = () => undefined;
  const nameSafety = (tool: string) => (tool === "safety" ? "safety" : undefined);

  expect(renderDescription(writeBackupParts(), nameSafety)).toBe(
    "Existing files are backed up before overwriting (undo via safety), unless local history is off.",
  );
  expect(renderDescription(writeBackupParts(), omitSafety)).toBe(
    "Existing files are backed up before overwriting, unless local history is off.",
  );
  expect(renderDescription(deleteBackupParts(false), nameSafety)).toStartWith(
    "Each file is backed up before deletion (use safety undo to recover any of them). If local history is off, a deletion is final. ",
  );
  expect(renderDescription(deleteBackupParts(false), omitSafety)).toStartWith(
    "Each file is backed up before deletion. If local history is off, a deletion is final. ",
  );
});
