import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { type DescriptionParts, renderDescription } from "../description-parts.js";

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
