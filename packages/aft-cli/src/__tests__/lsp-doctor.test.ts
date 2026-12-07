/// <reference path="../bun-test.d.ts" />

import { afterEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { acquireEnv } from "../../../aft-bridge/src/__tests__/test-utils/env-guard.js";
import type { HarnessAdapter, HarnessConfigPaths } from "../adapters/types.js";
import {
  printLspDoctorHelp,
  renderLspInspection,
  runLspDoctor,
  typescriptPackageWarning,
} from "../commands/lsp.js";
import type { AftRequest, AftResponse } from "../lib/aft-bridge.js";
import { CLI } from "../lib/cli.js";

function makeAdapter(opts: { kind?: "opencode" | "pi" } = {}): HarnessAdapter {
  const kind = opts.kind ?? "opencode";
  const configPaths: HarnessConfigPaths = {
    configDir: "/tmp/aft-test",
    harnessConfig: `/tmp/aft-test/${kind}.jsonc`,
    harnessConfigFormat: "jsonc",
    aftConfig: "/tmp/aft-test/aft.jsonc",
    aftConfigFormat: "jsonc",
  };

  return {
    kind,
    displayName: kind === "pi" ? "Pi" : "OpenCode",
    pluginPackageName: `@cortexkit/aft-${kind}`,
    pluginEntryWithVersion: `@cortexkit/aft-${kind}@latest`,
    isInstalled: () => true,
    getHostVersion: () => "test",
    detectConfigPaths: () => configPaths,
    hasPluginEntry: () => true,
    ensurePluginEntry: async () => ({
      ok: true,
      action: "already_present",
      message: "already registered",
      configPath: configPaths.harnessConfig,
    }),
    getPluginCacheInfo: () => ({
      path: "/tmp/aft-test/plugin-cache",
      exists: false,
    }),
    getStorageDir: () => "/tmp/aft-test/storage",
    getLogFile: () => "/tmp/aft-test/aft.log",
    getInstallHint: () => "Install OpenCode",
    clearPluginCache: async () => ({
      action: "not_found",
      path: "/tmp/aft-test/plugin-cache",
    }),
  };
}

function captureConsole(fn: () => void): string[] {
  const original = console.log;
  const lines: string[] = [];
  console.log = (message?: unknown) => {
    lines.push(String(message ?? ""));
  };
  try {
    fn();
  } finally {
    console.log = original;
  }
  return lines;
}

const tempRoots = new Set<string>();
let releaseEnv: (() => void) | undefined;

function tempRoot(prefix: string): string {
  const root = mkdtempSync(join(tmpdir(), prefix));
  tempRoots.add(root);
  return root;
}

afterEach(() => {
  releaseEnv?.();
  releaseEnv = undefined;
  for (const root of tempRoots) rmSync(root, { recursive: true, force: true });
  tempRoots.clear();
});

describe("doctor lsp", () => {
  test("renders help text when no file is passed", () => {
    const lines = captureConsole(() => printLspDoctorHelp());
    expect(lines.join("\n")).toContain(`Usage: ${CLI} doctor lsp <file>`);
  });

  test("passes --harness through adapter selection", async () => {
    const seenArgv: string[][] = [];
    const code = await runLspDoctor({
      argv: ["./sample.py", "--harness", "pi"],
      findBinary: () => "/tmp/aft",
      resolveAdapters: async (argv) => {
        seenArgv.push(argv);
        return [makeAdapter()];
      },
      sendRequest: async () => ({
        id: "doctor-lsp-inspect",
        success: true,
        file: "/tmp/sample.py",
        extension: "py",
        project_root: "/tmp",
        matching_servers: [],
        diagnostics_count: 0,
        diagnostics: [],
      }),
    });

    expect(code).toBe(0);
    expect(seenArgv[0]).toEqual(["./sample.py", "--harness", "pi"]);
  });

  test("warns when a spawned TypeScript server cannot resolve the project package", () => {
    const projectRoot = tempRoot("aft-lsp-ts-project-");
    const response = {
      success: true as const,
      file: `${projectRoot}/main.ts`,
      extension: "ts",
      project_root: projectRoot,
      matching_servers: [
        {
          id: "typescript",
          name: "TypeScript Language Server",
          kind: "typescript",
          extensions: ["ts"],
          root_markers: ["package.json"],
          binary_name: "typescript-language-server",
          binary_path: "/cache/typescript-language-server",
          binary_source: "managed_install",
          workspace_root: projectRoot,
          spawn_status: "ok",
          args: ["--stdio"],
        },
      ],
      diagnostics_count: 0,
      diagnostics: [],
    };
    expect(typescriptPackageWarning(response)).toBe(
      "typescript package not resolvable from project — server will produce no diagnostics",
    );

    const output = renderLspInspection("./main.ts", {
      ...response,
      typescript_package_warning:
        "typescript package not resolvable from project — server will produce no diagnostics",
    });

    expect(output).toContain(
      "Warning: typescript package not resolvable from project — server will produce no diagnostics",
    );
  });

  test("renders structured lsp_inspect response as human text", () => {
    const output = renderLspInspection("./main.py", {
      success: true,
      file: "/repo/main.py",
      extension: "py",
      project_root: "/repo",
      experimental_lsp_ty: true,
      disabled_lsp: ["python"],
      lsp_paths_extra: ["/cache/bin"],
      matching_servers: [
        {
          id: "ty",
          name: "ty",
          kind: "ty",
          extensions: ["py", "pyi"],
          root_markers: ["requirements.txt"],
          binary_name: "ty",
          binary_path: "/usr/local/bin/ty",
          binary_source: "path",
          workspace_root: "/repo",
          spawn_status: "ok",
          args: ["server"],
        },
      ],
      diagnostics_count: 1,
      diagnostics: [
        {
          file: "/repo/main.py",
          line: 12,
          column: 8,
          severity: "error",
          message: "Undefined name 'foo'",
        },
      ],
    });

    expect(output).toContain("LSP inspection — ./main.py");
    expect(output).toContain("AFT's managed cache: /cache/bin");
    expect(output).toContain("✓ ty");
    expect(output).toContain("Binary: /usr/local/bin/ty (found via path)");
    expect(output).toContain("/repo/main.py:12:8 [error] Undefined name 'foo'");
  });

  test("sends configure without retired install keys, then lsp_inspect", async () => {
    const cacheRoot = tempRoot("aft-lsp-cache-");
    releaseEnv = await acquireEnv({ AFT_CACHE_DIR: cacheRoot });
    mkdirSync(join(cacheRoot, "lsp-packages", "pyright", "node_modules", ".bin"), {
      recursive: true,
    });

    const requests: AftRequest[][] = [];
    const responses: AftResponse[] = [
      { id: "doctor-lsp-configure", success: true },
      {
        id: "doctor-lsp-inspect",
        success: true,
        file: "/repo/main.py",
        extension: "py",
        project_root: "/repo",
        matching_servers: [
          {
            id: "ty",
            name: "ty",
            kind: "ty",
            extensions: ["py"],
            root_markers: ["requirements.txt"],
            binary_name: "ty",
            binary_path: null,
            binary_source: "not_found",
            workspace_root: "/repo",
            spawn_status: "binary_not_installed",
            args: ["server"],
          },
        ],
        diagnostics_count: 0,
        diagnostics: [],
      },
    ];
    const code = await runLspDoctor({
      argv: ["./main.py", "--harness", "opencode"],
      findBinary: () => "/tmp/aft-bin",
      resolveAdapters: async () => [makeAdapter()],
      sendRequests: async (binary, batch) => {
        expect(binary).toBe("/tmp/aft-bin");
        requests.push(batch);
        return responses;
      },
    });

    expect(code).toBe(0);
    expect(requests[0][0].command).toBe("configure");
    expect(requests[0][0].harness).toBe("opencode");
    expect(requests[0][0]).not.toHaveProperty("lsp_paths_extra");
    expect(requests[0][0]).not.toHaveProperty("lsp_auto_install_binaries");
    expect(requests[0][0]).not.toHaveProperty("lsp_inflight_installs");
    expect(requests[0][1].command).toBe("lsp_inspect");
  });

  test("configure payload includes harness=pi when --harness pi is selected", async () => {
    const requests: AftRequest[][] = [];
    const code = await runLspDoctor({
      argv: ["./main.py", "--harness", "pi"],
      findBinary: () => "/tmp/aft-bin",
      resolveAdapters: async () => [makeAdapter({ kind: "pi" })],
      sendRequests: async (_binary, batch) => {
        requests.push(batch);
        return [
          { id: "doctor-lsp-configure", success: true },
          {
            id: "doctor-lsp-inspect",
            success: true,
            file: "/repo/main.py",
            extension: "py",
            project_root: "/repo",
            matching_servers: [],
            diagnostics_count: 0,
            diagnostics: [],
          },
        ];
      },
    });

    expect(code).toBe(0);
    expect(requests[0][0].harness).toBe("pi");
  });

  test.each([
    [
      "python",
      "pyright-langserver",
      "workspace virtualenv, project node_modules/.bin, AFT's managed cache, or PATH",
    ],
    ["ty", "ty", "workspace virtualenv, project node_modules/.bin, AFT's managed cache, or PATH"],
    ["tinymist", "tinymist", "project node_modules/.bin, AFT's managed cache, or PATH"],
  ])(
    "reports the search locations in order for missing %s binaries",
    (kind: string, binaryName: string, locations: string) => {
      const output = renderLspInspection("./file", {
        success: true,
        matching_servers: [
          {
            id: kind,
            name: kind,
            kind,
            extensions: [],
            root_markers: [],
            binary_name: binaryName,
            binary_path: null,
            binary_source: "not_found",
            workspace_root: "/repo",
            spawn_status: "binary_not_installed",
            args: [],
          },
        ],
      });

      expect(output.split("\n")).toContain(
        `    Binary: ${binaryName} (NOT FOUND in ${locations})`,
      );
    },
  );
});
