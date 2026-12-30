import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { hostWildcardMatches } from "../bash-permissions.js";

const cases: {
  path: string;
  pattern: string;
  platform: NodeJS.Platform;
  matches: boolean;
}[] = JSON.parse(
  readFileSync(
    new URL("../../../../test-vectors/read-rule-wildcards.json", import.meta.url),
    "utf8",
  ),
);

for (const { path, pattern, platform, matches } of cases) {
  test(`host read rule: ${JSON.stringify(pattern)} against ${JSON.stringify(path)} on ${platform}`, () => {
    expect(hostWildcardMatches(path, pattern, platform)).toBe(matches);
  });
}
