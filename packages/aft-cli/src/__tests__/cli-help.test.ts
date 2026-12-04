import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { CLI_LEVELS } from "../lib/argv.js";
import { getAftBinaryName } from "../lib/paths.js";
import { getSelfVersion } from "../lib/self-version.js";

function run(args: readonly string[], native?: { command: string; body: string }) {
  const home = mkdtempSync(join(tmpdir(), "aft-cli-help-"));
  try {
    const cache = join(home, "cache");
    if (native) {
      const bin = join(cache, "bin", `v${getSelfVersion()}`);
      mkdirSync(bin, { recursive: true });
      copyFileSync(process.execPath, join(bin, getAftBinaryName()));
      writeFileSync(join(home, native.command), native.body);
    }
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(new URL("../index.ts", import.meta.url)), ...args],
      {
        cwd: home,
        env: {
          HOME: home,
          USERPROFILE: home,
          XDG_CONFIG_HOME: join(home, "config"),
          XDG_DATA_HOME: join(home, "data"),
          XDG_STATE_HOME: join(home, "state"),
          XDG_CACHE_HOME: join(home, "cache"),
          AFT_CACHE_DIR: cache,
          // The published CLI runs as JavaScript; Bun's test runtime must not cache transpiled TS here.
          BUN_RUNTIME_TRANSPILER_CACHE_PATH: "0",
        },
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        timeout: 5000,
      },
    );
    if (result.error) throw result.error;
    return { ...result, files: readdirSync(home) };
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
}

test("CLI help walks every command without writing to HOME", () => {
  for (const level of CLI_LEVELS) {
    const { path } = level;
    for (const spelling of [path, ...("aliases" in level ? level.aliases : [])]) {
      const selector = spelling ? spelling.split(" ") : [];
      for (const args of [
        [...selector, "--help"],
        [...selector, "--unknown", "-h", "ignored"],
      ]) {
        const label = args.join(" ");
        const result = run(args);
        expect(result.status, `${label}: ${result.stderr}`).toBe(0);
        expect(result.stderr, label).toBe("");
        const usage = `Usage: npx @cortexkit/aft ${path}`.trimEnd();
        const synopsis = result.stdout.split("\n")[0];
        expect(
          synopsis === usage ||
            synopsis?.startsWith(`${usage} [`) ||
            synopsis?.startsWith(`${usage} <`) ||
            synopsis?.startsWith(`${usage} --`),
          label,
        ).toBe(true);
        expect(result.stdout, label).toContain(level.description);
        expect(result.files, label).toEqual([]);
      }
    }
  }
});

test("CLI refusals name the offending option and the command's help", () => {
  const cases = [
    [[], ["--json"], "--json"],
    [["version"], ["--wat"], "--wat"],
    [["setup"], ["--harness", "bad"], "--harness"],
    [["doctor", "lsp"], ["--json", "file.ts"], "--json"],
    [["doctor", "filters", "trust"], ["--show", "name"], "--show"],
    [["doctor", "filters"], ["--show"], "--show"],
    [["doctor", "reset-build-breaker"], ["--root", "--bad"], "--bad"],
    [["cache", "clean-old"], ["--yes", "--yes"], "--yes"],
  ] as const;
  for (const [path, args, offender] of cases) {
    const result = run([...path, ...args]);
    expect(result.status, result.stderr).toBe(2);
    expect(result.stdout).toBe("");
    expect(result.stderr).toContain(offender);
    expect(result.stderr).toContain(["npx @cortexkit/aft", ...path, "--help"].join(" "));
    expect(result.files).toEqual([]);
  }
});

test("doctor --reconfigure --plan writes one plan document without its interactive intro", () => {
  const result = run(["doctor", "--reconfigure", "--plan"], {
    command: "setup",
    body: `if (process.argv[2] !== "--plan") process.exit(9);
           console.log(JSON.stringify({ plan_version: 1, features: [] }));`,
  });
  expect(result.status, result.stderr).toBe(0);
  expect(result.stderr).toBe("");
  expect(JSON.parse(result.stdout)).toEqual({ plan_version: 1, features: [] });
});

test("doctor --profile --json uses the wrapper's help in JSON errors", () => {
  const invalid = run(["doctor", "--profile", "--unknown", "--json"]);
  expect(invalid.status).toBe(2);
  expect(invalid.stderr).toBe("");
  expect(JSON.parse(invalid.stdout)).toEqual({
    error: "Unknown option '--unknown'.",
    help: "npx @cortexkit/aft doctor --profile --help",
  });

  const nativeFailure = run(["doctor", "--profile", "--writes", "--json"], {
    command: "profile",
    body: 'console.error("no daemon is connected"); process.exitCode = 1;',
  });
  expect(nativeFailure.status).toBe(1);
  expect(nativeFailure.stderr).toBe("");
  expect(JSON.parse(nativeFailure.stdout)).toEqual({
    error: "no daemon is connected",
    help: "npx @cortexkit/aft doctor --profile --help",
  });
});
