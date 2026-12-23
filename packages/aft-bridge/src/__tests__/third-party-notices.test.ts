import { expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const packageRoot = fileURLToPath(new URL("../../", import.meta.url));

test("the package ships the notices for the code taken from other projects", async () => {
  const manifest = JSON.parse(await readFile(join(packageRoot, "package.json"), "utf8")) as {
    files?: string[];
    scripts: Record<string, string>;
  };
  expect(manifest.files).toContain("THIRD-PARTY-NOTICES.txt");
  // tsc copies no dependency into dist. A bundler would, and then the build has
  // to run scripts/bundled-notices.mjs as the plugins do.
  expect(manifest.scripts.build).toBe("tsc");
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("https://github.com/anomalyco/opencode\n");
  expect(notices).toContain("Copyright (c) 2025 opencode\n");
  expect(notices).toContain("Copyright (c) 2025 YeonGyu Kim\n");
  expect(notices.match(/Permission is hereby granted, free of charge/g)).toHaveLength(2);
});
