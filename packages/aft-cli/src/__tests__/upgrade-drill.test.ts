import { unlinkSync } from "node:fs";
import { linkCachedExecutable } from "../../../aft-bridge/src/__tests__/test-utils/cached-executable.js";
/// <reference path="../bun-test.d.ts" />

/**
 * Regression tests for an upgrade: a 0.57-era user with an old config
 * and data upgraded to 0.58, then ran `doctor`, `doctor --fix` and `setup`.
 * Everything runs under a temporary HOME/XDG/AFT_CACHE_DIR and cwd so nothing
 * touches the operator's real config, cache or project.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { resolveCortexKitProjectConfigPath } from "@cortexkit/aft-bridge";
import {
  enterWindowsUserConfigFixture,
  writeSettingsFixture,
} from "../../../aft-bridge/src/__tests__/test-utils/windows-user-config.js";

import type { HarnessAdapter, HarnessConfigPaths } from "../adapters/types.js";
import { buildDoctorFixPlan, runDoctor } from "../commands/doctor.js";
import { runSetup } from "../commands/setup.js";
import { diagnoseOpenCodeLoad } from "../doctor/opencode.js";
import {
  collectDiagnosticIssues,
  collectDiagnostics,
  type DiagnosticReport,
  type HarnessDiagnostic,
} from "../lib/diagnostics.js";
import type { NativeResult } from "../lib/feature-plan.js";
import { AFT_SCHEMA_URL, ensureAftSchemaUrl } from "../lib/jsonc.js";
import { getOnnxLibraryName, ONNX_RUNTIME_VERSION } from "../lib/onnx.js";
import { findOnnxFixCandidates, runOnnxFix } from "../lib/onnx-fix.js";
import { getCortexKitStorageRoot } from "../lib/paths.js";
import { getSelfVersion } from "../lib/self-version.js";
import type { OpenCodeHostDetection } from "../setup/host-generation.js";
import {
  AFT_OPENCODE_PACKAGE,
  ensurePinnedPluginConfig,
  pinnedPluginEntry,
  pluginConfigNeedsUpdate,
} from "../setup/opencode-config.js";

const ENV_KEYS = [
  "HOME",
  "XDG_CONFIG_HOME",
  "XDG_CACHE_HOME",
  "XDG_DATA_HOME",
  "AFT_CACHE_DIR",
  "AFT_STORAGE_DIR",
] as const;
const savedEnv: Partial<Record<(typeof ENV_KEYS)[number], string | undefined>> = {};
const originalCwd = process.cwd();
const originalStdoutWrite = process.stdout.write;
const originalStderrWrite = process.stderr.write;
const originalLog = console.log;
let sandbox = "";
let userConfig = "";

beforeEach(() => {
  sandbox = mkdtempSync(join(tmpdir(), "aft-cli-upgrade-"));
  for (const key of ENV_KEYS) savedEnv[key] = process.env[key];
  process.env.HOME = join(sandbox, "home");
  process.env.XDG_CONFIG_HOME = join(sandbox, "config");
  process.env.XDG_CACHE_HOME = join(sandbox, "cache");
  process.env.XDG_DATA_HOME = join(sandbox, "data");
  process.env.AFT_CACHE_DIR = join(sandbox, "aft-cache");
  process.env.AFT_STORAGE_DIR = join(sandbox, "storage");
  mkdirSync(join(sandbox, "project"), { recursive: true });
  mkdirSync(process.env.HOME, { recursive: true });
  process.chdir(join(sandbox, "project"));
  userConfig = join(sandbox, "config", "cortexkit", "aft.jsonc");
  mkdirSync(join(sandbox, "config", "cortexkit"), { recursive: true });
});

afterEach(() => {
  process.chdir(originalCwd);
  for (const key of ENV_KEYS) {
    if (savedEnv[key] === undefined) delete process.env[key];
    else process.env[key] = savedEnv[key];
  }
  process.stdout.write = originalStdoutWrite;
  process.stderr.write = originalStderrWrite;
  console.log = originalLog;
});

function captureOutput(): string[] {
  const output: string[] = [];
  const capture = ((chunk: string | Uint8Array) => {
    output.push(String(chunk));
    return true;
  }) as typeof process.stdout.write;
  process.stdout.write = capture;
  process.stderr.write = capture as typeof process.stderr.write;
  console.log = (...args: unknown[]) => output.push(args.join(" "));
  return output;
}

function v1(): OpenCodeHostDetection {
  return {
    status: "v1",
    generations: ["v1"],
    evidence: [
      {
        generation: "v1",
        executable: "/fixture/opencode",
        version: "1.18.32",
        runtime: "node",
        modernV1: true,
      },
    ],
  };
}

function v2(): OpenCodeHostDetection {
  return {
    status: "v2",
    generations: ["v2"],
    evidence: [
      {
        generation: "v2",
        executable: "/fixture/opencode2",
        version: null,
        runtime: "node",
        modernV1: false,
      },
    ],
  };
}

/** A registered OpenCode harness whose AFT config is the sandbox user file. */
function fixtureAdapter(): HarnessAdapter {
  const root = join(sandbox, "opencode");
  mkdirSync(root, { recursive: true });
  const configPaths: HarnessConfigPaths = {
    configDir: root,
    harnessConfig: join(root, "opencode.json"),
    harnessConfigFormat: "json",
    aftConfig: userConfig,
    aftConfigFormat: "jsonc",
  };
  writeFileSync(
    configPaths.harnessConfig,
    JSON.stringify({ plugin: [pinnedPluginEntry(getSelfVersion())] }),
  );
  return {
    kind: "opencode",
    displayName: "OpenCode",
    pluginPackageName: AFT_OPENCODE_PACKAGE,
    pluginEntryWithVersion: pinnedPluginEntry(getSelfVersion()),
    isInstalled: () => true,
    getHostVersion: () => "1.18.32",
    detectConfigPaths: () => configPaths,
    hasPluginEntry: () => true,
    ensurePluginEntry: async () => ({
      ok: true,
      action: "already_present",
      message: "already present",
      configPath: configPaths.harnessConfig,
    }),
    getPluginCacheInfo: () => ({ path: join(root, "cache"), exists: false }),
    getStorageDir: getCortexKitStorageRoot,
    getLogFile: () => join(root, "aft-plugin.log"),
    getInstallHint: () => "fixture",
    clearPluginCache: async () => ({ action: "not_found", path: join(root, "cache") }),
  };
}

function writeUserConfig(value: unknown): void {
  writeFileSync(userConfig, `${JSON.stringify(value, null, 2)}\n`);
}

async function harnessFor(config: unknown): Promise<HarnessDiagnostic> {
  writeUserConfig(config);
  const report = await collectDiagnostics([fixtureAdapter()]);
  return report.harnesses[0] as HarnessDiagnostic;
}

async function plainDoctor(report?: DiagnosticReport): Promise<{ code: number; text: string }> {
  const adapter = fixtureAdapter();
  const output = captureOutput();
  const code = await runDoctor({
    clear: false,
    fix: false,
    force: false,
    issue: false,
    argv: [],
    resolveAdapters: async () => [adapter],
    ...(report ? { collectDiagnostics: async () => report } : {}),
    collectRemovalHealth: async () => ({ available: false, message: "fixture" }),
    detectOpenCodeHost: v1,
    runNative: () => ({
      ok: true,
      stdout: '{"plan_version":1,"features":[]}',
      stderr: "",
      status: 0,
    }),
  });
  return { code, text: output.join("") };
}

describe("doctor reports every condition that puts the plugin in its config error state", () => {
  test("a subc.connection_file that points at nothing is HIGH, with what to remove", async () => {
    writeUserConfig({ subc: { connection_file: "~/.local/share/cortexkit/run/subc.json" } });
    const { code, text } = await plainDoctor();
    expect(code).toBe(1);
    expect(text).toContain("plugin registered: yes, but every AFT tool call fails");
    expect(text).toContain(
      "[HIGH] OpenCode: The plugin loads, but every AFT tool call fails with: subc.connection_file",
    );
    // Doctor quotes the error text every plugin tool call returns, including the restart note.
    expect(text).toContain("no subc connection file exists there");
    expect(text).toContain("restart the host");
    expect(text).toContain(
      `remove the "subc" block (or its "connection_file" key) from ${userConfig}`,
    );
    expect(text).toContain("doctor --fix does not edit this setting");
  });

  test("an existing connection file is not reported", async () => {
    const file = join(sandbox, "home", "subc.json");
    writeFileSync(file, "{}");
    const harness = await harnessFor({ subc: { connection_file: file } });
    expect(harness.pluginLoad?.blockers).toEqual([]);
  });

  test("retired keys never block the plugin and are still planned for doctor --fix", async () => {
    // Loading translates retired keys, so they put the plugin in no error
    // state; doctor --fix still offers to rewrite them.
    const harness = await harnessFor({ gh_read: true, search_index: false });
    expect(harness.pluginLoad?.blockers).toEqual([]);
    const { text } = await plainDoctor();
    expect(text).not.toContain("removed_config_key");
    expect(text).not.toContain("every AFT tool call fails with");
    const plan = buildDoctorFixPlan(
      [fixtureAdapter()],
      fixReport(fixtureAdapter(), getSelfVersion()),
    );
    const message = plan.find((item) => item.kind === "config")?.message;
    expect(message).toContain("removed gh_read (was true)");
    expect(message).toContain("added indexes.trigram: false");
  });

  test("a config that does not parse is HIGH with its path", async () => {
    writeFileSync(userConfig, "{ not json");
    const report = await collectDiagnostics([fixtureAdapter()]);
    const parse = collectDiagnosticIssues(report).filter(
      (issue) => issue.code === "config_parse_error",
    );
    expect(parse).toHaveLength(1);
    expect(parse[0]?.severity).toBe("high");
    expect(parse[0]?.message).toContain(userConfig);
    expect(parse[0]?.remediation).toContain(`Fix the JSON/JSONC syntax in ${userConfig}`);
    // The plugin no longer runs on defaults: it loads in the config error
    // state, so doctor says every tool call fails instead.
    expect(parse[0]?.message).toContain("every AFT tool call fails with");
    expect(parse[0]?.message).toContain("failed to parse");
    const { text } = await plainDoctor();
    expect(text).toContain("[HIGH] OpenCode: The plugin loads, but every AFT tool call fails");
    expect(text).toContain("plugin registered: yes, but every AFT tool call fails");
  });
});

/** A diagnostics report for doctor --fix with a matching binary, so only config work remains. */
function fixReport(adapter: HarnessAdapter, binaryVersion: string | null): DiagnosticReport {
  const configPaths = adapter.detectConfigPaths();
  return {
    timestamp: new Date(0).toISOString(),
    platform: process.platform,
    arch: process.arch,
    nodeVersion: process.version,
    cliVersion: getSelfVersion(),
    binaryVersion,
    harnesses: [
      {
        kind: "opencode",
        displayName: "OpenCode",
        hostInstalled: true,
        hostVersion: "1.18.32",
        pluginRegistered: true,
        configPaths,
        aftConfig: { exists: true, enabled: true, flags: {} },
        pluginCache: { path: join(sandbox, "cache"), exists: false },
        storageDir: {
          path: join(sandbox, "storage"),
          exists: true,
          accessible: true,
          sizesByKey: {},
        },
        onnxRuntime: {
          required: false,
          systemPath: null,
          systemVersion: null,
          systemCompatible: null,
          cachedPath: null,
          cachedVersion: null,
          cachedCompatible: null,
          platform: "fixture",
          installHint: "fixture",
          autoDownloadable: true,
          requirement: "fixture",
        },
        logFile: { path: join(sandbox, "aft-plugin.log"), exists: false, sizeKb: 0 },
      },
    ],
    binaryCache: { path: join(sandbox, "aft-cache"), versions: [], totalSize: 0 },
    lspCache: {
      npm: { path: join(sandbox, "npm"), entries: [], totalSize: 0 },
      github: { path: join(sandbox, "gh"), entries: [], totalSize: 0 },
      totalSize: 0,
    },
  };
}

async function doctorFix(
  binaryVersion: string | null,
  runNative: (args: string[]) => NativeResult,
  downloadBinary?: (tag: string) => Promise<string | null>,
): Promise<string> {
  const adapter = fixtureAdapter();
  mkdirSync(join(sandbox, "storage"), { recursive: true });
  const output = captureOutput();
  await runDoctor({
    clear: false,
    fix: true,
    force: false,
    issue: false,
    argv: ["--fix", "--yes"],
    resolveAdapters: async () => [adapter],
    collectDiagnostics: async () => fixReport(adapter, binaryVersion),
    detectOpenCodeHost: v1,
    runNative,
    ...(downloadBinary ? { downloadBinary } : {}),
  });
  return output.join("");
}

describe("the config migration is planned and its changes are reported", () => {
  test("doctor --fix does not write $schema while Windows settings await relocation", async () => {
    const { canonical, legacy, restore } = enterWindowsUserConfigFixture(process.cwd());
    try {
      userConfig = canonical;
      const oldSettings = '{ "subc": { "connection_file": "subc.json" } }';
      writeSettingsFixture(legacy, oldSettings);

      const runNative = () => ({ ok: true, stdout: '{"files":[]}', stderr: "", status: 0 });
      const text = await doctorFix(getSelfVersion(), runNative);

      expect(text).not.toContain("with $schema URL");
      expect(existsSync(canonical)).toBe(false);
      expect(readFileSync(legacy, "utf8")).toBe(oldSettings);

      unlinkSync(legacy);
      await doctorFix(getSelfVersion(), runNative);
      expect(readFileSync(canonical, "utf8")).toContain(AFT_SCHEMA_URL);
    } finally {
      restore();
    }
  });

  test("setup does not write $schema while Windows settings await relocation", async () => {
    const { canonical, legacy, restore } = enterWindowsUserConfigFixture(process.cwd());
    try {
      userConfig = canonical;
      const oldSettings = '{ "subc": { "connection_file": "subc.json" } }';
      writeSettingsFixture(legacy, oldSettings);

      captureOutput();
      const code = await runSetup(["--yes"], {
        resolveAdapters: async () => [fixtureAdapter()],
        features: { run: () => ({ ok: true, stdout: "", stderr: "", status: 0 }) },
      });

      expect(code).toBe(0);
      expect(existsSync(canonical)).toBe(false);
      expect(readFileSync(legacy, "utf8")).toBe(oldSettings);
    } finally {
      restore();
    }
  });

  test("lists the migration with its changes, then prints what changed", async () => {
    writeUserConfig({
      $schema: AFT_SCHEMA_URL,
      semantic_search: false,
      search_index: true,
    });
    const migrated = {
      $schema: AFT_SCHEMA_URL,
      indexes: { semantic: false, trigram: true },
    };
    const text = await doctorFix(getSelfVersion(), (args) => {
      if (args[0] !== "fix-config") return { ok: false, stdout: "", stderr: "", status: 1 };
      writeUserConfig(migrated);
      return {
        ok: true,
        stdout: JSON.stringify({
          files: [{ path: userConfig, tier: "user", status: "rewritten", notes: [], error: null }],
        }),
        stderr: "",
        status: 0,
      };
    });
    const plan = text.slice(text.indexOf("Planned changes"), text.indexOf("Migrated"));
    expect(plan).toContain(`Will migrate retired keys in the user config ${userConfig}:`);
    expect(plan).toContain("removed semantic_search (was false)");
    expect(plan).toContain("added indexes.semantic: false");
    const report = text.slice(text.indexOf("Migrated user config"));
    expect(report).toContain("removed search_index (was true)");
    expect(report).toContain("removed semantic_search (was false)");
    expect(report).toContain("added indexes.trigram: true");
    expect(report).toContain("added indexes.semantic: false");
  });

  test("a config with nothing retired plans no migration", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL, indexes: { semantic: false } });
    const text = await doctorFix(getSelfVersion(), () => ({
      ok: true,
      stdout: JSON.stringify({
        files: [{ path: userConfig, tier: "user", status: "unchanged", notes: [], error: null }],
      }),
      stderr: "",
      status: 0,
    }));
    expect(text).not.toContain("Will migrate retired keys");
    expect(text).not.toContain("Migrated");
  });

  test("the doctor plan migrates provider environment variables to API key references", async () => {
    writeUserConfig({
      $schema: AFT_SCHEMA_URL,
      semantic: { api_key_env: "EMBED_KEY" },
      search: { rerank: { api_key_env: "RERANK_KEY" } },
      harnesses: { pi: { semantic: { api_key_env: "PI_KEY", api_key: "{vault:akey}" } } },
    });
    const text = await doctorFix(getSelfVersion(), () => ({
      ok: true,
      stdout: '{"files":[]}',
      stderr: "",
      status: 0,
    }));
    expect(text).toContain("Will migrate retired keys");
    expect(text).toContain('removed semantic.api_key_env (was "EMBED_KEY")');
    expect(text).toContain('added semantic.api_key: "{env:EMBED_KEY}"');
    expect(text).toContain('added search.rerank.api_key: "{env:RERANK_KEY}"');
    expect(text).toContain('removed harnesses.pi.semantic.api_key_env (was "PI_KEY")');
    expect(text).not.toContain("changed harnesses.pi.semantic.api_key:");
  });

  test("the plan moves views.idle_checkout_hours and deletes the removed data-layer keys", async () => {
    writeUserConfig({
      $schema: AFT_SCHEMA_URL,
      views: { enabled: true, callgraph_copies: 2, idle_checkout_hours: 48 },
      worktree: { ram_overlay: false },
    });
    const text = await doctorFix(getSelfVersion(), (args) => {
      if (args[0] !== "fix-config") return { ok: false, stdout: "", stderr: "", status: 1 };
      writeUserConfig({ $schema: AFT_SCHEMA_URL, idle: { checkout_hours: 48 } });
      return {
        ok: true,
        stdout: JSON.stringify({
          files: [{ path: userConfig, tier: "user", status: "rewritten", notes: [], error: null }],
        }),
        stderr: "",
        status: 0,
      };
    });
    const plan = text.slice(text.indexOf("Planned changes"), text.indexOf("Migrated"));
    expect(plan).toContain(`Will migrate retired keys in the user config ${userConfig}:`);
    expect(plan).toContain("removed views.enabled (was true)");
    expect(plan).toContain("removed views.callgraph_copies (was 2)");
    expect(plan).toContain("removed views.idle_checkout_hours (was 48)");
    expect(plan).toContain("removed worktree.ram_overlay (was false)");
    expect(plan).toContain("added idle.checkout_hours: 48");
  });

  test("a config whose only old keys are removed data-layer keys still plans their deletion", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL, worktree: { ram_overlay: true } });
    const text = await doctorFix(getSelfVersion(), () => ({
      ok: true,
      stdout: JSON.stringify({
        files: [{ path: userConfig, tier: "user", status: "unchanged", notes: [], error: null }],
      }),
      stderr: "",
      status: 0,
    }));
    const plan = text.slice(text.indexOf("Planned changes"));
    expect(plan).toContain(`Will migrate retired keys in the user config ${userConfig}:`);
    expect(plan).toContain("removed worktree.ram_overlay (was true)");
  });
});

describe("doctor --fix ends by naming what it could not fix", () => {
  test("a missing subc connection file is listed with its remedy, under the command actually run", async () => {
    const connection = "~/.local/share/cortexkit/run/subc.json";
    const { pluginLoad } = await harnessFor({
      $schema: AFT_SCHEMA_URL,
      subc: { connection_file: connection },
    });
    expect(pluginLoad?.blockers.length).toBeGreaterThan(0);
    const adapter = fixtureAdapter();
    mkdirSync(join(sandbox, "storage"), { recursive: true });
    const report = fixReport(adapter, getSelfVersion());
    report.harnesses = report.harnesses.map((harness) => ({ ...harness, pluginLoad }));
    const output = captureOutput();
    const code = await runDoctor({
      clear: false,
      fix: true,
      force: false,
      issue: false,
      argv: ["--fix", "--yes"],
      resolveAdapters: async () => [adapter],
      collectDiagnostics: async () => report,
      detectOpenCodeHost: v1,
      runNative: () => ({ ok: true, stdout: '{"files":[]}', stderr: "", status: 0 }),
    });
    const text = output.join("");
    expect(code).toBe(1);
    expect(text).toContain("npx @cortexkit/aft doctor --fix --yes");
    expect(text).toContain("Remaining issues:");
    const tail = text.slice(text.indexOf("Remaining issues:"));
    expect(tail).toContain("no subc connection file exists there");
    expect(tail).toContain(
      `remove the "subc" block (or its "connection_file" key) from ${userConfig}`,
    );
    expect(tail).toContain("Done — some issues remain.");
  });
});

describe("a binary already in the versioned cache", () => {
  test("is planned as a check, not a download, and never reported as not found", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL });
    const tag = `v${getSelfVersion()}`;
    const cached = join(process.env.AFT_CACHE_DIR as string, "bin", tag, "aft");
    mkdirSync(join(process.env.AFT_CACHE_DIR as string, "bin", tag), { recursive: true });
    linkCachedExecutable(cached, "#!/bin/sh\n");
    const text = await doctorFix(
      null,
      () => ({ ok: true, stdout: '{"files":[]}', stderr: "", status: 0 }),
      async () => cached,
    );
    expect(text).toContain(`Will check the cached aft binary at ${cached}`);
    expect(text).not.toContain("Will download");
    expect(text).not.toMatch(/not found/i);
    expect(text).toContain(`The cached AFT binary at ${cached} is ${tag}; nothing to download.`);
  });

  test("a cached binary the downloader replaced is reported as installed, not reused", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL });
    const tag = `v${getSelfVersion()}`;
    const dir = join(process.env.AFT_CACHE_DIR as string, "bin", tag);
    const cached = join(dir, "aft");
    mkdirSync(dir, { recursive: true });
    linkCachedExecutable(cached, "#!/bin/sh\n");
    const text = await doctorFix(
      null,
      () => ({ ok: true, stdout: '{"files":[]}', stderr: "", status: 0 }),
      async () => {
        unlinkSync(cached);
        linkCachedExecutable(cached, "#!/bin/sh\necho replaced\n");
        return cached;
      },
    );
    expect(text).toContain(`AFT binary installed at ${cached}`);
    expect(text).not.toContain("nothing to download");
  });

  test("with no cached binary the plan says it will download, and where", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL });
    const text = await doctorFix(
      null,
      () => ({ ok: true, stdout: '{"files":[]}', stderr: "", status: 0 }),
      async () => join(sandbox, "fresh", "aft"),
    );
    expect(text).toContain(
      `Will download the aft binary v${getSelfVersion()} into ${join(process.env.AFT_CACHE_DIR as string, "bin")}`,
    );
  });
});

describe("ONNX Runtime is required only for the local semantic backend", () => {
  test("a remote embedding backend does not need ONNX, even with the old semantic_search key", async () => {
    const harness = await harnessFor({
      semantic_search: true,
      semantic: { backend: "openai_compatible", base_url: "https://example.invalid" },
    });
    expect(harness.onnxRuntime.required).toBe(false);
  });

  test("the default (semantic on, local backend) does need ONNX", async () => {
    const harness = await harnessFor({});
    expect(harness.onnxRuntime.required).toBe(true);
  });

  test("the semantic index switched off does not need ONNX", async () => {
    const harness = await harnessFor({ indexes: { semantic: false } });
    expect(harness.onnxRuntime.required).toBe(false);
  });
});

describe("doctor with a system ONNX Runtime and no managed copy", () => {
  async function systemOnlyReport() {
    const adapter = fixtureAdapter();
    const report = await collectDiagnostics([adapter]);
    report.binaryVersion = getSelfVersion();
    const [harness] = report.harnesses;
    const systemDir = join(sandbox, "system-lib");
    const library = join(systemDir, getOnnxLibraryName());
    mkdirSync(systemDir);
    writeFileSync(library, "system runtime fixture");
    Object.assign(harness.onnxRuntime, {
      systemPath: systemDir,
      systemVersion: "1.29.0",
      systemCompatible: true,
      ignoredSystemPath: null,
      ignoredSystemReason: null,
      autoDownloadable: true,
    });
    return { adapter, report, harness, library };
  }

  function configureSubc() {
    const connection = join(sandbox, "connection.json");
    writeFileSync(connection, "{}");
    writeUserConfig({ $schema: AFT_SCHEMA_URL, subc: { connection_file: ` ${connection} ` } });
  }

  test("reports the module's missing runtime and installs to AFT_STORAGE_DIR without touching the system library", async () => {
    configureSubc();
    const activeStorage = join(sandbox, "module-storage");
    process.env.AFT_STORAGE_DIR = activeStorage;
    const { adapter, report, library } = await systemOnlyReport();
    const { code, text } = await plainDoctor(report);
    const issue = `ONNX Runtime is installed at ${library}, but AFT running under CortexKit won't load it unless ORT_DYLIB_PATH names it when AFT starts.`;
    expect(code).toBe(1);
    expect(text).not.toContain("Everything looks good");
    expect(text).toContain(`[MEDIUM] OpenCode: ${issue}`);
    expect(text).toContain(
      "Remediation: Run `npx @cortexkit/aft doctor --fix` to download the AFT-managed ONNX Runtime.",
    );
    expect(findOnnxFixCandidates(report)).toMatchObject([
      { reason: issue, storageOnnxDir: join(activeStorage, "onnxruntime") },
    ]);
    expect(buildDoctorFixPlan([adapter], report).some((item) => item.kind === "onnx")).toBe(true);

    const output = captureOutput();
    const result = await runOnnxFix([adapter], report, {
      yes: true,
      ensureFn: async (staging) => {
        const installed = join(staging, "onnxruntime", ONNX_RUNTIME_VERSION);
        mkdirSync(installed, { recursive: true });
        writeFileSync(join(installed, getOnnxLibraryName()), "managed runtime fixture");
        return installed;
      },
    });
    expect(result).toMatchObject({ cleared: 0, installed: 1, errors: [] });
    expect(output.join("")).toContain("Restart AFT to use the newly installed ONNX Runtime.");
    expect(output.join("")).not.toContain("Restart your AFT-using harness");
    expect(
      readFileSync(
        join(activeStorage, "onnxruntime", ONNX_RUNTIME_VERSION, getOnnxLibraryName()),
        "utf8",
      ),
    ).toBe("managed runtime fixture");
    expect(readFileSync(library, "utf8")).toBe("system runtime fixture");
  });

  test("keeps standalone healthy when the system runtime is compatible", async () => {
    writeUserConfig({ $schema: AFT_SCHEMA_URL, subc: { connection_file: "  " } });
    const projectConfig = resolveCortexKitProjectConfigPath(process.cwd());
    const connection = join(sandbox, "connection.json");
    writeFileSync(connection, "{}");
    mkdirSync(dirname(projectConfig), { recursive: true });
    writeFileSync(projectConfig, JSON.stringify({ subc: { connection_file: connection } }));
    const { report } = await systemOnlyReport();
    const { code, text } = await plainDoctor(report);
    expect(code).toBe(0);
    expect(text).toContain("system: 1.29.0");
    expect(text).toContain("Everything looks good.");
    expect(findOnnxFixCandidates(report)).toEqual([]);
  });

  test("names the launch override instead of offering a download where there is no pin", async () => {
    configureSubc();
    const { report, harness, library } = await systemOnlyReport();
    harness.onnxRuntime.autoDownloadable = false;
    expect(collectDiagnosticIssues(report)).toContainEqual(
      expect.objectContaining({
        code: "onnx_missing",
        remediation: `Set ORT_DYLIB_PATH to ${library} in AFT's launch environment, then restart AFT.`,
      }),
    );
    expect(findOnnxFixCandidates(report)).toEqual([]);
  });
});

test("doctor reports and replaces a version-matching managed ONNX Runtime with the wrong bytes", async () => {
  writeUserConfig({ indexes: { semantic: true } });
  const adapter = fixtureAdapter();
  const relativeDir = join("onnxruntime", ONNX_RUNTIME_VERSION);
  const cachedDir = join(adapter.getStorageDir(), relativeDir, "lib");
  const libraryName = getOnnxLibraryName();
  const cachedLibrary = join(cachedDir, libraryName);
  mkdirSync(cachedDir, { recursive: true });
  writeFileSync(cachedLibrary, "not a pinned build");

  const { text } = await plainDoctor();
  expect(text).toContain(
    "ONNX Runtime in AFT's cache doesn't match the pinned 1.24.4 build; AFT won't load it. Run: npx @cortexkit/aft doctor --fix",
  );
  expect(readFileSync(cachedLibrary, "utf8")).toBe("not a pinned build");

  const report = await collectDiagnostics([adapter]);
  expect(report.harnesses[0]?.onnxRuntime.cachedVersion).toBe(ONNX_RUNTIME_VERSION);
  const result = await runOnnxFix([adapter], report, {
    yes: true,
    ensureFn: async (staging) => {
      const stagedLibraryDir = join(staging, relativeDir);
      mkdirSync(stagedLibraryDir, { recursive: true });
      writeFileSync(join(stagedLibraryDir, libraryName), "staged replacement");
      return stagedLibraryDir;
    },
  });
  expect(result).toMatchObject({ cleared: 1, installed: 1, errors: [] });
  expect(existsSync(cachedLibrary)).toBe(false);
  expect(readFileSync(join(adapter.getStorageDir(), relativeDir, libraryName), "utf8")).toBe(
    "staged replacement",
  );
});

describe("the pin message and doctor --fix agree", () => {
  const pinned = pinnedPluginEntry(getSelfVersion());

  function problemsFor(entry: string, detection: OpenCodeHostDetection): string[] {
    const root = join(sandbox, "oc");
    mkdirSync(root, { recursive: true });
    const key = detection.status === "v2" ? "plugins" : "plugin";
    writeFileSync(join(root, "opencode.json"), JSON.stringify({ [key]: [entry] }));
    return diagnoseOpenCodeLoad({
      detection,
      configPath: join(root, "opencode.json"),
      logPath: join(root, "none.log"),
      pluginCachePath: join(root, "cache"),
      expectedPluginEntry: pinned,
      acceptExplicitPluginVersion: detection.status === "v1",
    }).problems;
  }

  test("an unversioned V1 entry names the exact version --fix writes", () => {
    const problems = problemsFor(AFT_OPENCODE_PACKAGE, v1());
    expect(problems).toHaveLength(1);
    expect(problems[0]).toContain(`pin it to ${pinned}`);
    expect(problems[0]).toContain("has no version");
    expect(problems[0]).not.toContain("@latest");
    const config: Record<string, unknown> = { plugin: [AFT_OPENCODE_PACKAGE] };
    ensurePinnedPluginConfig(config, getSelfVersion(), () => false, "v1");
    expect(config.plugin).toEqual([pinned]);
  });

  test("on V1, @latest and a chosen version load fine, so doctor does not report them", () => {
    for (const entry of [`${AFT_OPENCODE_PACKAGE}@latest`, `${AFT_OPENCODE_PACKAGE}@0.55.0`]) {
      expect(problemsFor(entry, v1())).toEqual([]);
    }
  });

  test("on V2 an older exact pin is reported and --fix rewrites it to the same entry", () => {
    const entry = `${AFT_OPENCODE_PACKAGE}@0.0.1`;
    const problems = problemsFor(entry, v2());
    expect(problems[0]).toContain(`pin it to ${pinned}`);
    expect(
      pluginConfigNeedsUpdate({ plugins: [entry] }, getSelfVersion(), () => false, "v2", {
        doctor: true,
      }),
    ).toBe(true);
    const config: Record<string, unknown> = { plugins: [entry] };
    ensurePinnedPluginConfig(config, getSelfVersion(), () => false, "v2", { doctor: true });
    expect(config.plugins).toEqual([pinned]);
  });

  test("on V2 newer pins and unresolved tags do not authorize a downgrade", () => {
    for (const entry of [`${AFT_OPENCODE_PACKAGE}@99.0.0`, `${AFT_OPENCODE_PACKAGE}@latest`]) {
      expect(problemsFor(entry, v2())).toEqual([]);
      const config: Record<string, unknown> = { plugins: [entry] };
      expect(
        pluginConfigNeedsUpdate(config, getSelfVersion(), () => false, "v2", { doctor: true }),
      ).toBe(false);
      ensurePinnedPluginConfig(config, getSelfVersion(), () => false, "v2", { doctor: true });
      expect(config.plugins).toEqual([entry]);
    }
  });
});

describe("$schema goes first in an existing aft.jsonc", () => {
  test("inserted as the first key, with the user's comments and keys kept", () => {
    const text = [
      "// my AFT settings",
      "{",
      "  // remote embeddings",
      '  "semantic": { "backend": "openai_compatible" },',
      '  "indexes": { "trigram": true } // keep grep fast',
      "}",
      "",
    ].join("\n");
    writeFileSync(userConfig, text);
    expect(ensureAftSchemaUrl(userConfig, "jsonc").action).toBe("added");
    const written = readFileSync(userConfig, "utf8");
    const lines = written.split("\n");
    expect(lines[0]).toBe("// my AFT settings");
    expect(lines[1]).toBe("{");
    expect(lines[2]).toBe(`  "$schema": "${AFT_SCHEMA_URL}",`);
    expect(written).toContain("// remote embeddings");
    expect(written).toContain("// keep grep fast");
    expect(written).toContain('"backend": "openai_compatible"');
  });

  test("an outdated $schema elsewhere in the file moves to the top", () => {
    writeFileSync(userConfig, '{\n  "indexes": { "trigram": true },\n  "$schema": "old"\n}\n');
    ensureAftSchemaUrl(userConfig, "jsonc");
    const parsed = Object.keys(JSON.parse(readFileSync(userConfig, "utf8")));
    expect(parsed).toEqual(["$schema", "indexes"]);
    expect(existsSync(userConfig)).toBe(true);
  });
});
