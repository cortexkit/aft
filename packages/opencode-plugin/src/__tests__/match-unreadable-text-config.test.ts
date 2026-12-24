import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { applyLiveConfigKeys } from "@cortexkit/aft-bridge";
import {
  loadAftConfig as loadPiConfig,
  AftConfigSchema as PiConfigSchema,
} from "../../../pi-plugin/src/config.js";
import { AftConfigSchema, loadAftConfig, resolveBashConfig } from "../config";
import { OPENCODE_LIVE_CONFIG_KEYS } from "../config-live-reload";

test("the setting is a boolean, off by default, and published in both schema blocks", () => {
  for (const schema of [AftConfigSchema, PiConfigSchema]) {
    expect(schema.safeParse({ bash: { match_unreadable_text: "true" } }).success).toBe(false);
    expect(schema.parse({ bash: {} }).bash).toEqual({});
  }
  for (const bash of [undefined, true, false, {}]) {
    expect(resolveBashConfig({ bash } as never).match_unreadable_text).toBe(false);
  }
  const schema = JSON.parse(
    readFileSync(new URL("../../../../assets/aft.schema.json", import.meta.url), "utf8"),
  );
  for (const properties of [
    schema.properties.bash.properties,
    schema.properties.harnesses.additionalProperties.properties.bash.properties,
  ]) {
    expect(properties.match_unreadable_text).toMatchObject({ type: "boolean", default: false });
  }
});

test("a change of the user config applies to the next command", () => {
  const on = { bash: { match_unreadable_text: true } } as never;
  const { config, applied } = applyLiveConfigKeys({} as never, on, OPENCODE_LIVE_CONFIG_KEYS);
  expect(applied).toEqual(["bash.match_unreadable_text"]);
  expect(resolveBashConfig(config).match_unreadable_text).toBe(true);
});

test("each plugin reports a value in a project config", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-match-unreadable-warning-"));
  mkdirSync(join(dir, "project/.cortexkit"), { recursive: true });
  writeFileSync(
    join(dir, "project/.cortexkit/aft.jsonc"),
    JSON.stringify({ bash: { match_unreadable_text: true } }),
  );
  try {
    for (const config of ["../config.ts", "../../../pi-plugin/src/config.ts"]) {
      const module = new URL(config, import.meta.url).pathname;
      const script = `const { loadAftConfig } = await import(${JSON.stringify(module)});
        console.log(JSON.stringify(loadAftConfig(${JSON.stringify(join(dir, "project"))})));`;
      const env = { ...process.env, HOME: dir, XDG_CONFIG_HOME: dir, AFT_LOG_STDERR: "1" };
      const result = spawnSync(process.execPath, ["-e", script], { encoding: "utf8", env });
      expect(JSON.parse(result.stdout).bash?.match_unreadable_text).toBeUndefined();
      expect(result.stderr).toContain("Ignoring bash.match_unreadable_text from project config");
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("only the user config can set it, also through a harness block", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-match-unreadable-config-"));
  const savedXdg = process.env.XDG_CONFIG_HOME;
  const savedOpenCode = process.env.OPENCODE_CONFIG_DIR;
  process.env.XDG_CONFIG_HOME = dir;
  delete process.env.OPENCODE_CONFIG_DIR;
  const project = join(dir, "project");
  mkdirSync(join(dir, "cortexkit"), { recursive: true });
  mkdirSync(join(project, ".cortexkit"), { recursive: true });
  try {
    for (const [harness, load] of [
      ["opencode", loadAftConfig],
      ["pi", loadPiConfig],
    ] as const) {
      const wrap = (value: boolean, nested: boolean) => {
        const bash = { match_unreadable_text: value };
        return JSON.stringify(nested ? { harnesses: { [harness]: { bash } } } : { bash });
      };
      for (const nested of [false, true]) {
        for (const user of [undefined, true, false]) {
          for (const value of [true, false]) {
            writeFileSync(
              join(dir, "cortexkit/aft.jsonc"),
              user === undefined ? "{}" : wrap(user, nested),
            );
            writeFileSync(join(project, ".cortexkit/aft.jsonc"), wrap(value, nested));
            const bash = load(project).bash as { match_unreadable_text?: boolean } | undefined;
            expect(bash?.match_unreadable_text).toBe(user);
          }
        }
      }
    }
  } finally {
    if (savedXdg === undefined) delete process.env.XDG_CONFIG_HOME;
    else process.env.XDG_CONFIG_HOME = savedXdg;
    if (savedOpenCode === undefined) delete process.env.OPENCODE_CONFIG_DIR;
    else process.env.OPENCODE_CONFIG_DIR = savedOpenCode;
    rmSync(dir, { recursive: true, force: true });
  }
});
