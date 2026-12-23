import { expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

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
