import { expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { bundleWithNotice } from "../../../../scripts/lib/bundled-notices-check.mjs";

const packageRoot = fileURLToPath(new URL("../../", import.meta.url));

// The descriptions of the two code pattern tools started from the text of
// oh-my-opencode, at a version under the MIT license.
test("the package ships the notice for the code pattern tools' descriptions", async () => {
  const manifest = JSON.parse(await readFile(join(packageRoot, "package.json"), "utf8")) as {
    files?: string[];
  };
  expect(manifest.files).toContain("THIRD-PARTY-NOTICES.txt");
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("Copyright (c) 2025 YeonGyu Kim");
  expect(notices).toContain("Permission is hereby granted, free of charge");
});

test("the package ships the notice for the parts adapted from Pi's own tools", async () => {
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("AFT's formatting of edit diffs");
  expect(notices).toContain("Copyright (c) 2026 Earendil Inc.\nCopyright (c) 2025 Mario Zechner\n");
});

test("the notice beside the bundle names every package that the build copied into it", () => {
  const { files, notice, packages } = bundleWithNotice(packageRoot);
  // The bundler's path comments, not the script's own list, say what was copied.
  expect(packages.map((name) => name.replace(/ [^ ]+$/, ""))).toContain("@earendil-works/pi-tui");
  expect(packages.filter((name) => !notice.includes(`\n${name}\n`))).toEqual([]);
  expect(notice).toContain("Copyright JS Foundation and other contributors");
  // The metafile only feeds the notice and must not be published.
  expect(files).not.toContain("meta.json");
});
