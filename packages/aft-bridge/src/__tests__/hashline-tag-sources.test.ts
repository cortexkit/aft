/// <reference path="../bun-test.d.ts" />
import { expect, test } from "bun:test";
import { hashlineTagSourceSentence } from "../hashline-tag-sources.js";

test("hashline guidance names only the available sources and navigation tools", () => {
  for (const [omitted, lookAlikes] of [
    [undefined, "`aft_zoom`, `aft_outline`, `grep`, `aft_search`, and conflict snippets"],
    ["aft_zoom", "`aft_outline`, `grep`, `aft_search`, and conflict snippets"],
    ["aft_outline", "`aft_zoom`, `grep`, `aft_search`, and conflict snippets"],
    ["aft_search", "`aft_zoom`, `aft_outline`, `grep`, and conflict snippets"],
  ] as const) {
    const tail = `${lookAlikes} do not. After navigation, call \`read\` on every file and range the patch addresses.`;
    const isRegistered = (name: string) => name !== omitted;
    expect(hashlineTagSourceSentence(false, isRegistered)).toBe(
      `Only \`read\` mint hashline tags. ${tail}`,
    );
    expect(hashlineTagSourceSentence(true, isRegistered)).toBe(
      `Only \`read\` (and accepted AFT \`cat\`/\`head\`/\`tail\` rewrites) mint hashline tags. ${tail}`,
    );
  }
});
