/**
 * Test support: bundles a package with the commands of its own build script and
 * reports what the bundle contains, independently of bundled-notices.mjs.
 */

import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

// Bun starts each bundled file with a comment that holds its path.
const BUNDLED_FILE = /^\/\/ (.*node_modules[\\/](?:@[^\\/]+[\\/])?[^\\/]+)[\\/]/gm;

/** Returns the published notice, the files beside it and the bundled "name version" pairs. */
export function bundleWithNotice(packageFolder) {
  const manifest = JSON.parse(readFileSync(join(packageFolder, "package.json"), "utf8"));
  const steps = manifest.scripts.build
    .split("&&")
    .map((step) => step.trim().split(/\s+/))
    .filter((step) => step[0] === "bun" && (step[1] === "build" || /notices/.test(step[1])));
  const dist = mkdtempSync(join(tmpdir(), "aft-bundled-notices-"));
  try {
    for (const [, ...args] of steps) {
      const result = spawnSync(
        process.execPath,
        // Leave the real dist folder alone: other tests and a running host read it.
        args.map((arg) => arg.replace(/(^|=)dist(?=\/|$)/, (_, start) => `${start}${dist}`)),
        { cwd: packageFolder, encoding: "utf8" },
      );
      if (result.status !== 0) throw new Error(`${args.join(" ")}: ${result.stderr}`);
    }
    const files = readdirSync(dist, { recursive: true }).map(String);
    const packages = new Set();
    for (const file of files.filter((name) => name.endsWith(".js"))) {
      for (const [, folder] of readFileSync(join(dist, file), "utf8").matchAll(BUNDLED_FILE)) {
        const bundled = resolve(packageFolder, folder, "package.json");
        const { name, version } = JSON.parse(readFileSync(bundled, "utf8"));
        // Our own packages need no notice for themselves.
        if (!name.startsWith("@cortexkit/")) packages.add(`${name} ${version}`);
      }
    }
    return {
      files,
      notice: readFileSync(join(dist, "THIRD-PARTY-NOTICES.txt"), "utf8"),
      packages: [...packages].sort(),
    };
  } finally {
    rmSync(dist, { recursive: true, force: true });
  }
}
