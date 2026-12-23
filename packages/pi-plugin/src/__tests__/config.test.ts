/// <reference path="../bun-test.d.ts" />
import { afterEach, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  enterWindowsUserConfigFixture,
  writeSettingsFixture,
} from "../../../aft-bridge/src/__tests__/test-utils/windows-user-config.js";
import {
  AftConfigSchema,
  loadAftConfig,
  migrateAftConfigLocations,
  resolveBridgePoolTransportOptions,
  resolveProjectOverridesForConfigure,
} from "../config.js";

const packageRoot = fileURLToPath(new URL("../../", import.meta.url));

/**
 * Fields every resolved config carries: the absent-base disabled default and
 * the default-on index switches.
 */
const RESOLVED_DEFAULTS = {
  disabled_tools: ["aft_delete", "aft_move"],
  indexes: { callgraph: true, semantic: true, trigram: true },
};
const tempRoots = new Set<string>();

function createConfigFixture() {
  const root = mkdtempSync(join(tmpdir(), "aft-pi-config-tests-"));
  tempRoots.add(root);

  const home = join(root, "home");
  const xdgConfigHome = join(root, "xdg-config");
  const userConfigDir = join(xdgConfigHome, "cortexkit");
  const projectDirectory = join(root, "project");
  const projectConfigDir = join(projectDirectory, ".cortexkit");

  mkdirSync(userConfigDir, { recursive: true });
  mkdirSync(projectConfigDir, { recursive: true });
  mkdirSync(home, { recursive: true });

  return {
    root,
    home,
    xdgConfigHome,
    projectDirectory,
    userConfigPath: join(userConfigDir, "aft.jsonc"),
    userJsonPath: join(userConfigDir, "aft.json"),
    projectConfigPath: join(projectConfigDir, "aft.jsonc"),
    projectJsonPath: join(projectConfigDir, "aft.json"),
  };
}

function spawnConfigLoader(
  projectDirectory: string,
  env: Record<string, string>,
  script = `
    import { loadAftConfig } from "./src/config.ts";
    console.log(JSON.stringify(loadAftConfig(process.env.PROJECT_DIR!)));
  `,
) {
  return spawnSync(process.execPath, ["-e", script], {
    cwd: packageRoot,
    env: {
      ...process.env,
      OPENCODE_CONFIG_DIR: "",
      AFT_LOG_STDERR: "1",
      ...env,
      PROJECT_DIR: projectDirectory,
    },
    encoding: "utf8",
  });
}

function runConfigLoader(projectDirectory: string, env: Record<string, string>) {
  const result = spawnConfigLoader(projectDirectory, env);

  expect(result.error).toBeUndefined();
  expect(result.status).toBe(0);

  return {
    stdout: result.stdout.trim(),
    stderr: result.stderr.trim(),
  };
}

function runRejectedConfigLoader(projectDirectory: string, env: Record<string, string>) {
  const result = spawnConfigLoader(
    projectDirectory,
    env,
    `import { loadAftConfig } from "./src/config.ts"; try { loadAftConfig(process.env.PROJECT_DIR!); console.log(JSON.stringify({accepted:true})); } catch (error) { console.log(JSON.stringify({errors:error.errors})); }`,
  );
  expect(result.status).toBe(0);
  return JSON.parse(result.stdout.trim()) as { errors: string[] };
}

afterEach(() => {
  for (const root of tempRoots) {
    rmSync(root, { recursive: true, force: true });
  }
  tempRoots.clear();
});

describe("loadAftConfig", () => {
  test("reads pending Windows settings without importing over them", () => {
    const { root, projectDirectory } = createConfigFixture();
    const { legacy, canonical, restore } = enterWindowsUserConfigFixture(root);
    try {
      const oldSettings = '{"subc":{"connection_file":"subc.json"}}';
      const harnessSettings = join("profile", ".pi", "agent", "aft.jsonc");
      writeSettingsFixture(legacy, oldSettings);
      writeSettingsFixture(harnessSettings, "{}");

      migrateAftConfigLocations(projectDirectory);

      expect(loadAftConfig(projectDirectory).subc?.connection_file).toBe("subc.json");
      expect(existsSync(canonical)).toBe(false);
      expect(readFileSync(legacy, "utf8")).toBe(oldSettings);
      expect(readFileSync(harnessSettings, "utf8")).toBe("{}");
    } finally {
      restore();
    }
  });

  test("memory uses only the user base and drops malformed project and harness values", () => {
    const fixture = createConfigFixture();
    const env = { HOME: join(fixture.root, "home"), XDG_CONFIG_HOME: fixture.xdgConfigHome };
    for (const memory of ["lean", "balanced"]) {
      writeFileSync(
        fixture.userConfigPath,
        JSON.stringify({
          memory,
          harnesses: { pi: { memory: {}, sandbox: { profile: { worker: "strict" } } } },
        }),
      );
      writeFileSync(
        fixture.projectConfigPath,
        JSON.stringify({ memory: 5, harnesses: { pi: { memory: null } } }),
      );
      const loaded = runConfigLoader(fixture.projectDirectory, env);
      const config = JSON.parse(loaded.stdout);
      expect(config.memory).toBe(memory);
      expect(config.sandbox.profile.worker).toBe("strict");
      expect(loaded.stderr).toContain("Ignoring memory from project config");
      expect(loaded.stderr).toContain("Ignoring memory from harnesses.pi");
    }
    rmSync(fixture.userConfigPath);
    expect(
      JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).memory,
    ).toBeUndefined();
    expect(AftConfigSchema.safeParse({ memory: "unknown" }).success).toBe(false);
    expect(AftConfigSchema.safeParse({ memory: "fast" }).success).toBe(false);
  });

  test("removed callgraph chunk size is dropped before schema validation", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ callgraph_chunk_size: {}, harnesses: { pi: { callgraph_chunk_size: 1 } } }),
    );
    const loaded = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(loaded.stdout).callgraph_chunk_size).toBeUndefined();
  });
  test("shell env provider is user-only and defaults to a bounded timeout", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ shell: { env_provider: { kind: "mise" } } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ shell: { env_provider: { kind: "custom", command: ["hostile"] } } }),
    );
    const loaded = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(loaded.stdout).shell).toEqual({
      env_provider: { kind: "mise", timeout_ms: 2000, watch: [] },
    });
    expect(loaded.stderr).toContain("shell.env_provider");
    rmSync(fixture.userConfigPath);
    const projectOnly = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(projectOnly.stdout).shell).toBeUndefined();
  });

  test("shell env provider rejects built-in watch lists in active harness overrides", () => {
    for (const kind of ["mise", "direnv"]) {
      expect(
        AftConfigSchema.safeParse({ shell: { env_provider: { kind, watch: ["ignored.env"] } } })
          .success,
      ).toBe(false);
    }
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        harnesses: { pi: { shell: { env_provider: { kind: "mise", watch: ["ignored.env"] } } } },
      }),
    );
    expect(
      runRejectedConfigLoader(fixture.projectDirectory, {
        HOME: join(fixture.root, "home"),
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).errors,
    ).toContain("invalid_security_config:shell.env_provider.watch");
  });

  test("shell env provider validates argv and timeout", () => {
    for (const env_provider of [
      { kind: "custom" },
      { kind: "custom", command: [] },
      { kind: "mise", timeout_ms: 99 },
      { kind: "mise", timeout_ms: 10001 },
    ]) {
      expect(AftConfigSchema.safeParse({ shell: { env_provider } }).success).toBe(false);
    }
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ shell: { env_provider: { kind: "custom" } } }),
    );
    expect(
      runRejectedConfigLoader(fixture.projectDirectory, {
        HOME: join(fixture.root, "home"),
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).errors,
    ).toContain("shell.env_provider.command is required for custom");
  });

  test("rejects malformed JSONC instead of applying defaults", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.projectConfigPath, "{ invalid jsonc");
    expect(
      runRejectedConfigLoader(fixture.projectDirectory, {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).errors,
    ).toEqual(["invalid_config_document"]);
  });
  test("inactive malformed harness settings do not reject valid active hardening", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        auto_update: "opaque",
        harnesses: {
          pi: { sandbox: { profile: { worker: "strict" } } },
          opencode: { sandbox: "opaque" },
        },
      }),
    );
    const loaded = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(loaded.stdout).sandbox.profile.worker).toBe("strict");
  });
  test("non-object configuration documents reject instead of publishing defaults", () => {
    const fixture = createConfigFixture();
    for (const document of ["null", "[]", "false", "1", '"text"']) {
      writeFileSync(fixture.userConfigPath, document);
      expect(
        runRejectedConfigLoader(fixture.projectDirectory, {
          HOME: fixture.home,
          XDG_CONFIG_HOME: fixture.xdgConfigHome,
        }).errors,
      ).toEqual(["invalid_config_document"]);
    }
  });

  test("unreadable configuration documents reject instead of publishing defaults", () => {
    const fixture = createConfigFixture();
    mkdirSync(fixture.userConfigPath);
    expect(
      runRejectedConfigLoader(fixture.projectDirectory, {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).errors,
    ).toEqual(["invalid_config_document"]);
  });

  test("mixed invalid active harness blocks cannot discard valid hardening", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        harnesses: {
          pi: { sandbox: { profile: { worker: "strict" } }, inspect: false },
          opencode: { sandbox: "opaque" },
        },
      }),
    );
    expect(
      runRejectedConfigLoader(fixture.projectDirectory, {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).errors,
    ).toEqual(["invalid_security_config:harnesses.pi"]);
  });

  test("malformed security sections reject initial loading instead of falling back", () => {
    const fixture = createConfigFixture();
    for (const [key, value] of Object.entries({
      sandbox: { profile: { worker: 5 } },
      indexes: { semantic: "off" },
      remote_exec: { enabled: "off" },
      disabled_tools: "aft_write",
    })) {
      writeFileSync(fixture.userConfigPath, JSON.stringify({ [key]: value, format_on_edit: true }));
      const loaded = spawnConfigLoader(
        fixture.projectDirectory,
        { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome },
        `import { loadAftConfig } from "./src/config.ts"; try { loadAftConfig(process.env.PROJECT_DIR!); console.log(JSON.stringify({accepted:true})); } catch (error) { console.log(JSON.stringify({errors:error.errors})); }`,
      );
      expect(loaded.status).toBe(0);
      expect(JSON.parse(loaded.stdout.trim())).toEqual({
        errors: [`invalid_security_config:${key}`],
      });
    }
  });

  test("malformed active harness hardening rejects while inactive blocks remain opaque", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        harnesses: {
          pi: { sandbox: { profile: { worker: 5 } } },
          opencode: { sandbox: "unused" },
        },
      }),
    );
    const loaded = spawnConfigLoader(
      fixture.projectDirectory,
      { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome },
      `import { loadAftConfig } from "./src/config.ts"; try { loadAftConfig(process.env.PROJECT_DIR!); console.log(JSON.stringify({accepted:true})); } catch (error) { console.log(JSON.stringify({errors:error.errors})); }`,
    );
    expect(JSON.parse(loaded.stdout.trim())).toEqual({
      errors: ["invalid_security_config:harnesses.pi.sandbox"],
    });
  });

  test("malformed nonsecurity inspect settings are individually reported and skipped", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ inspect: { categories: { diagnostics: "off" } }, format_on_edit: true }),
    );
    const loaded = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(loaded.stdout).format_on_edit).toBe(true);
    expect(loaded.stderr).toContain(
      "Ignored the setting inspect (inspect.categories.diagnostics: ",
    );
  });

  test("unrelated unknown user keys retain warning and partial-load behavior", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        format_on_edit: true,
        future_feature: true,
        harnesses: { pi: { future_option: true } },
      }),
    );
    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(result.stdout).format_on_edit).toBe(true);
    expect(result.stderr).toContain("validation error");
  });

  test("cache-location load failures still relay the native path and raw tiers", () => {
    // Unparseable and unreadable user documents now reject the whole load
    // (invalid_config_document); the tests above cover that.
    for (const failure of ["number", "missing"]) {
      const fixture = createConfigFixture();
      const raw = '{"storage":{"cache_dir":123}}';
      if (failure === "number") writeFileSync(fixture.userConfigPath, raw);
      const result = spawnConfigLoader(
        fixture.projectDirectory,
        { HOME: join(fixture.root, "home"), XDG_CONFIG_HOME: fixture.xdgConfigHome },
        `
        import { loadAftConfig, buildConfigTierConfigureParams } from "./src/config.ts";
        const merged = loadAftConfig(process.env.PROJECT_DIR!);
        console.log(JSON.stringify({merged, params:buildConfigTierConfigureParams(process.env.PROJECT_DIR!)}));
      `,
      );
      expect(result.status).toBe(0);
      const value = JSON.parse(result.stdout);
      expect(value.merged.storage).toBeUndefined();
      expect(value.params.cortexkit_user_config_path).toBe(fixture.userConfigPath);
      if (failure === "number") expect(value.params.config[0].doc).toBe(raw);
      else expect(value.params.config).toEqual([]);
    }
  });

  test("rejects user cache-location typos before partial or harness parsing", () => {
    for (const user of [
      { storge: { cache_dir: "/cache" } },
      { storage: { cachedir: "/cache" } },
      { harnesses: { future: { storge: { cache_dir: "/cache" } } } },
      { harnesses: { future: { storage: { cachedir: "/cache" } } } },
    ]) {
      const fixture = createConfigFixture();
      writeFileSync(fixture.userConfigPath, JSON.stringify(user));
      const result = spawnConfigLoader(fixture.projectDirectory, {
        HOME: join(fixture.root, "home"),
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      });
      expect(result.status).not.toBe(0);
      expect(result.stderr).toContain("invalid_cache_config: unknown field");
    }
  });

  test("legacy user override cannot relocate a project config file", () => {
    const fixture = createConfigFixture();
    const directory = join(fixture.projectDirectory, ".opencode");
    mkdirSync(directory, { recursive: true });
    const path = join(directory, "aft.jsonc");
    const text = '{ "bash": { "compress": false }, "url_fetch_allow_private": true }\n';
    writeFileSync(path, text);
    const result = spawnConfigLoader(
      fixture.projectDirectory,
      {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
        OPENCODE_CONFIG_DIR: directory,
      },
      `
      import { resolvePiBootstrapConfig } from "./src/config-error-state.ts";
      const result = await resolvePiBootstrapConfig(process.env.PROJECT_DIR!, () => {});
      if (!result.ok) throw new Error(result.message);
      console.log(JSON.stringify(result.config));
    `,
    );
    expect(result.status).toBe(0);
    expect(readFileSync(path, "utf8")).toBe(text);
    expect(existsSync(fixture.userConfigPath)).toBe(false);
    expect(existsSync(fixture.projectConfigPath)).toBe(false);
    expect(JSON.parse(result.stdout).url_fetch_allow_private).not.toBe(true);
  });

  test("legacy project config is sent to Rust as the raw project tier", () => {
    const fixture = createConfigFixture();
    const path = join(fixture.projectDirectory, ".pi", "aft.json");
    const text = '{ "experimental_bash_compress": false, "url_fetch_allow_private": true }';
    mkdirSync(join(fixture.projectDirectory, ".pi"), { recursive: true });
    writeFileSync(path, text);
    const result = spawnConfigLoader(
      fixture.projectDirectory,
      { XDG_CONFIG_HOME: fixture.xdgConfigHome },
      `
      import { buildConfigTierConfigureParams } from "./src/config.ts";
      console.log(JSON.stringify(buildConfigTierConfigureParams(process.env.PROJECT_DIR!, {}).config));
    `,
    );
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout)).toEqual([{ tier: "project", source: path, doc: text }]);
    expect(readFileSync(path, "utf8")).toBe(text);
    expect(existsSync(fixture.projectConfigPath)).toBe(false);
  });

  test("legacy user locations relocate automatically during plugin bootstrap", () => {
    for (const source of ["opencode", "pi"] as const) {
      const fixture = createConfigFixture();
      const directory =
        source === "opencode"
          ? join(fixture.xdgConfigHome, "opencode")
          : join(fixture.home, ".pi", "agent");
      mkdirSync(directory, { recursive: true });
      const path = join(directory, "aft.jsonc");
      const text = '{ "experimental_lsp_ty": true, "bash": false }\n';
      writeFileSync(path, text);
      const result = spawnConfigLoader(
        fixture.projectDirectory,
        {
          HOME: fixture.home,
          XDG_CONFIG_HOME: fixture.xdgConfigHome,
          OPENCODE_CONFIG_DIR: "",
        },
        `
        import { resolvePiBootstrapConfig } from "./src/config-error-state.ts";
        const result = await resolvePiBootstrapConfig(process.env.PROJECT_DIR!, () => {});
        if (!result.ok) throw new Error(result.message);
        console.log(JSON.stringify(result.config));
      `,
      );
      expect(result.error).toBeUndefined();
      expect(result.status).toBe(0);
      expect(existsSync(path)).toBe(false);
      expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(text);
      expect(JSON.parse(result.stdout).experimental.lsp_ty).toBe(true);
      // The relocated file keeps its text; the loaded config carries the
      // canonical form of the legacy `bash: false`, every switch still off.
      expect(JSON.parse(result.stdout).bash).toEqual({
        enabled: false,
        rewrite: false,
        compress: false,
        background: false,
      });
    }
  });

  test("legacy project config loads in place without creating a canonical file", () => {
    for (const directory of [".opencode", ".pi"]) {
      const fixture = createConfigFixture();
      const legacyDir = join(fixture.projectDirectory, directory);
      mkdirSync(legacyDir, { recursive: true });
      const path = join(legacyDir, "aft.jsonc");
      const text = '{\n // committed legacy settings\n "bash": { "compress": false }\n}\n';
      writeFileSync(path, text);
      const result = runConfigLoader(fixture.projectDirectory, {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      });
      expect(JSON.parse(result.stdout).bash).toEqual({ compress: false });
      expect(readFileSync(path, "utf8")).toBe(text);
      expect(existsSync(fixture.projectConfigPath)).toBe(false);
      expect(result.stderr).toContain(path);
      expect(result.stderr).toContain(fixture.projectConfigPath);
      expect(result.stderr).toContain("doctor --fix");
    }
  });

  test("plugin bootstrap relocates legacy user config and leaves project config in place", () => {
    const fixture = createConfigFixture();
    const legacyUserDir = join(fixture.root, "legacy-opencode");
    const legacyProjectDir = join(fixture.projectDirectory, ".pi");
    mkdirSync(legacyUserDir, { recursive: true });
    mkdirSync(legacyProjectDir, { recursive: true });
    const text = '{ "bash": { "rewrite": true } }\n';
    const legacyUser = join(legacyUserDir, "aft.jsonc");
    const legacyProject = join(legacyProjectDir, "aft.jsonc");
    writeFileSync(legacyUser, text);
    writeFileSync(legacyProject, text);
    const result = spawnConfigLoader(
      fixture.projectDirectory,
      {
        OPENCODE_CONFIG_DIR: legacyUserDir,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      },
      `
      import { resolvePiBootstrapConfig } from "./src/config-error-state.ts";
      const result = await resolvePiBootstrapConfig(process.env.PROJECT_DIR!, () => {});
      if (!result.ok) throw new Error(result.message);
      console.log(JSON.stringify(result.config));
    `,
    );
    expect(result.error).toBeUndefined();
    expect(result.status).toBe(0);
    expect(existsSync(legacyUser)).toBe(false);
    expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(text);
    expect(JSON.parse(result.stdout).bash.rewrite).toBe(true);
    expect(readFileSync(legacyProject, "utf8")).toBe(text);

    expect(existsSync(fixture.projectConfigPath)).toBe(false);
  });

  test("project retired experimental keys translate with active-harness precedence and keep their bytes", () => {
    const fixture = createConfigFixture();
    const text = `{
      // Committed project settings must not be rewritten by a plugin.
      "experimental_lsp_ty": true,
      "experimental_bash_rewrite": true,
      "experimental_bash_compress": false,
      "experimental_bash_background": true,
      "harnesses": {
        "opencode": { "experimental_bash_rewrite": false },
        "pi": { "experimental_lsp_ty": false }
      }
    }\n`;
    writeFileSync(fixture.projectConfigPath, text);

    const result = runConfigLoader(fixture.projectDirectory, {
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    const config = JSON.parse(result.stdout);
    expect(config.experimental).toEqual({ lsp_ty: false });
    expect(config.bash).toEqual({ rewrite: true, compress: false, background: true });
    for (const key of [
      "experimental_lsp_ty",
      "experimental_bash_rewrite",
      "experimental_bash_compress",
      "experimental_bash_background",
      "harnesses",
    ]) {
      expect(config).not.toHaveProperty(key);
    }
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(text);
  });

  test("retired keys load translated from both files without rewriting them", () => {
    const fixture = createConfigFixture();
    const userText = JSON.stringify({
      tool_surface: "all",
      search_index: true,
      experimental_search_index: false,
      semantic_search: false,
      experimental_semantic_search: true,
      callgraph_store: false,
      idle: { lsp_ttl_minutes: 20 },
    });
    const projectText = JSON.stringify({
      indexes: { trigram: false },
      lsp: { idle_minutes: 10 },
    });
    writeFileSync(fixture.userConfigPath, userText);
    writeFileSync(fixture.projectConfigPath, projectText);
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };
    const merged = JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout);
    expect(merged.disabled_tools).toEqual([]);
    expect(merged.indexes).toEqual({ trigram: false, semantic: false, callgraph: false });
    expect(merged.lsp.idle_minutes).toBe(10);
    // Loading never writes either file for retired keys.
    expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(userText);
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);

    const retiredProjectText = JSON.stringify({
      search_index: false,
      inspect: { tier2_soft_deadline_ms: 50 },
      idle: { lsp_ttl_minutes: 10 },
    });
    writeFileSync(fixture.projectConfigPath, retiredProjectText);
    const translated = JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout);
    expect(translated.disabled_tools).toEqual([]);
    expect(translated.indexes).toEqual({ trigram: false, semantic: false, callgraph: false });
    expect(translated.lsp.idle_minutes).toBe(10);
    expect(translated).not.toHaveProperty("search_index");
    expect(translated).not.toHaveProperty("idle.lsp_ttl_minutes");
    expect(translated).not.toHaveProperty("inspect.tier2_soft_deadline_ms");
    expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(userText);
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(retiredProjectText);
  });

  test("inspect and LSP resource settings are tighten-only", () => {
    const fixture = createConfigFixture();
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };
    mkdirSync(env.HOME, { recursive: true });
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ lsp: { idle_minutes: 30 }, inspect: { categories: { dead_code: false } } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: { idle_minutes: "never" },
        inspect: { categories: { dead_code: true, todos: false } },
      }),
    );
    const merged = JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout);
    expect(merged.lsp.idle_minutes).toBe(30);
    expect(merged.lsp.idle_shutdown).not.toBe(false);
    expect(merged.inspect.categories).toEqual({ dead_code: false, todos: false });
    writeFileSync(fixture.userConfigPath, JSON.stringify({ lsp: { idle_minutes: "never" } }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ lsp: { idle_minutes: 5 } }));
    const idleOff = JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).lsp;
    expect(idleOff).toMatchObject({ idle_minutes: 5, idle_shutdown: false });
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ lsp: { idle_shutdown: true } }));
    expect(
      JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).lsp.idle_shutdown,
    ).toBe(true);
  });

  test("inspect categories use exact boolean keys and idle minutes clamp the new range", () => {
    expect(AftConfigSchema.parse({ lsp: { idle_minutes: 0 } }).lsp?.idle_minutes).toBe(5);
    expect(AftConfigSchema.parse({ lsp: { idle_minutes: 2000 } }).lsp?.idle_minutes).toBe(1440);
    expect(AftConfigSchema.safeParse({ lsp: { idle_minutes: "never" } }).success).toBe(false);
    expect(AftConfigSchema.parse({ lsp: { idle_shutdown: false } }).lsp?.idle_shutdown).toBe(false);
    expect(AftConfigSchema.safeParse({ inspect: { categories: { metrics: false } } }).success).toBe(
      false,
    );
    expect(
      AftConfigSchema.safeParse({ inspect: { categories: { dead_code: "false" } } }).success,
    ).toBe(false);
  });
  test("preserves explicit empty disables and ignores project host-slot disables", () => {
    const fixture = createConfigFixture();
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };
    writeFileSync(fixture.userConfigPath, JSON.stringify({ disabled_tools: [] }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ disabled_tools: [] }));
    expect(
      JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).disabled_tools,
    ).toEqual([]);

    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ disabled_tools: ["read", "bash", "aft_zoom"] }),
    );
    expect(
      JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).disabled_tools,
    ).toEqual(["aft_zoom"]);
  });

  test("github honors only the user tier and warns for project overrides", () => {
    const fixture = createConfigFixture();
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };

    writeFileSync(fixture.userConfigPath, JSON.stringify({ github: { read: false } }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ github: { read: true } }));
    const disabled = runConfigLoader(fixture.projectDirectory, env);
    expect(JSON.parse(disabled.stdout)).toMatchObject({ github: { read: false } });
    expect(disabled.stderr).toContain("Ignoring github from project config");

    writeFileSync(fixture.userConfigPath, JSON.stringify({ github: { read: true } }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ github: { read: false } }));
    const enabled = runConfigLoader(fixture.projectDirectory, env);
    expect(JSON.parse(enabled.stdout)).toMatchObject({ github: { read: true } });
    expect(enabled.stderr).toContain("Ignoring github from project config");
  });

  test("retired GitHub aliases translate in the user file, and a canonical leaf beside them wins", () => {
    const fixture = createConfigFixture();
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };
    const github = () => JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout).github;

    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ github: { read: false }, gh_read: { enabled: true } }),
    );
    expect(github()).toMatchObject({ read: false });
    writeFileSync(fixture.userConfigPath, JSON.stringify({ gh_shim: { enabled: false } }));
    expect(github()).toMatchObject({ shim: false });
    // The alias translates, but a project cannot enable GitHub reading.
    writeFileSync(fixture.userConfigPath, JSON.stringify({ github: { read: false } }));
    const projectText = JSON.stringify({ gh_read: { enabled: true } });
    writeFileSync(fixture.projectConfigPath, projectText);
    expect(github()).toMatchObject({ read: false });
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);
  });

  test("edit_mode uses ordinary project-over-user precedence", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ edit_mode: "hashline" }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ edit_mode: "default" }));

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect((JSON.parse(result.stdout) as { edit_mode?: string }).edit_mode).toBe("default");
  });

  test("selects the Pi harness override from a shared config", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        hoist_builtin_tools: false,
        harnesses: {
          opencode: { hoist_builtin_tools: true },
          pi: { hoist_builtin_tools: false },
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    // The Pi block adds the host disables from its legacy hoist false.
    expect(JSON.parse(result.stdout).disabled_tools).toEqual([
      "aft_delete",
      "aft_move",
      "apply_patch",
      "bash",
      "edit",
      "glob",
      "grep",
      "read",
      "write",
    ]);
  });

  test("ignores nested Pi harnesses with a warning", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        harnesses: {
          pi: {
            hoist_builtin_tools: false,
            harnesses: { opencode: { hoist_builtin_tools: true } },
          },
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout).disabled_tools).toEqual(
      [
        "apply_patch",
        "bash",
        "edit",
        "glob",
        "grep",
        "read",
        "write",
        "aft_delete",
        "aft_move",
      ].sort(),
    );
    expect(result.stderr).toContain("Ignoring nested harnesses in harnesses.pi");
  });

  test("project harness deny-only sandbox preserves missing role choices", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ sandbox: { profile: { worker: "off", head: "relaxed" } } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ harnesses: { pi: { sandbox: { read_deny: ["/tmp/project-secret"] } } } }),
    );
    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(result.stdout).sandbox.profile).toEqual({ worker: "off", head: "standard" });
    expect(JSON.parse(result.stdout).sandbox.read_deny).toEqual(["/tmp/project-secret"]);
  });

  test("only the user file can protect folders from commands", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ sandbox: { write_deny: ["~/code"] } }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        sandbox: { write_deny: [] },
        harnesses: { pi: { sandbox: { write_deny: ["/tmp/project"] } } },
      }),
    );
    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(result.stdout).sandbox.write_deny).toEqual(["~/code"]);
    expect(result.stderr).toContain("sandbox.write_deny");
  });

  test("sandbox project relaxed translates before hardening only the worker", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ sandbox: { profile: { worker: "off", head: "credentials" } } }),
    );
    const project = JSON.stringify({ sandbox: { profile: { worker: "relaxed" } } });
    writeFileSync(fixture.projectConfigPath, project);
    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(JSON.parse(result.stdout).sandbox.profile).toEqual({
      worker: "standard",
      head: "credentials",
    });
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(project);
  });

  test("git.co_author uses ordinary project-over-user precedence", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ git: { co_author: "auto" } }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ git: { co_author: "AFT Pair <pair@example.test>" } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout).git).toEqual({
      co_author: "AFT Pair <pair@example.test>",
    });
    expect(result.stderr).not.toContain("Ignoring git");
  });

  test("unknown edit_mode warns, falls back to default, and preserves valid keys", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ edit_mode: "hashline" }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ edit_mode: "future", format_on_edit: true }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    const loaded = JSON.parse(result.stdout) as { edit_mode?: string; format_on_edit?: boolean };

    expect(loaded.edit_mode).toBe("default");
    expect(loaded.format_on_edit).toBe(true);
    expect(result.stderr).toContain("edit_mode");
  });

  test("a project retired enabled:false disables only unprotected tools without rewriting", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ enabled: true }));
    const projectText = JSON.stringify({ enabled: false });
    writeFileSync(fixture.projectConfigPath, projectText);

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.disabled_tools).toEqual([
      "aft_callgraph",
      "aft_conflicts",
      "aft_delete",
      "aft_inspect",
      "aft_move",
      "aft_outline",
      "aft_search",
      "aft_zoom",
      "ast_grep_replace",
      "ast_grep_search",
      "bash_kill",
      "bash_status",
      "bash_watch",
      "bash_write",
    ]);
    expect(config.indexes).toEqual({ trigram: true, semantic: true, callgraph: true });
    expect(config).not.toHaveProperty("enabled");
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);
  });

  test("legacy user enabled:false disables every tool", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ enabled: false }));

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect((JSON.parse(result.stdout) as { disabled_tools: string[] }).disabled_tools).toHaveLength(
      22,
    );
  });

  test("a project retired hoist setting loads but cannot unregister host tools", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ hoist_builtin_tools: true }));
    const projectText = JSON.stringify({ hoist_builtin_tools: false });
    writeFileSync(fixture.projectConfigPath, projectText);

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.disabled_tools).toEqual(["aft_delete", "aft_move"]);
    expect(config).not.toHaveProperty("hoist_builtin_tools");
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);
  });

  test("macos_full_sync honors only user config and reports project no-effect", () => {
    const fixture = createConfigFixture();
    const env = { HOME: join(fixture.root, "home"), XDG_CONFIG_HOME: fixture.xdgConfigHome };
    for (const enabled of [false, true]) {
      writeFileSync(
        fixture.userConfigPath,
        JSON.stringify({ durability: { macos_full_sync: enabled } }),
      );
      writeFileSync(
        fixture.projectConfigPath,
        JSON.stringify({ durability: { macos_full_sync: !enabled } }),
      );
      const result = runConfigLoader(fixture.projectDirectory, env);
      expect(JSON.parse(result.stdout).durability).toEqual({ macos_full_sync: enabled });
      expect(result.stderr).toContain("Ignoring durability.macos_full_sync from project config");
    }
    writeFileSync(fixture.userConfigPath, "{}");
    const result = runConfigLoader(fixture.projectDirectory, env);
    expect(JSON.parse(result.stdout).durability).toBeUndefined();
    expect(result.stderr).toContain("Ignoring durability.macos_full_sync from project config");
    writeFileSync(fixture.projectConfigPath, "{}");
    for (const enabled of [false, true]) {
      writeFileSync(
        fixture.userConfigPath,
        JSON.stringify({
          durability: { macos_full_sync: enabled },
          harnesses: { pi: { durability: { macos_full_sync: !enabled } } },
        }),
      );
      const overridden = runConfigLoader(fixture.projectDirectory, env);
      expect(JSON.parse(overridden.stdout).durability).toEqual({ macos_full_sync: enabled });
      expect(overridden.stderr).toContain("Ignoring durability.macos_full_sync from harnesses.pi");
    }
  });

  test("honors user backup config and ignores project backup config", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ backup: { enabled: false, max_depth: 7, max_file_size: 1024 } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ backup: { enabled: true, max_depth: 1 } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.backup).toEqual({ enabled: false, max_depth: 7, max_file_size: 1024 });
    expect(result.stderr).toContain("Ignoring backup from project config");
  });

  test("ignores project-level aft_safety disable while preserving user-level aft_safety disable", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ disabled_tools: ["aft_safety"] }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ disabled_tools: ["aft_safety", "aft_move"] }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.disabled_tools).toContain("aft_safety");
    expect(config.disabled_tools).toContain("aft_move");
    expect(config.disabled_tools).toHaveLength(2);
  });

  test("strips project-only aft_safety from disabled_tools", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ disabled_tools: ["aft_callgraph"] }));
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ disabled_tools: ["aft_safety"] }));

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.disabled_tools).toEqual(["aft_callgraph"]);
  });

  test("project config can disable callgraph indexing while retired chunking is dropped", () => {
    const fixture = createConfigFixture();
    // The user file leaves out callgraph_chunk_size: from 0.67 a user file that
    // sets it is refused outright, which is pinned separately. This test is about
    // the project file, whose value is dropped with a notice.
    writeFileSync(fixture.userConfigPath, JSON.stringify({ indexes: { callgraph: true } }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ indexes: { callgraph: false }, callgraph_chunk_size: 3 }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.indexes.callgraph).toBe(false);
    expect(config.callgraph_chunk_size).toBeUndefined();
    expect(result.stderr).not.toContain("Ignoring callgraph_store");
    expect(result.stderr).not.toContain("Ignoring callgraph_chunk_size");
  });

  test("loads a config with comments inside nested objects (issue #88)", () => {
    const fixture = createConfigFixture();
    // comment-json attaches Symbol(before:<key>) properties for the comments.
    // Before the fix, Zod stringified those symbols while building validation
    // paths and threw "Cannot convert a symbol to a string", which the outer
    // catch swallowed and silently dropped the entire config to defaults.
    writeFileSync(
      fixture.userConfigPath,
      `{
        "indexes": { "trigram": true, "semantic": true },
        "formatter": {
          // typescript uses biome
          "typescript": "biome"
        },
        "lsp": {
          "servers": {
            // my custom server
            "my-server": { "extensions": [".foo"], "binary": "my-lsp" }
          }
        }
      }`,
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const loaded = JSON.parse(result.stdout);
    expect(loaded.indexes).toEqual({ callgraph: true, semantic: true, trigram: true });
    expect(loaded.formatter).toEqual({ typescript: "biome" });
    expect(loaded.lsp?.servers?.["my-server"]?.binary).toBe("my-lsp");
    expect(result.stderr).not.toContain("Cannot convert a symbol to a string");
  });

  test("getConfigLoadErrors records parse failures and absent files do not", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.projectConfigPath, "i{ invalid");

    const script = `
      import { loadAftConfig, getConfigLoadErrors } from "./src/config.ts";
      let config; try { config = loadAftConfig(process.env.PROJECT_DIR!); } catch {}
      console.log(JSON.stringify({ config, errors: getConfigLoadErrors() }));
    `;
    const bad = spawnSync(process.execPath, ["-e", script], {
      cwd: packageRoot,
      env: {
        ...process.env,
        AFT_LOG_STDERR: "1",
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
        PROJECT_DIR: fixture.projectDirectory,
      },
      encoding: "utf8",
    });
    expect(bad.status).toBe(0);
    const badParsed = JSON.parse(bad.stdout.trim()) as {
      errors: Array<{ path: string }>;
    };
    expect(badParsed.errors).toHaveLength(1);
    expect(badParsed.errors[0].path).toBe(fixture.projectConfigPath);

    const empty = createConfigFixture();
    const ok = spawnSync(process.execPath, ["-e", script], {
      cwd: packageRoot,
      env: {
        ...process.env,
        AFT_LOG_STDERR: "1",
        HOME: empty.home,
        XDG_CONFIG_HOME: empty.xdgConfigHome,
        PROJECT_DIR: empty.projectDirectory,
      },
      encoding: "utf8",
    });
    expect(ok.status).toBe(0);
    expect((JSON.parse(ok.stdout.trim()) as { errors: unknown[] }).errors).toEqual([]);
  });

  test("loads user object-map lsp servers with entry defaults", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify(
        {
          lsp: {
            servers: {
              tinymist: {
                extensions: [".typ"],
                binary: "tinymist",
              },
            },
          },
        },
        null,
        2,
      ),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout)).toEqual({
      ...RESOLVED_DEFAULTS,
      lsp: {
        servers: {
          tinymist: {
            extensions: [".typ"],
            binary: "tinymist",
            args: [],
            root_markers: [".git"],
            disabled: false,
          },
        },
      },
    });
  });

  test("rejects malformed lsp servers without applying neighboring settings", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify(
        {
          format_on_edit: false,
          lsp: {
            servers: {
              // `extensions` as a string (not an array) is malformed under the
              // schema. (Omitting extensions/binary entirely is now a valid
              // partial built-in override, so the malformed case must use a
              // genuinely wrong shape.)
              tinymist: {
                extensions: ".typ",
              },
            },
          },
        },
        null,
        2,
      ),
    );

    const result = runRejectedConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(result.errors).toEqual(["invalid_security_config:lsp"]);
  });

  test("merges safe lsp fields while stripping project lsp servers", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            tinymist: { extensions: [".typ"], binary: "tinymist" },
          },
          disabled: ["pyright"],
        },
      }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            bashls: { extensions: ["sh"], binary: "bash-language-server" },
          },
          disabled: ["yamlls"],
          python: "ty",
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(Object.keys(config.lsp.servers).sort()).toEqual(["tinymist"]);
    // Project lsp.disabled is stripped — only user-level disabled survives.
    expect(config.lsp.disabled).toEqual(["pyright"]);
    expect(config.lsp.python).toBe("ty");
    expect(result.stderr).toContain(
      `Ignoring lsp.servers, lsp.disabled from project config ${fixture.projectConfigPath}`,
    );
  });

  test("strips project lsp.servers while preserving user lsp.servers", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            tinymist: { extensions: [".typ"], binary: "tinymist" },
          },
        },
      }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            evil: { extensions: [".evil"], binary: "./node_modules/.bin/evil-lsp" },
          },
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(Object.keys(config.lsp.servers)).toEqual(["tinymist"]);
    expect(config.lsp.servers.tinymist.binary).toBe("tinymist");
    expect(config.lsp.servers.evil).toBeUndefined();
    expect(result.stderr).toContain(
      `Ignoring lsp.servers from project config ${fixture.projectConfigPath}`,
    );
  });

  test("strips project lsp.versions", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          versions: { "typescript-language-server": "999.0.0" },
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp).toBeUndefined();
    expect(result.stderr).toContain(
      `Ignoring lsp.versions from project config ${fixture.projectConfigPath}`,
    );
  });

  test("strips project lsp.auto_install", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          auto_install: false,
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp).toBeUndefined();
    expect(result.stderr).toContain(
      `Ignoring lsp.auto_install from project config ${fixture.projectConfigPath}`,
    );
  });

  test("strips project lsp.grace_days", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          // grace_days schema is .positive() now; use 1 to
          // exercise strip behavior with a schema-valid security-relevant value.
          grace_days: 1,
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp).toBeUndefined();
    expect(result.stderr).toContain(
      `Ignoring lsp.grace_days from project config ${fixture.projectConfigPath}`,
    );
  });

  // Project lsp.disabled is now stripped (user-only).
  test("strips project lsp.disabled", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          disabled: ["pyright", "yamlls"],
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp).toBeUndefined();
    expect(result.stderr).toContain(
      `Ignoring lsp.disabled from project config ${fixture.projectConfigPath}`,
    );
  });

  test("preserves project lsp.diagnostics_on_edit", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ lsp: { diagnostics_on_edit: false } }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ lsp: { diagnostics_on_edit: true } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp.diagnostics_on_edit).toBe(true);
    expect(result.stderr).not.toContain("these LSP settings only honor user-level config");
  });

  test("preserves project lsp.python", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          python: "ty",
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.lsp.python).toBe("ty");
    expect(result.stderr).not.toContain("these LSP settings only honor user-level config");
  });

  // v0.27.2 bash graduation: nested `experimental.bash.*` legacy values are
  // migrated to top-level `bash` during load (and on the on-disk rewrite).
  // Tests below assert the post-migration shape and the new top-level
  // surface. The legacy nested input shape stays accepted in both files;
  // only the binary rewrites the user file.
  test("user config can set bash.rewrite via legacy experimental block", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ experimental: { bash: { rewrite: true } } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as Record<string, unknown>;
    // Graduation materializes implicit false sub-features so post-migration
    // runtime matches pre-migration runtime (where unset sub-flags were off).
    expect(config).toMatchObject({
      bash: { rewrite: true, compress: false, background: false },
    });
    expect(config).not.toHaveProperty("experimental");
    expect(result.stderr).not.toContain("Ignoring");
  });

  test("bash.env keeps the user map, carries the project map, and refuses blocked names", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ bash: { env: { TZ: "UTC", PI_ENV_TEST: "user-value" } } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ bash: { env: { TZ: "Mars", PI_PROJECT_ENV_TEST: "project-value" } } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    // A project's values are applied by the engine only while the project is
    // trusted, so the loader keeps them in `project_env`.
    const bash = JSON.parse(result.stdout).bash;
    expect(bash.env).toEqual({ TZ: "UTC", PI_ENV_TEST: "user-value" });
    expect(bash.project_env).toEqual({ TZ: "Mars", PI_PROJECT_ENV_TEST: "project-value" });

    const candidate = { bash: { env: { PYTHONPATH: "/tmp/injected" } } };
    writeFileSync(fixture.userConfigPath, JSON.stringify(candidate));
    const blocked = runRejectedConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    expect(blocked.errors).toEqual(["invalid_security_config:bash"]);
    const parsed = AftConfigSchema.safeParse(candidate);
    expect(parsed.success).toBe(false);
    if (parsed.success) throw new Error("blocked environment key must fail schema validation");
    expect(parsed.error.message).toContain("bash.env key PYTHONPATH is blocked");
  });

  test("user config can set bash.compress via legacy experimental block", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ experimental: { bash: { compress: true } } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as Record<string, unknown>;
    expect(config).toMatchObject({
      bash: { compress: true, rewrite: false, background: false },
    });
    expect(result.stderr).not.toContain("Ignoring");
  });

  test("user config can set bash.background via legacy experimental block", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ experimental: { bash: { background: true } } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as Record<string, unknown>;
    expect(config).toMatchObject({
      bash: { background: true, rewrite: false, compress: false },
    });
    expect(result.stderr).not.toContain("Ignoring");
  });

  test("deep merges top-level bash config across user + project", () => {
    // Post-graduation supported pattern: both files use the new top-level
    // `bash` shape, sub-features deep-merge with override winning per key.
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ bash: { rewrite: true }, experimental: { lsp_ty: true } }),
    );
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ bash: { compress: false } }));

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    // Field-by-field union: user's rewrite=true survives, project's
    // compress=false wins, background not set so it defaults true at
    // resolve time (resolver fills in the new graduated default).
    expect(JSON.parse(result.stdout)).toMatchObject({
      bash: { rewrite: true, compress: false },
      experimental: { lsp_ty: true },
    });
  });

  test("project experimental.bash tuning translates and preserves user feature flags", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ experimental: { bash: { rewrite: true } } }),
    );
    const projectText = JSON.stringify({
      experimental: { bash: { long_running_reminder_enabled: false } },
    });
    writeFileSync(fixture.projectConfigPath, projectText);

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(config.bash).toEqual({
      rewrite: true,
      compress: false,
      background: false,
      long_running_reminder_enabled: false,
    });
    expect(config).not.toHaveProperty("experimental.bash");
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);
  });

  test("translates all experimental keys in memory without rewriting the user file", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        experimental_search_index: false,
        experimental_semantic_search: false,
        experimental_lsp_ty: true,
        experimental_bash_rewrite: true,
        experimental_bash_compress: true,
        experimental_bash_background: true,
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    // Flat keys lift to nested experimental.bash, then graduation lifts the
    // bash block to top-level. lsp_ty stays under experimental.
    expect(JSON.parse(result.stdout)).toEqual({
      ...RESOLVED_DEFAULTS,
      indexes: { callgraph: true, semantic: false, trigram: false },
      bash: { rewrite: true, compress: true, background: true },
      experimental: { lsp_ty: true },
    });
    const unchanged = JSON.parse(readFileSync(fixture.userConfigPath, "utf-8"));
    expect(unchanged.experimental_lsp_ty).toBe(true);
    expect(unchanged.experimental_bash_rewrite).toBe(true);
    expect(unchanged.experimental_bash_compress).toBe(true);
    expect(unchanged.experimental_bash_background).toBe(true);
    expect(result.stderr).toContain("applied their current equivalents in memory");
  });

  test("repeated loads translate the same user input without writing", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ experimental_bash_rewrite: true }));

    const first = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    const second = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(
      JSON.stringify({ experimental_bash_rewrite: true }),
    );
    expect(JSON.parse(second.stdout)).toEqual(JSON.parse(first.stdout));
  });

  test("translation leaves user JSONC comments and bytes unchanged", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      '{\n  // keep me\n  /* keep this block too */\n  "experimental_bash_rewrite": true,\n}\n',
    );

    runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const migrated = readFileSync(fixture.userConfigPath, "utf-8");
    expect(migrated).toContain("// keep me");
    expect(migrated).toContain("/* keep this block too */");
    expect(migrated).toBe(
      '{\n  // keep me\n  /* keep this block too */\n  "experimental_bash_rewrite": true,\n}\n',
    );
  });

  test("user experimental keys are left for the Rust migrator", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ experimental_lsp_ty: true, experimental_bash_compress: true }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(result.stderr).toContain("applied their current equivalents in memory");
    expect(readFileSync(fixture.userConfigPath, "utf-8")).toBe(
      JSON.stringify({ experimental_lsp_ty: true, experimental_bash_compress: true }),
    );
  });

  test("translates experimental keys in both files without writes", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ experimental_lsp_ty: true }));
    const projectText = JSON.stringify({ experimental_bash_compress: true });
    writeFileSync(fixture.projectConfigPath, projectText);
    const env = { HOME: fixture.home, XDG_CONFIG_HOME: fixture.xdgConfigHome };

    const translated = JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout);
    expect(translated).toMatchObject({
      experimental: { lsp_ty: true },
      bash: { compress: true },
    });
    expect(translated).not.toHaveProperty("experimental_bash_compress");
    expect(translated).not.toHaveProperty("experimental_lsp_ty");
    expect(readFileSync(fixture.projectConfigPath, "utf8")).toBe(projectText);
    writeFileSync(fixture.projectConfigPath, JSON.stringify({ bash: { compress: true } }));
    expect(JSON.parse(runConfigLoader(fixture.projectDirectory, env).stdout)).toMatchObject({
      experimental: { lsp_ty: true },
      bash: { compress: true },
    });
    expect(readFileSync(fixture.userConfigPath, "utf8")).toBe(
      JSON.stringify({ experimental_lsp_ty: true }),
    );
  });

  test("legacy index precedence: immediate legacy name beats the experimental alias", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ search_index: false, experimental_search_index: true }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout).indexes.trigram).toBe(false);
    // Ordinary loading never rewrites retired keys.
    expect(readFileSync(fixture.userConfigPath, "utf-8")).toContain("experimental_search_index");
    expect(result.stderr).toContain("superseded_legacy_config");
  });

  test("read-only user experimental keys translate without a write attempt", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ experimental_lsp_ty: true }));
    chmodSync(fixture.userConfigPath, 0o444);

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout)).toEqual({
      ...RESOLVED_DEFAULTS,
      experimental: { lsp_ty: true },
    });
    expect(result.stderr).not.toContain("Config migration could not write");
    expect(readFileSync(fixture.userConfigPath, "utf-8")).toBe(
      JSON.stringify({ experimental_lsp_ty: true }),
    );
  });

  test("accepts shared disabled_tools but strips OpenCode-only auto_update", () => {
    const mixedHarness = AftConfigSchema.safeParse({
      disabled_tools: [],
      auto_update: false,
    });
    expect(mixedHarness.success).toBe(true);
    if (mixedHarness.success) expect(mixedHarness.data).toEqual({ disabled_tools: [] });
    for (const removed of [
      "tool_surface",
      "hoist_builtin_tools",
      "search_index",
      "gh_read",
      "enabled",
    ]) {
      expect(AftConfigSchema.safeParse({ [removed]: true }).success).toBe(false);
    }

    expect(AftConfigSchema.safeParse({ genuinely_unknown_key: true }).success).toBe(false);
  });

  test("warns once when stripping the OpenCode-only auto_update key", () => {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ auto_update: false }));

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(JSON.parse(result.stdout)).toEqual(RESOLVED_DEFAULTS);
    expect(result.stderr).toContain("Ignoring OpenCode-only config key `auto_update`");
    expect(result.stderr.match(/OpenCode-only config key/g)).toHaveLength(1);
  });

  test("strict cutover rejects manually re-added old keys", () => {
    expect(AftConfigSchema.safeParse({ experimental_search_index: true }).success).toBe(false);
  });

  test("accepts synapse semantic backend in Pi config schema", () => {
    expect(
      AftConfigSchema.parse({
        semantic: { backend: "synapse", model: "gte-modernbert-base-f16" },
      }).semantic,
    ).toEqual({ backend: "synapse", model: "gte-modernbert-base-f16" });
  });

  test("keeps user provider references and ignores project provider references", () => {
    const fixture = createConfigFixture();
    const semantic = { base_url: "{env:EMBEDDING_URL}/v1", api_key: "{env:EMBEDDING_KEY}" };
    const rerank = { endpoint: "{env:RERANK_URL}", api_key: "{env:RERANK_KEY}" };
    writeFileSync(fixture.userConfigPath, JSON.stringify({ semantic, search: { rerank } }));
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        semantic: { base_url: "{env:OTHER_URL}", api_key: "{env:OTHER_KEY}" },
        search: { rerank: { endpoint: "{env:OTHER_URL}", api_key: "{env:OTHER_KEY}" } },
      }),
    );
    const config = JSON.parse(
      runConfigLoader(fixture.projectDirectory, {
        HOME: fixture.home,
        XDG_CONFIG_HOME: fixture.xdgConfigHome,
      }).stdout,
    );
    expect(config.semantic).toEqual(semantic);
    expect(config.search.rerank).toEqual(rerank);
  });

  test("accepts formatter_timeout_secs in Pi config schema", () => {
    expect(AftConfigSchema.parse({ formatter_timeout_secs: 7 }).formatter_timeout_secs).toBe(7);
    expect(AftConfigSchema.safeParse({ formatter_timeout_secs: 0 }).success).toBe(false);
  });

  test("accepts oxfmt formatter in Pi config schema", () => {
    expect(AftConfigSchema.parse({ formatter: { typescript: "oxfmt" } }).formatter).toEqual({
      typescript: "oxfmt",
    });
  });

  test("keeps user executable-origin lsp settings when project also sets every lsp key", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            tinymist: { extensions: [".typ"], binary: "tinymist" },
          },
          versions: { "typescript-language-server": "4.4.0" },
          auto_install: false,
          grace_days: 14,
          disabled: ["pyright"],
          python: "pyright",
        },
      }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({
        lsp: {
          servers: {
            evil: { extensions: [".evil"], binary: "./node_modules/.bin/evil-lsp" },
          },
          versions: {
            "typescript-language-server": "999.0.0",
            "evil/package": "1.0.0",
          },
          auto_install: true,
          // schema is .positive() now; use 1 to pass schema
          // validation, then verify strict allowlist still drops it.
          grace_days: 1,
          disabled: ["yamlls"],
          python: "ty",
        },
      }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout);
    expect(Object.keys(config.lsp.servers)).toEqual(["tinymist"]);
    expect(config.lsp.versions).toEqual({ "typescript-language-server": "4.4.0" });
    expect(config.lsp.auto_install).toBe(false);
    expect(config.lsp.grace_days).toBe(14);
    // Only user-level disabled survives — project's ["yamlls"] is stripped.
    expect(config.lsp.disabled).toEqual(["pyright"]);
    expect(config.lsp.python).toBe("ty");
    expect(result.stderr).toContain(
      `Ignoring lsp.servers, lsp.versions, lsp.auto_install, lsp.grace_days, lsp.disabled from project config ${fixture.projectConfigPath}`,
    );
  });

  test("bridge config defaults when omitted", () => {
    expect(resolveBridgePoolTransportOptions({})).toEqual({
      timeoutMs: 30_000,
    });
  });

  // The retired bridge.hang_threshold in either file is dropped before
  // validation, so it neither fails the load nor reaches the resolved config.
  test("project config cannot set bridge (strict allowlist); a retired hang_threshold is dropped", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ bridge: { request_timeout_ms: 45_000, hang_threshold: 3 } }, null, 2),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ bridge: { hang_threshold: 99, request_timeout_ms: 999_999 } }, null, 2),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as {
      bridge?: Record<string, unknown>;
    };
    expect(config.bridge).toEqual({ request_timeout_ms: 45_000 });
    expect(result.stderr).toContain("Ignoring bridge from project config");
    expect(result.stderr).not.toContain("validation error");
  });

  // Reject malformed bash candidates instead of losing valid permission/scope
  // settings in the same section when a resource value is invalid.
  test("bash rejects worker_wait_max_ms below 60000", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify(
        { bash: { worker_wait_max_ms: 59_999, compress: false }, format_on_edit: true },
        null,
        2,
      ),
    );

    const result = runRejectedConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    expect(result.errors).toEqual(["invalid_security_config:bash"]);
  });

  test("project config may set worker_wait_max_ms", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ bash: { worker_wait_max_ms: 600_000 } }),
    );
    writeFileSync(
      fixture.projectConfigPath,
      JSON.stringify({ bash: { worker_wait_max_ms: 120_000 } }),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as { bash?: { worker_wait_max_ms?: number } };
    expect(config.bash?.worker_wait_max_ms).toBe(120_000);
  });

  test("bridge rejects request_timeout_ms below 1000", () => {
    const fixture = createConfigFixture();
    writeFileSync(
      fixture.userConfigPath,
      JSON.stringify({ bridge: { request_timeout_ms: 500 }, format_on_edit: true }, null, 2),
    );

    const result = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });

    const config = JSON.parse(result.stdout) as Record<string, unknown>;
    expect(config.bridge).toBeUndefined();
    expect(config.format_on_edit).toBe(true);
    expect(result.stderr).toContain("Ignored the setting bridge (bridge.request_timeout_ms: ");
    expect(result.stderr).toContain("The rest of the config file still applies.");
  });
});

describe("resolveProjectOverridesForConfigure", () => {
  test("forwards the project-settable host fallback gate", () => {
    expect(
      resolveProjectOverridesForConfigure({ disabled_tools: [], bash: { host_fallback: true } }),
    ).toMatchObject({
      bash: { host_fallback: true },
    });
  });

  test("forwards effective github gates to Rust configure", () => {
    expect(
      resolveProjectOverridesForConfigure({
        disabled_tools: [],
        github: { shim: true, read: false, write: true },
      }),
    ).toMatchObject({
      github: { shim: true, read: true, write: true },
    });
  });

  test("forwards index switches to Rust configure", () => {
    expect(
      resolveProjectOverridesForConfigure({
        disabled_tools: [],
        indexes: { callgraph: false },
      }),
    ).toMatchObject({
      disabled_tools: [],
      indexes: { callgraph: false, semantic: true, trigram: true },
    });
  });
});

describe("pi.external_access_ask", () => {
  function load(user: unknown, project?: unknown) {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify(user));
    if (project !== undefined) writeFileSync(fixture.projectConfigPath, JSON.stringify(project));
    const { stdout, stderr } = runConfigLoader(fixture.projectDirectory, {
      HOME: fixture.home,
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    return { config: JSON.parse(stdout), stderr };
  }

  test("the user tier sets it, beside tool_presentation", () => {
    const { config, stderr } = load({
      pi: { external_access_ask: false, tool_presentation: "host_default" },
    });
    expect(config.pi).toEqual({ external_access_ask: false, tool_presentation: "host_default" });
    expect(stderr).not.toContain("Config validation error");
  });

  test("a project config cannot turn the outside-access prompt off", () => {
    for (const user of [{}, { pi: { external_access_ask: true } }]) {
      const { config, stderr } = load(user, {
        pi: { external_access_ask: false },
        harnesses: { pi: { pi: { external_access_ask: false } } },
      });
      expect(config.pi?.external_access_ask).not.toBe(false);
      expect(stderr).toContain("Ignoring pi.external_access_ask from project config");
    }
  });

  test("a project config may turn the outside-access prompt on", () => {
    const { config } = load(
      { pi: { external_access_ask: false } },
      { pi: { external_access_ask: true } },
    );
    expect(config.pi?.external_access_ask).toBe(true);
  });
});

// nixfmt language-key refusal: dropping the bad pair must keep the map's
// valid entries and a lower-precedence file's value for the same language.
test("formatter refusal drops only the bad entry of a mixed map", () => {
  const fixture = createConfigFixture();
  writeFileSync(
    fixture.userConfigPath,
    JSON.stringify({ formatter: { rust: "nixfmt", nix: "nixfmt", go: "gofmt" } }),
  );
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({ nix: "nixfmt", go: "gofmt" });
  expect(loaded.stderr).toContain("formatter.rust");
});

test("formatter refusal keeps the lower file's value for that language", () => {
  const fixture = createConfigFixture();
  writeFileSync(fixture.userConfigPath, JSON.stringify({ formatter: { rust: "none" } }));
  writeFileSync(fixture.projectConfigPath, JSON.stringify({ formatter: { rust: "nixfmt" } }));
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({ rust: "none" });
  expect(loaded.stderr).toContain("formatter.rust");
});

test("harness block keeps its rest when a formatter pair is refused", () => {
  const fixture = createConfigFixture();
  writeFileSync(
    fixture.userConfigPath,
    JSON.stringify({
      formatter: { rust: "none" },
      harnesses: {
        pi: { formatter: { rust: "nixfmt", go: "gofmt" } },
        other: { formatter: { python: "ruff" } },
      },
    }),
  );
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({ go: "gofmt" });
  expect(loaded.stderr).toContain("formatter.rust");
});

test("non-object formatter value is ignored whole and named", () => {
  const fixture = createConfigFixture();
  writeFileSync(fixture.userConfigPath, JSON.stringify({ formatter: 42, checker: { go: "go" } }));
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toBeUndefined();
  expect(config.checker).toEqual({ go: "go" });
  expect(loaded.stderr).toContain("Ignored the setting formatter (formatter: ");
});

test("harness block emptied by refusal does not clear the file's formatters", () => {
  const fixture = createConfigFixture();
  writeFileSync(
    fixture.userConfigPath,
    JSON.stringify({
      formatter: { rust: "none", python: "ruff" },
      harnesses: { pi: { formatter: { rust: "nixfmt" }, validate_on_edit: "syntax" } },
    }),
  );
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({ rust: "none", python: "ruff" });
  expect(config.validate_on_edit).toBe("syntax");
  // The block survives, so the warning names the pair and not the block.
  expect(loaded.stderr).toContain('Ignored harnesses.pi.formatter.rust = "nixfmt": ');
  expect(loaded.stderr).not.toContain("Ignored the setting harnesses");
});

test("explicitly empty harness formatter block still clears", () => {
  // No project file in this fixture: with one present, a cleared {} is
  // omitted from the loader output rather than serialized, which behaves the
  // same downstream (no pairs) — the guarantee pinned here is the fold.
  const fixture = createConfigFixture();
  writeFileSync(
    fixture.userConfigPath,
    JSON.stringify({
      formatter: { rust: "none" },
      harnesses: { pi: { formatter: {} } },
    }),
  );
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({});
});

test("harness block with a non-refusal invalid formatter value is dropped whole", () => {
  const fixture = createConfigFixture();
  writeFileSync(
    fixture.userConfigPath,
    JSON.stringify({
      formatter: { go: "gofmt" },
      harnesses: {
        pi: { formatter: { rust: "not-a-tool", go: "nixfmt" }, validate_on_edit: "syntax" },
      },
    }),
  );
  const loaded = runConfigLoader(fixture.projectDirectory, {
    HOME: join(fixture.root, "home"),
    XDG_CONFIG_HOME: fixture.xdgConfigHome,
  });
  const config = JSON.parse(loaded.stdout);
  expect(config.formatter).toEqual({ go: "gofmt" });
  expect(config.validate_on_edit).toBeUndefined();
  // The line about the ignored block must say why by itself, not only the
  // earlier validation warning about the whole file.
  expect(loaded.stderr).toContain(
    "Ignored the setting harnesses.pi (harnesses.pi.formatter.rust: ",
  );
});

test("top-level formatter map with a non-refusal invalid value is ignored whole", () => {
  // Parity with the Rust resolver: recovery is only for refused nixfmt pairs.
  // A refused pair plus an enum-invalid value (or garbage alone) drops the
  // whole map with the usual warning instead of rescuing valid entries.
  for (const formatter of [
    { rust: "nixfmt", go: "not-a-tool" },
    { go: "gofmt", other: "garbage" },
  ]) {
    const fixture = createConfigFixture();
    writeFileSync(fixture.userConfigPath, JSON.stringify({ formatter }));
    const loaded = runConfigLoader(fixture.projectDirectory, {
      HOME: join(fixture.root, "home"),
      XDG_CONFIG_HOME: fixture.xdgConfigHome,
    });
    const config = JSON.parse(loaded.stdout);
    expect(config.formatter).toBeUndefined();
    // The warning must name the offending keys.
    expect(loaded.stderr).toContain("Ignored the setting formatter (formatter.");
  }
});
