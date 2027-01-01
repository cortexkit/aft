import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { versionedBinaryPath } from "@cortexkit/aft-bridge";
import { CLI_LEVELS } from "../lib/argv.js";
import { getSelfVersion } from "../lib/self-version.js";

function run(args: readonly string[], native?: { command: string; body: string }) {
  const home = mkdtempSync(join(tmpdir(), "aft-cli-help-"));
  try {
    const cache = join(home, "cache");
    if (native) {
      const binary = versionedBinaryPath(join(cache, "bin"), getSelfVersion());
      mkdirSync(dirname(binary), { recursive: true });
      copyFileSync(process.execPath, binary);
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
          AFT_STORAGE_DIR: join(home, "storage"),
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

test("each CLI command level refuses an unknown option without writing to HOME", () => {
  for (const level of CLI_LEVELS) {
    const command = ["npx @cortexkit/aft", level.path].filter(Boolean).join(" ");
    for (const spelling of [level.path, ...("aliases" in level ? level.aliases : [])]) {
      const args = spelling ? spelling.split(" ") : [];
      const result = run([...args, "--frobnicate"]);
      expect(result.status, command).toBe(2);
      expect(result.stdout, command).toBe("");
      expect(result.stderr, command).toBe(`Unknown option '--frobnicate'; see ${command} --help\n`);
      expect(result.files, command).toEqual([]);
    }
  }
});

test("unknown subcommands name their parent help and take no action", () => {
  for (const path of ["", "backups", "cache", "doctor", "doctor filters"]) {
    const command = ["npx @cortexkit/aft", path].filter(Boolean).join(" ");
    const result = run([...(path ? path.split(" ") : []), "oops\nnext"]);
    expect(result.status, command).toBe(2);
    expect(result.stdout, command).toBe("");
    expect(result.stderr, command).toBe(`Unknown command 'oops\\nnext'; see ${command} --help\n`);
    expect(result.files, command).toEqual([]);
  }
});

test("an earlier bad value does not hide a stray option", () => {
  const result = run(["doctor", "--harness", "bad", "--stray\nextra"]);
  expect(result.status).toBe(2);
  expect(result.stdout).toBe("");
  expect(result.stderr).toBe(
    "Unknown option '--stray\\nextra'; see npx @cortexkit/aft doctor --help\n",
  );
  expect(result.files).toEqual([]);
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
  expect(invalid.stdout.split("\n")).toHaveLength(2);
  expect(invalid.files).toEqual([]);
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

test("a plan with an unknown option prints one JSON refusal before any work", () => {
  const result = run(["doctor", "--reconfigure", "--plan", "--unknown"]);
  expect(result.status).toBe(2);
  expect(result.stderr).toBe("");
  expect(result.stdout.split("\n")).toHaveLength(2);
  expect(JSON.parse(result.stdout)).toEqual({
    error: "Unknown option '--unknown'.",
    help: "npx @cortexkit/aft doctor --reconfigure --help",
  });
  expect(result.files).toEqual([]);
});
