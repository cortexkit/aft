import { expect, test } from "bun:test";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { packageNotice } from "../../../../scripts/bundled-notices.mjs";
import { bundleWithNotice } from "../../../../scripts/lib/bundled-notices-check.mjs";

const packageRoot = fileURLToPath(new URL("../../", import.meta.url));

test("the package ships its notice, which points to the one beside the bundle", async () => {
  const manifest = JSON.parse(await readFile(join(packageRoot, "package.json"), "utf8")) as {
    files?: string[];
  };
  expect(manifest.files).toContain("THIRD-PARTY-NOTICES.txt");
  const notices = await readFile(join(packageRoot, "THIRD-PARTY-NOTICES.txt"), "utf8");
  expect(notices).toContain("dist/THIRD-PARTY-NOTICES.txt");
});

test("the notice beside the bundle names every package that the build copied into it", () => {
  const { files, notice, packages } = bundleWithNotice(packageRoot);
  // The bundler's path comments, not the script's own list, say what was copied.
  expect(packages.map((name) => name.replace(/ [^ ]+$/, ""))).toContain("@clack/prompts");
  expect(packages.filter((name) => !notice.includes(`\n${name}\n`))).toEqual([]);
  expect(notice).toContain("Two helpers of AFT's program downloader");
  // The metafile only feeds the notice and must not be published.
  expect(files).not.toContain("meta.json");
});

test("a bundled package without a license file stops the build unless we know its license", async () => {
  const folder = await mkdtemp(join(tmpdir(), "aft-no-license-"));
  try {
    const notice = (name: string, license: string) =>
      packageNotice({ folder, manifest: { name, version: "1.2.3", license } });
    expect(() => notice("example", "MIT")).toThrow(
      "example 1.2.3 (MIT) is in the bundle but has no license file",
    );
    expect(notice("@opencode-ai/plugin", "MIT")).toContain("Copyright (c) 2025 opencode\n");
    // A new license must be looked up again.
    expect(() => notice("@opencode-ai/plugin", "Apache-2.0")).toThrow("has no license file");
  } finally {
    await rm(folder, { recursive: true, force: true });
  }
});
