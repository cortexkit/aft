import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";

function run(args: readonly string[]) {
  const home = mkdtempSync(join(tmpdir(), "aft-cli-help-"));
  try {
    const result = spawnSync(process.execPath, [fileURLToPath(new URL("../index.ts", import.meta.url)), ...args], {
      cwd: home,
      env: {
        HOME: home,
        USERPROFILE: home,
        XDG_CONFIG_HOME: join(home, "config"),
        XDG_DATA_HOME: join(home, "data"),
        XDG_STATE_HOME: join(home, "state"),
        XDG_CACHE_HOME: join(home, "cache"),
      },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      timeout: 5000,
    });
    if (result.error) throw result.error;
    return { ...result, files: readdirSync(home) };
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
}

test("CLI help walks every command without writing to HOME", () => {
  for (const path of [
    "", "version", "setup", "index", "backups", "backups purge", "cache", "cache prune-legacy",
    "cache clean-old", "doctor", "doctor --profile", "doctor lsp", "doctor filters",
    "doctor filters trust", "doctor filters untrust", "doctor reset-build-breaker", "doctor --fix",
    "doctor --clear", "doctor --force", "doctor --issue", "doctor --reconfigure",
  ]) {
    for (const flag of ["--help", "-h"]) {
      const args = [...(path ? path.split(" ") : []), flag];
      const result = run(args);
      expect(result.status, `${args.join(" ")}: ${result.stderr}`).toBe(0);
      expect(result.stderr, args.join(" ")).toBe("");
      const usage = `Usage: npx @cortexkit/aft ${path}`.trimEnd();
      expect(result.stdout.split("\n").some((line) => line === usage || line.startsWith(`${usage} `)), args.join(" ")).toBe(true);
      expect(result.files, args.join(" ")).toEqual([]);
    }
  }
});
