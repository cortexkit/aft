import { expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { bundleWithNotice } from "../../../../scripts/lib/bundled-notices-check.mjs";

const packageRoot = fileURLToPath(new URL("../../", import.meta.url));

// The description of apply_patch uses OpenAI Codex's text, whose license asks
// for its copy and copyright line beside it.
test("the package ships the notice for Codex's patch text", async () => {
  const manifest = JSON.parse(await readFile(join(packageRoot, "package.json"), "utf8")) as {
    files?: string[];
  };
  expect(manifest.files).toContain("THIRD-PARTY-NOTICES.txt");
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("Copyright 2025 OpenAI");
  expect(notices).toContain("Apache License");
  expect(notices).toContain("END OF TERMS AND CONDITIONS");
});

// The descriptions of the two code pattern tools started from the text of
// oh-my-opencode, at a version under the MIT license.
test("the package ships the notice for the code pattern tools' descriptions", async () => {
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("Copyright (c) 2025 YeonGyu Kim");
  expect(notices).toContain("Permission is hereby granted, free of charge");
});

test("the package ships the notices for the other code taken from OpenCode and its plugins", async () => {
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("AFT's patch parser follows Codex's parser");
  expect(notices).toContain("Copyright (c) 2025 opencode\n");
  expect(notices).toContain("https://github.com/alvinunreal/oh-my-opencode-slim");
  // oh-my-opencode-slim's license names no owner after the year.
  expect(notices).toContain("Copyright (c) 2025\n");
  expect(notices).toContain("The check for plugin updates contains parts");
});

test("the notice beside the bundle names every package that the build copied into it", () => {
  const { files, notice, packages } = bundleWithNotice(packageRoot);
  // The bundler's path comments, not the script's own list, say what was copied.
  expect(packages.map((name) => name.replace(/ [^ ]+$/, ""))).toContain("@opencode-ai/plugin");
  expect(packages.filter((name) => !notice.includes(`\n${name}\n`))).toEqual([]);
  expect(notice).toContain("Copyright JS Foundation and other contributors");
  // The metafile only feeds the notice and must not be published.
  expect(files).not.toContain("meta.json");
});
