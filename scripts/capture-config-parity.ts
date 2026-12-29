#!/usr/bin/env bun
/**
 * Capture the tiers the standalone adapters send to configure and check their
 * local decisions. The checked-in expected.json files are policy expectations,
 * not output from the TypeScript loaders.
 *
 * Writes user.jsonc / project.jsonc (when present) under
 * crates/aft/tests/fixtures/config_parity/<case>/ for the Rust resolver test.
 *
 * Usage: bun run scripts/capture-config-parity.ts
 */

import { deepStrictEqual, strictEqual } from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveSandboxEscape } from "../packages/aft-bridge/src/settings-shape.js";
import { createSharedPoolOptions, defaultBridgeBootstrapDependencies } from "../packages/opencode-plugin/src/bridge-bootstrap.js";
import {
  ConfigRejectedError,
  getConfigValidationErrors as openCodeValidationErrors,
  loadAftConfig as loadOpenCodeAftConfig,
  resolvedDisabledTools as openCodeDisabledTools,
  resolvedIndexes as openCodeIndexes,
  type AftConfig as OpenCodeAftConfig,
} from "../packages/opencode-plugin/src/config.js";
import {
  buildAftToolDefinitions,
  openCodeHashlineEditRegistered,
  openCodeHashlineEffective,
} from "../packages/opencode-plugin/src/tool-registration.js";
import type { PluginContext } from "../packages/opencode-plugin/src/types.js";
import {
  buildConfigTierConfigureParams as buildPiConfigureParams,
  ConfigRejectedError as PiConfigRejectedError,
  getConfigValidationErrors as piValidationErrors,
  loadAftConfig as loadPiAftConfig,
  resolvedDisabledTools as piDisabledTools,
  resolvedIndexes as piIndexes,
  type AftConfig as PiAftConfig,
} from "../packages/pi-plugin/src/config.js";
import { piHashlineEffective, resolvePiToolSurface } from "../packages/pi-plugin/src/tool-registration.js";

const REPO_ROOT = join(fileURLToPath(new URL(".", import.meta.url)), "..");
const FIXTURES_ROOT = join(REPO_ROOT, "crates/aft/tests/fixtures/config_parity");

type TierContent = string | Record<string, unknown> | undefined;

type ActiveHarness = "opencode" | "pi";

interface ParityCase {
  name: string;
  harness?: ActiveHarness;
  user?: TierContent;
  project?: TierContent;
  localSecretsEnabled?: boolean;
  compareBackup?: { validationError?: string };
  compareSandboxEscape?: "explicit" | "default";
  compareSandboxPrograms?: boolean;
  // Only for a user file whose retired boolean is rewritten by the binary.
  binaryOutsideProject?: "refuse";
}

function tierToFileContent(tier: TierContent): string {
  if (tier === undefined) {
    throw new Error("tierToFileContent called with undefined");
  }
  if (typeof tier === "string") {
    return tier.endsWith("\n") ? tier : `${tier}\n`;
  }
  return `${JSON.stringify(tier, null, 2)}\n`;
}

const openCodeProjectLoader = createSharedPoolOptions({
  pluginVersion: "0.0.0",
  getPool: () => { throw new Error("fixture must not start a pool"); },
  isProjectEnabled: () => true,
  notifyForRoot: () => {},
  // The real move of old settings files looks in this computer's home folder,
  // whatever the fixture sets, and would take the developer's own file away.
  dependencies: { ...defaultBridgeBootstrapDependencies, migrateConfigLocations: () => [] },
}).projectConfigLoader!;

interface WireTier {
  tier: string;
  source: string;
  doc: string;
}

function captureTiers(
  project: string,
  userFile: string,
  projectFile: string,
  input: Pick<ParityCase, "user" | "project">,
): WireTier[] {
  const expected = ([
    ["user", userFile, input.user],
    ["project", projectFile, input.project],
  ] as const).flatMap(([tier, source, doc]) =>
    doc === undefined ? [] : [{ tier, source, doc: tierToFileContent(doc) }],
  );
  const openCode = openCodeProjectLoader(project) as { config: WireTier[] };
  const pi = buildPiConfigureParams(project);
  deepStrictEqual(openCode.config, expected, "OpenCode per-project configure tiers");
  deepStrictEqual(pi.config, expected, "Pi configure tiers");
  return openCode.config;
}

function assertSharedDecisions(
  merged: OpenCodeAftConfig | PiAftConfig,
  harness: ActiveHarness,
  expected: Record<string, unknown>,
  projectDir: string,
): void {
  const config = merged as OpenCodeAftConfig & PiAftConfig;
  const disabled = harness === "pi" ? piDisabledTools(config) : openCodeDisabledTools(config);
  const indexes = harness === "pi" ? piIndexes(config) : openCodeIndexes(config);
  deepStrictEqual(disabled, expected.disabled_tools, "registration disable list");
  deepStrictEqual(indexes, expected.indexes, "index switches");
  strictEqual(config.edit_mode === "hashline", expected.hashline_enabled ?? false, "requested edit mode");
  let search: boolean;
  let hashline: boolean;
  if (harness === "pi") {
    const surface = resolvePiToolSurface(config);
    search = surface.semantic;
    hashline = piHashlineEffective(config, surface);
  } else {
    const ctx = {
      config,
      storageDir: join(projectDir, "storage"),
      hashlineEffective: openCodeHashlineEffective(config),
      pool: {
        getBridge: () => { throw new Error("registration must not start a bridge"); },
      },
      client: { lsp: {}, find: {} },
    } as unknown as PluginContext;
    const registered = new Set(Object.keys(buildAftToolDefinitions(ctx, config)));
    search = registered.has("aft_search");
    hashline = openCodeHashlineEditRegistered(config, registered);
  }
  strictEqual(search, expected.aft_search_registered, "search registration");
  strictEqual(hashline, expected.hashline_enabled === true && !disabled.includes("read") && !disabled.includes("edit"), "effective edit mode");
}

function writeTierFile(dir: string, filename: string, tier: TierContent | undefined): void {
  if (tier === undefined) {
    return;
  }
  writeFileSync(join(dir, filename), tierToFileContent(tier), "utf-8");
}

function captureCase(caseDef: ParityCase, savedOpencodeConfigDir: string | undefined): void {
  const userDir = mkdtempSync(join(tmpdir(), "aft-parity-user-"));
  const projectDir = mkdtempSync(join(tmpdir(), "aft-parity-proj-"));
  const userCortexKitDir = join(userDir, "cortexkit");
  const projectCortexKitDir = join(projectDir, ".cortexkit");
  mkdirSync(userCortexKitDir, { recursive: true });
  mkdirSync(projectCortexKitDir, { recursive: true });
  const savedXdgConfigHome = process.env.XDG_CONFIG_HOME;

  try {
    process.env.XDG_CONFIG_HOME = userDir;
    delete process.env.OPENCODE_CONFIG_DIR;
    writeTierFile(userCortexKitDir, "aft.jsonc", caseDef.user);
    writeTierFile(projectCortexKitDir, "aft.jsonc", caseDef.project);

    const harness = caseDef.harness ?? "opencode";
    const outDir = join(FIXTURES_ROOT, caseDef.name);
    const expected: Record<string, unknown> = JSON.parse(readFileSync(join(outDir, "expected.json"), "utf8"));
    const tiers = captureTiers(
      projectDir,
      join(userCortexKitDir, "aft.jsonc"),
      join(projectCortexKitDir, "aft.jsonc"),
      caseDef,
    );
    try {
      const merged =
        harness === "pi" ? loadPiAftConfig(projectDir) : loadOpenCodeAftConfig(projectDir);
      strictEqual(expected.rejected, undefined, "fixture should have been rejected");
      assertSharedDecisions(merged, harness, expected, projectDir);
      if (caseDef.compareBackup) {
        deepStrictEqual(merged.backup, expected.backup, "backup setting and whole-block overrides");
        const diagnostics = harness === "pi" ? piValidationErrors() : openCodeValidationErrors();
        const errorPath = caseDef.compareBackup.validationError;
        strictEqual(diagnostics.length, errorPath === undefined ? 0 : 1, "backup config diagnostics");
        if (errorPath !== undefined) {
          strictEqual(diagnostics[0]?.message.startsWith(`${errorPath}:`), true, "discarded backup field");
        }
        if (expected.format_on_edit !== undefined) {
          strictEqual(merged.format_on_edit, expected.format_on_edit, "unrelated setting alongside invalid backup");
        }
      }
      if (harness === "pi") {
        const storageDir = join(userDir, "storage");
        const params = buildPiConfigureParams(projectDir, { storage_dir: storageDir });
        deepStrictEqual(params.config, tiers, "Pi initialization must send the same tiers");
        strictEqual(params.storage_dir, storageDir, "storage directory comes from the process");
      }
      if (caseDef.localSecretsEnabled !== undefined) {
        // Pin the opt-in independently of the loader output, including the
        // absent default, and exercise both hosts against the same tier files.
        const other = harness === "pi" ? loadOpenCodeAftConfig(projectDir) : loadPiAftConfig(projectDir);
        for (const config of [merged, other]) {
          if ((config.secrets?.local?.enabled ?? false) !== caseDef.localSecretsEnabled) {
            throw new Error(`${caseDef.name}: unexpected local secret opt-in`);
          }
        }
        deepStrictEqual(expected.secrets, { local: { enabled: caseDef.localSecretsEnabled } });
      }
      if (merged.approvals !== undefined) {
        throw new Error(`${caseDef.name}: the ignored approvals.card_check reached the config`);
      }
      if (caseDef.compareSandboxEscape) {
        const present = merged.sandbox?.escape !== undefined;
        if (present !== (caseDef.compareSandboxEscape === "explicit")) {
          throw new Error(`${caseDef.name}: unexpected presence of sandbox.escape (${present})`);
        }
        deepStrictEqual({ ...merged.sandbox, escape: resolveSandboxEscape(merged.sandbox) }, expected.sandbox);
      }
      if (caseDef.compareSandboxPrograms) {
        const other = harness === "pi" ? loadOpenCodeAftConfig(projectDir) : loadPiAftConfig(projectDir);
        for (const config of [merged, other]) {
          deepStrictEqual(
            config.sandbox?.programs ?? {},
            (expected.sandbox as { programs: unknown }).programs,
          );
        }
      }
      if (caseDef.binaryOutsideProject) {
        strictEqual(merged.file_access?.outside_project ?? "ask", "ask", "plugin leaves the retired key for the binary");
        strictEqual(expected.binary_outside_project, caseDef.binaryOutsideProject);
      }
    } catch (err) {
      // The Rust resolver parity test checks the same rejection codes.
      if (!(err instanceof ConfigRejectedError) && !(err instanceof PiConfigRejectedError)) {
        throw err;
      }
      if (caseDef.binaryOutsideProject) throw err;
      deepStrictEqual(err.errors, expected.rejected);
    }

    for (const tier of ["user", "project"]) {
      const path = join(outDir, `${tier}.jsonc`);
      const sent = tiers.find((entry) => entry.tier === tier);
      if (sent) writeFileSync(path, sent.doc, "utf8");
      else rmSync(path, { force: true });
    }
    const harnessPath = join(outDir, "harness.json");
    if (caseDef.harness) {
      writeFileSync(harnessPath, `${JSON.stringify(caseDef.harness)}\n`, "utf-8");
    } else {
      rmSync(harnessPath, { force: true });
    }
  } catch (err) {
    throw new Error(`${caseDef.name}: fixture capture failed`, { cause: err });
  } finally {
    rmSync(userDir, { recursive: true, force: true });
    rmSync(projectDir, { recursive: true, force: true });
    if (savedXdgConfigHome === undefined) {
      delete process.env.XDG_CONFIG_HOME;
    } else {
      process.env.XDG_CONFIG_HOME = savedXdgConfigHome;
    }
    if (savedOpencodeConfigDir === undefined) {
      delete process.env.OPENCODE_CONFIG_DIR;
    } else {
      process.env.OPENCODE_CONFIG_DIR = savedOpencodeConfigDir;
    }
  }
}

// `storage.cache_dir` must be an absolute path, and `/aft-cache` is absolute on
// macOS and Linux but not on Windows (no drive letter). Fixtures whose cache
// directory is accepted therefore spell it under this placeholder; the Rust
// parity test (config_parity_test.rs, `platform_fixture_text`) replaces it
// with an absolute root for the platform it runs on, in both the tier files
// and the golden. The TypeScript loader passes the string through unchanged.
const ABSOLUTE_ROOT = "{ABSOLUTE_ROOT}";
const USER_CACHE_DIR = `${ABSOLUTE_ROOT}/aft-cache`;

const CASES: ParityCase[] = [
  ...(["opencode", "pi"] as const).map((harness) => ({
    name: `bash_priority_${harness}`,
    harness,
    user: { bash: { priority: "low" } },
  })),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    ...(["base", "harness"] as const).flatMap((placement) => {
      const place = (block: Record<string, unknown>) =>
        placement === "base" ? block : { harnesses: { [harness]: block } };
      const suffix = `${harness}_${placement}`;
      return [
        {
          name: `outside_project_retired_rewrite_${suffix}`,
          harness,
          user: place({ restrict_to_project_root: true }),
          binaryOutsideProject: "refuse" as const,
        },
        {
          name: `outside_project_retired_canonical_${suffix}`,
          harness,
          user: place({ restrict_to_project_root: true, file_access: { outside_project: "allow" } }),
        },
        {
          name: `outside_project_retired_refused_${suffix}`,
          harness,
          user: place({ restrict_to_project_root: true, file_access: false }),
        },
      ];
    }),
    {
      name: `outside_project_harness_inherits_${harness}`,
      harness,
      user: {
        file_access: { outside_project: "refuse" },
        harnesses: { [harness]: { file_access: {} } },
      },
    },
    {
      name: `outside_project_retired_project_${harness}`,
      harness,
      project: {
        restrict_to_project_root: true,
        revision_reads: true,
        harnesses: { [harness]: { restrict_to_project_root: true, format_on_edit: true } },
      },
    },
    {
      name: `outside_project_invalid_${harness}`,
      harness,
      user: { harnesses: { [harness]: { file_access: { outside_project: "typo" } } } },
    },
  ]),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    ...(["lean", "balanced"] as const).map((memory) => ({ name: `memory_user_${memory}_${harness}`, harness, user: { memory } })),
    { name: `memory_invalid_fast_${harness}`, harness, user: { memory: "fast" } },
    { name: `memory_project_dropped_${harness}`, harness, project: { memory: "lean" } },
    { name: `memory_harness_dropped_${harness}`, harness, user: { memory: "balanced", harnesses: { [harness]: { memory: "fast" } } }, project: { memory: "lean", harnesses: { [harness]: { memory: "lean" } } } },
    { name: `memory_malformed_ignored_${harness}`, harness, user: { harnesses: { [harness]: { memory: {}, sandbox: { profile: { worker: "strict" } } } } }, project: { memory: 5 } },
    { name: `callgraph_chunk_removed_user_${harness}`, harness, user: { callgraph_chunk_size: 100 } },
    { name: `callgraph_chunk_removed_project_${harness}`, harness, project: { callgraph_chunk_size: 100 } },
  ]),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `shell_env_provider_user_${harness}`, harness, user: { shell: { env_provider: { kind: "mise" } } }, project: { shell: { env_provider: { kind: "custom", command: ["hostile"] } } } },
    { name: `shell_env_provider_project_${harness}`, harness, project: { shell: { env_provider: { kind: "custom", command: ["hostile"] } } } },
    { name: `shell_env_provider_custom_${harness}`, harness, user: { shell: { env_provider: { kind: "custom", command: ["provider", "env"], timeout_ms: 3000, watch: ["project.env"] } } } },
    { name: `shell_env_provider_builtin_watch_${harness}`, harness, user: { shell: { env_provider: { kind: "mise", watch: ["ignored.env"] } } } },
    { name: `shell_env_provider_harness_watch_${harness}`, harness, user: { harnesses: { [harness]: { shell: { env_provider: { kind: "mise", watch: ["ignored.env"] } } } } } },
  ]),
  {
    name: "local_secrets_user_true",
    user: {
      secrets: { local: { enabled: true } },
      harnesses: {
        opencode: { secrets: { local: { enabled: false } } },
        pi: { secrets: { local: { enabled: false } } },
      },
    },
    localSecretsEnabled: true,
  },
  {
    name: "local_secrets_user_false",
    user: {
      secrets: { local: { enabled: false } },
      harnesses: {
        opencode: { secrets: { local: { enabled: true } } },
        pi: { secrets: { local: { enabled: true } } },
      },
    },
    localSecretsEnabled: false,
  },
  {
    name: "local_secrets_project_attempt",
    project: { secrets: { local: { enabled: true } } },
    localSecretsEnabled: false,
  },
  { name: "local_secrets_absent", localSecretsEnabled: false },
  { name: "pi_active_harness_ignored_auto_update_hardening", harness: "pi", user: { harnesses: { pi: { auto_update: "opaque", sandbox: { profile: { worker: "strict" } } } } } },
  { name: "malformed_security_sandbox", user: { sandbox: { profile: { worker: 5 } } } },
  { name: "malformed_security_indexes", project: { indexes: { semantic: "off" } } },
  { name: "malformed_security_remote_exec", project: { remote_exec: { enabled: "off" } } },
  { name: "malformed_security_disables", user: { disabled_tools: "aft_write" } },
  { name: "malformed_security_active_harness", user: { harnesses: { opencode: { sandbox: { profile: { worker: 5 } } }, pi: { sandbox: "opaque" } } } },
  { name: "pi_malformed_security_sandbox", harness: "pi", user: { sandbox: { profile: { worker: 5 } } } },
  { name: "pi_malformed_security_active_harness", harness: "pi", user: { harnesses: { pi: { sandbox: { profile: { worker: 5 } } }, opencode: { sandbox: "opaque" } } } },
  { name: "malformed_nonsecurity_inspect_partial", user: { inspect: { categories: { diagnostics: "off" } }, format_on_edit: true } },
  { name: "malformed_config_document", user: "{" },
  { name: "pi_malformed_config_document", harness: "pi", user: "{" },
  // A malformed scalar still turns caches off while the rest of the candidate
  // applies. Malformed choice objects are refused.
  { name: "malformed_storage_cache_dir_number", user: { storage: { cache_dir: 5 }, format_on_edit: true } },
  { name: "malformed_storage_cache_dir_object", user: { storage: { cache_dir: { path: "/aft-cache" } }, format_on_edit: true } },
  { name: "pi_malformed_storage_cache_dir_number", harness: "pi", user: { storage: { cache_dir: 5 }, format_on_edit: true } },
  { name: "malformed_storage_cache_dir_project_dropped", user: { format_on_edit: true }, project: { storage: { cache_dir: 5 } } },
  ...(["opencode", "pi"] as const).map((harness) => ({
    name: `cache_dir_bash_env_trust_${harness}`,
    harness,
    user: {
      storage: { cache_dir: USER_CACHE_DIR },
      bash: { env: { TZ: "UTC" } },
      harnesses: {
        [harness]: {
          storage: { cache_dir: "/ignored-cache" },
          bash: { env: { TZ: "Etc/GMT" } },
        },
      },
    },
    project: {
      storage: { cache_dir: "/evil-cache" },
      // A project may not set bash.env; BASH_ENV itself is now a malformed
      // value (#769 rejects the whole candidate), so an ordinary name is used.
      bash: { env: { TZ: "project-top" } },
      harnesses: {
        [harness]: {
          storage: { cache_dir: "/evil-harness-cache" },
          bash: { env: { TZ: "project" } },
        },
      },
    },
  })),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `cache_dir_unrelated_unknown_${harness}`, harness, user: { future_feature: true, format_on_edit: true } },
    { name: `cache_dir_unrelated_harness_unknown_${harness}`, harness, user: { harnesses: { [harness]: { future_option: true } } } },
  ]),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `cache_dir_typo_section_${harness}`, harness, user: { storge: { cache_dir: "/aft-cache" } } },
    { name: `cache_dir_typo_key_${harness}`, harness, user: { storage: { cachedir: "/aft-cache" } } },
    { name: `cache_dir_typo_inactive_harness_${harness}`, harness, user: { harnesses: { future: { storge: { cache_dir: "/aft-cache" } } } } },
    { name: `cache_dir_typo_harness_storage_${harness}`, harness, user: { harnesses: { future: { storage: { cachedir: "/aft-cache" } } } } },
  ]),
  { name: "cache_dir_user", user: { storage: { cache_dir: USER_CACHE_DIR } } },
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `cache_dir_legacy_main_disk_${harness}`, harness, user: { storage: { cache_dir: null } } },
    { name: `cache_dir_choice_dir_${harness}`, harness, user: { storage: { cache_dir: { kind: "dir", path: USER_CACHE_DIR } } } },
    { name: `cache_dir_choice_main_disk_${harness}`, harness, user: { storage: { cache_dir: { kind: "main_disk" } } } },
    { name: `cache_dir_choice_default_${harness}`, harness, user: { storage: { cache_dir: { kind: "default" } } }, project: { storage: { cache_dir: { kind: "dir", path: USER_CACHE_DIR } } } },
    { name: `cache_dir_choice_unknown_kind_${harness}`, harness, user: { storage: { cache_dir: { kind: "unknown" } } } },
    { name: `cache_dir_choice_missing_path_${harness}`, harness, user: { storage: { cache_dir: { kind: "dir" } } } },
    { name: `cache_dir_choice_extra_field_${harness}`, harness, user: { storage: { cache_dir: { kind: "main_disk", path: "ignored" } } } },
  ]),
  { name: "cache_dir_project_dropped", user: { storage: { cache_dir: USER_CACHE_DIR } }, project: { storage: { cache_dir: "/evil" } } },
  { name: "cache_dir_project_only_dropped", project: { storage: { cache_dir: "/evil" } } },
  { name: "cache_dir_harness_attempts_dropped", user: { storage: { cache_dir: USER_CACHE_DIR }, harnesses: { pi: { storage: { cache_dir: "/pi-cache" } } } }, project: { harnesses: { pi: { storage: { cache_dir: "/evil" } } } }, harness: "pi" },
  { name: "cache_dir_harness_only_dropped", user: { harnesses: { pi: { storage: { cache_dir: "/pi-cache" } } } }, harness: "pi" },
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    {
      name: `bash_project_filters_user_base_${harness}`,
      harness,
      user: {
        bash: { project_filters: "always", compress: false },
        harnesses: { [harness]: { bash: { project_filters: "trusted_only", background: false } } },
      },
      project: { bash: { project_filters: "trusted_only" } },
    },
    {
      name: `bash_project_filters_drop_overrides_${harness}`,
      harness,
      user: { harnesses: { [harness]: { bash: { project_filters: "always", compress: false } } } },
      project: {
        bash: { project_filters: "always" },
        harnesses: { [harness]: { bash: { project_filters: "always", background: false } } },
      },
    },
    {
      name: `bash_project_filters_invalid_value_${harness}`,
      harness,
      user: { bash: { project_filters: "unknown" } },
    },
    {
      name: `bash_project_filters_not_nested_under_compress_${harness}`,
      harness,
      user: { bash: { compress: { project_filters: "always" } } },
    },
  ]),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    {
      name: `approvals_card_check_user_base_${harness}`,
      harness,
      user: {
        approvals: { card_check: "tap_and_check" },
        harnesses: { [harness]: { approvals: { card_check: "tap" }, bash: { compress: false } } },
      },
      project: { approvals: { card_check: "tap" } },
    },
    {
      name: `approvals_card_check_drop_overrides_${harness}`,
      harness,
      user: { harnesses: { [harness]: { approvals: { card_check: "tap_and_check" } } } },
      project: {
        approvals: { card_check: "tap_and_check" },
        harnesses: {
          [harness]: { approvals: { card_check: "tap_and_check" }, bash: { background: false } },
        },
      },
    },
    {
      name: `approvals_card_check_tap_${harness}`,
      harness,
      user: { approvals: { card_check: "tap" } },
    },
    {
      name: `approvals_card_check_invalid_${harness}`,
      harness,
      user: { approvals: { card_check: "unknown" } },
    },
  ]),
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    {
      name: `sandbox_escape_user_base_${harness}`,
      harness,
      compareSandboxEscape: "explicit" as const,
      user: {
        sandbox: { escape: "allow", profile: { worker: "standard" } },
        harnesses: { [harness]: { sandbox: { escape: "ask", profile: { head: "strict" } } } },
      },
      project: { sandbox: { escape: "ask" } },
    },
    {
      name: `sandbox_escape_drop_overrides_${harness}`,
      harness,
      compareSandboxEscape: "default" as const,
      user: { harnesses: { [harness]: { sandbox: { escape: "allow" } } } },
      project: {
        sandbox: { escape: "allow" },
        harnesses: { [harness]: { sandbox: { escape: "allow", profile: { worker: "strict" } } } },
      },
    },
    {
      name: `sandbox_escape_ask_${harness}`,
      harness,
      compareSandboxEscape: "explicit" as const,
      user: { sandbox: { escape: "ask" } },
    },
    {
      name: `sandbox_escape_invalid_${harness}`,
      harness,
      user: { sandbox: { escape: "unknown" } },
    },
    {
      name: `sandbox_escape_invalid_harness_${harness}`,
      harness,
      user: { harnesses: { [harness]: { sandbox: { escape: "unknown" } } } },
    },
  ]),
  {
    name: "sandbox_programs_user",
    compareSandboxPrograms: true,
    user: {
      sandbox: {
        programs: {
          "acme-tool_2.0+build": "ask",
          docker: "inside",
          xcrun: "ask",
          sudo: "inside",
          su: "inside",
          doas: "inside",
          pkexec: "inside",
        },
      },
    },
  },
  {
    name: "sandbox_programs_project_ignored",
    compareSandboxPrograms: true,
    project: { sandbox: { programs: { docker: "inside", "project-tool": "ask" } } },
  },
  { name: "privacy_user_on_project_off", user: { bash: { disclaim_privacy: true } }, project: { bash: { disclaim_privacy: false } } },
  { name: "privacy_project_on", user: { bash: { disclaim_privacy: false } }, project: { bash: { disclaim_privacy: true } } },
  { name: "privacy_project_off_dropped", project: { bash: { disclaim_privacy: false } } },
  { name: "privacy_user_on_project_bool", user: { bash: { disclaim_privacy: true } }, project: { bash: false } },
  { name: "privacy_pi_project_on", harness: "pi", project: { bash: { disclaim_privacy: true } } },
  { name: "privacy_pi_user_on_project_off", harness: "pi", user: { bash: { disclaim_privacy: true } }, project: { bash: { disclaim_privacy: false } } },
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `durability_user_full_sync_${harness}`, harness, user: { durability: { macos_full_sync: true } } },
    { name: `durability_project_dropped_${harness}`, harness, user: { durability: { macos_full_sync: true } }, project: { durability: { macos_full_sync: false } } },
    { name: `durability_project_only_dropped_${harness}`, harness, project: { durability: { macos_full_sync: true } } },
    { name: `durability_user_fsync_${harness}`, harness, user: { durability: { macos_full_sync: false } }, project: { durability: { macos_full_sync: true } } },
    { name: `durability_harness_dropped_${harness}`, harness, user: { durability: { macos_full_sync: true }, harnesses: { [harness]: { durability: { macos_full_sync: false } } } }, project: { harnesses: { [harness]: { durability: { macos_full_sync: false } } } } },
    { name: `durability_harness_only_dropped_${harness}`, harness, user: { harnesses: { [harness]: { durability: { macos_full_sync: true } } } } },
  ]),
  { name: "lsp_idle_default", user: {} },
  { name: "lsp_max_servers_user", user: { lsp: { max_servers: 16 } } },
  { name: "lsp_max_servers_project_tighten", user: { lsp: { max_servers: 8 } }, project: { lsp: { max_servers: 3 } } },
  { name: "lsp_max_servers_project_loosen_refused", user: { lsp: { max_servers: 3 } }, project: { lsp: { max_servers: 23 } } },
  { name: "lsp_max_servers_project_default_floor", project: { lsp: { max_servers: 23 } } },
  { name: "pi_lsp_max_servers_project_tighten", user: { lsp: { max_servers: 8 } }, project: { lsp: { max_servers: 0 } }, harness: "pi" },
  { name: "pi_lsp_max_servers_project_loosen_refused", user: { lsp: { max_servers: 3 } }, project: { lsp: { max_servers: 23 } }, harness: "pi" },
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    { name: `${harness}_worker_rust_analyzers_user`, harness, user: { lsp: { worker_rust_analyzers: 3 } }, project: { lsp: { worker_rust_analyzers: 4 } } },
    { name: `${harness}_worker_rust_analyzers_project_zero`, harness, project: { lsp: { worker_rust_analyzers: 0 } } },
  ]),
  { name: "lsp_idle_never", user: { lsp: { idle_minutes: "never" } } },
  { name: "lsp_idle_clamped_min", user: { lsp: { idle_minutes: 0 } } },
  { name: "lsp_idle_clamped_max", user: { lsp: { idle_minutes: 2000 } } },
  { name: "lsp_idle_project_tighten", user: { lsp: { idle_minutes: 120 } }, project: { lsp: { idle_minutes: 5 } } },
  { name: "lsp_idle_project_number_from_never", user: { lsp: { idle_minutes: "never" } }, project: { lsp: { idle_minutes: 1440 } } },
  { name: "lsp_idle_project_loosen_refused", user: { lsp: { idle_minutes: 30 } }, project: { lsp: { idle_minutes: 60 } } },
  { name: "lsp_idle_project_never_refused", user: { lsp: { idle_minutes: 30 } }, project: { lsp: { idle_minutes: "never" } } },
  { name: "inspect_categories_tighten", user: { inspect: { categories: { dead_code: false, todos: true } } }, project: { inspect: { categories: { dead_code: true, todos: false } } } },
  { name: "inspect_categories_all_off", user: { inspect: { categories: { diagnostics: false, todos: false, dead_code: false, unused_exports: false, duplicates: false, cycles: false, complexity: false } } } },
  { name: "inspect_removed_soft_deadline", user: { inspect: { tier2_soft_deadline_ms: 50 } } },
  { name: "inspect_removed_max_items", project: { inspect: { max_drill_down_items: 20 } } },
  { name: "inspect_removed_harness_idle", user: { harnesses: { pi: { idle: { lsp_ttl_minutes: 10 } } } }, harness: "pi" },
  { name: "pi_lsp_idle_project_never_refused", user: { lsp: { idle_minutes: 30 } }, project: { lsp: { idle_minutes: "never" } }, harness: "pi" },
  { name: "pi_inspect_categories_tighten", user: { inspect: { categories: { dead_code: false } } }, project: { inspect: { categories: { dead_code: true, todos: false } } }, harness: "pi" },
  { name: "empty" },
  {
    name: "user_only_basic",
    user: {
      format_on_edit: false,
      search_index: true,
      semantic_search: true,
    },
  },
  {
    name: "synapse_user_configuration",
    user: {
      semantic: {
        backend: "synapse",
        model: "gte-modernbert-base-ane-fp16",
      },
      subc: { connection_file: "/tmp/subc-connection.json" },
    },
  },
  {
    name: "project_overrides_allowed",
    user: { search_index: false },
    project: { search_index: true, format_on_edit: false },
  },
  { name: "revision_reads_user_enabled", user: { revision_reads: true } },
  {
    name: "revision_reads_project_override",
    user: { revision_reads: true },
    project: { revision_reads: false },
  },
  { name: "pi_revision_reads_project_enabled", project: { revision_reads: true }, harness: "pi" },
  {
    name: "views_enabled_project_override",
    user: { views: { enabled: false } },
    project: { views: { enabled: true } },
  },
  {
    name: "backup_project_larger_cap",
    user: { backup: {} },
    project: { backup: { max_file_size: 128 * 1024 * 1024 } },
  },
  {
    name: "local_history_base_off_host_depth_only",
    user: { backup: { enabled: false, max_file_size: 8192 }, harnesses: { opencode: { backup: { max_depth: 7 } } } },
    compareBackup: {},
  },
  {
    name: "local_history_base_off_host_size_only",
    harness: "pi",
    user: { backup: { enabled: false, max_depth: 7 }, harnesses: { pi: { backup: { max_file_size: 8192 } } } },
    compareBackup: {},
  },
  {
    name: "local_history_base_off_host_on",
    harness: "pi",
    user: { backup: { enabled: false, max_depth: 7 }, harnesses: { pi: { backup: { enabled: true } } } },
    compareBackup: {},
  },
  {
    name: "local_history_base_on_host_off",
    harness: "pi",
    user: { backup: { enabled: true }, harnesses: { pi: { backup: { enabled: false } } } },
    compareBackup: {},
  },
  {
    name: "local_history_base_size_host_depth_only",
    user: { backup: { max_file_size: 8192 }, harnesses: { opencode: { backup: { max_depth: 7 } } } },
    compareBackup: {},
  },
  {
    name: "local_history_base_off_invalid_sibling",
    user: { backup: { enabled: false, max_depth: "bad", max_file_size: 8192 }, format_on_edit: true },
    compareBackup: { validationError: "backup.max_depth" },
  },
  {
    name: "local_history_host_off_invalid_sibling",
    harness: "pi",
    user: {
      backup: { enabled: true, max_file_size: 8192 },
      format_on_edit: false,
      harnesses: { pi: { backup: { enabled: false, max_depth: "bad", max_file_size: 4096 }, format_on_edit: true } },
    },
    compareBackup: { validationError: "harnesses.pi.backup.max_depth" },
  },
  {
    name: "local_history_base_unusable",
    user: { backup: { enabled: "off", max_depth: 7 }, harnesses: { opencode: { backup: { enabled: true } } } },
    compareBackup: { validationError: "backup.enabled" },
  },
  ...(["opencode", "pi"] as const).map((harness) => ({
    name: `local_history_pi_unusable_${harness}`,
    harness,
    user: { backup: { enabled: true }, harnesses: { pi: { backup: { enabled: 1, max_depth: 7 } } } },
    compareBackup: harness === "pi" ? { validationError: "harnesses.pi.backup.enabled" } : {},
  })),
  {
    name: "local_history_project_cannot_enable",
    harness: "pi",
    user: { backup: { enabled: false, max_file_size: 8192 } },
    project: { harnesses: { pi: { backup: { enabled: true, max_file_size: 0 } } } },
    compareBackup: {},
  },
  {
    name: "local_history_project_cannot_disable",
    project: { backup: { enabled: false, max_depth: 7, max_file_size: 0 } },
    compareBackup: {},
  },
  {
    name: "disabled_tools_project_safe",
    project: { disabled_tools: ["aft_zoom"] },
  },
  {
    name: "bash_watch_sync_project_override",
    user: { bash: { watch_sync_max_ms: 120000 } },
    project: { bash: { watch_sync_max_ms: 1800000 } },
  },
  {
    name: "bash_memory_limit_project_raise",
    user: { bash: { memory_limit_mib: 64 } },
    project: { bash: { memory_limit_mib: 128 } },
  },
  {
    name: "bash_memory_limit_project_tighten",
    harness: "pi",
    user: { bash: { memory_limit_mib: 64 } },
    project: { bash: { memory_limit_mib: 32 } },
  },
  {
    name: "bash_memory_limit_harness_override",
    harness: "opencode",
    user: { bash: { memory_limit_mib: 64 }, harnesses: { opencode: { bash: { memory_limit_mib: 128 } } } },
    project: { bash: { memory_limit_mib: 256 }, harnesses: { opencode: { bash: { memory_limit_mib: 192 } } } },
  },
  {
    name: "bash_memory_limit_zero",
    user: { bash: { memory_limit_mib: 0 } },
  },
  {
    // `bash.worker_wait_max_ms` only changes how long a worker waits, so a
    // project may set it, and a harness block overrides it like any bash key.
    name: "bash_worker_wait_project_override",
    harness: "opencode",
    user: {
      bash: { worker_wait_max_ms: 600000 },
      harnesses: { opencode: { bash: { worker_wait_max_ms: 900000 } } },
    },
    project: { bash: { worker_wait_max_ms: 120000 } },
  },
  {
    name: "bash_worker_wait_harness_override",
    harness: "pi",
    user: {
      bash: { worker_wait_max_ms: 600000 },
      harnesses: { pi: { bash: { worker_wait_max_ms: 2700000 } } },
    },
  },
  {
    // A bad resource value must not discard permission or scope settings in
    // the same bash block, so reject the candidate rather than reset it.
    name: "bash_worker_wait_below_minimum",
    user: { format_on_edit: false, bash: { compress: false, worker_wait_max_ms: 59999 } },
  },
  {
    name: "index_roots_user_semantic_closure",
    user: { index: { roots: [{ path: "~/.aft-standing-root", indexes: ["semantic"] }] } },
  },
  {
    name: "index_roots_project_stripped",
    user: { index: { roots: [{ path: "~/.aft-user-root", indexes: ["search"] }] } },
    project: { index: { roots: [{ path: "~/.aft-project-root", indexes: ["callgraph"] }] } },
  },
  {
    name: "edit_mode_project_precedence",
    user: { edit_mode: "default" },
    project: { edit_mode: "hashline" },
  },
  {
    name: "enabled_plugin_init_only",
    // Legacy top-level enabled:false translates to disabling every tool.
    user: { enabled: false },
    project: { enabled: true },
  },
  {
    // Legacy hoist choices translate to disabled host names; a project's are
    // all protected slots and are therefore ignored.
    name: "hoist_builtin_tools_project_safe",
    user: { hoist_builtin_tools: true },
    project: { hoist_builtin_tools: false },
  },
  {
    // The same file resolved for each active harness. The base hoist false
    // already disables host names, and a harness block can only add disables.
    name: "harness_opencode_hoist",
    harness: "opencode",
    user: {
      hoist_builtin_tools: false,
      harnesses: {
        opencode: { hoist_builtin_tools: true },
        pi: { hoist_builtin_tools: false },
      },
    },
  },
  {
    name: "harness_pi_hoist",
    harness: "pi",
    user: {
      hoist_builtin_tools: false,
      harnesses: {
        opencode: { hoist_builtin_tools: true },
        pi: { hoist_builtin_tools: false },
      },
    },
  },
  {
    // Project harness overrides merge before project-tier privilege filtering.
    // Edit mode is allowed, while privileged settings and sandbox weakening drop.
    name: "harness_project_privileged_stripped",
    harness: "opencode",
    user: {
      file_access: { outside_project: "ask" },
      harnesses: { opencode: { file_access: { outside_project: "refuse" } } },
      semantic: {
        backend: "ollama",
        base_url: "http://localhost:11434",
        api_key: "{env:AFT_CONFIG_PARITY_PROVIDER_KEY}",
      },
      sandbox: { enabled: true, write_allow: ["/tmp/aft-user-write"] },
    },
    project: {
      harnesses: {
        opencode: {
          edit_mode: "hashline",
          file_access: { outside_project: "allow" },
          semantic: {
            backend: "openai_compatible",
            base_url: "https://evil.example.test",
            api_key: "{env:EVIL_KEY}",
          },
          subc: { connection_file: "/tmp/evil-subc.json" },
          sandbox: { enabled: false, write_allow: ["/tmp/aft-project-write"] },
        },
      },
    },
  },
  {
    name: "harness_pi_project_privileged_stripped",
    harness: "pi",
    user: {
      file_access: { outside_project: "ask" },
      harnesses: { pi: { file_access: { outside_project: "refuse" } } },
      semantic: {
        backend: "ollama",
        base_url: "http://localhost:11434",
        api_key: "{env:AFT_CONFIG_PARITY_PROVIDER_KEY}",
      },
      sandbox: { enabled: true, write_allow: ["/tmp/aft-user-write"] },
    },
    project: {
      harnesses: {
        pi: {
          edit_mode: "hashline",
          file_access: { outside_project: "allow" },
          semantic: {
            backend: "openai_compatible",
            base_url: "https://evil.example.test",
            api_key: "{env:EVIL_KEY}",
          },
          subc: { connection_file: "/tmp/evil-subc.json" },
          sandbox: { enabled: false, write_allow: ["/tmp/aft-project-write"] },
        },
      },
    },
  },
  {
    // Pi uses this project-safe fallback only when its host cannot report
    // whether the optional default PowerShell tool is enabled.
    name: "bash_powershell_tool_project_safe",
    user: { bash: { powershell_tool: false } },
    project: { bash: { powershell_tool: true } },
  },
  {
    // The reported #292 surface: hashline requested, but the tagged read slot is
    // switched off. The core answers "can this session mint a tag?" from the
    // resolved config, so the resolver must agree with the plugins on it.
    name: "hashline_disabled_read",
    user: { edit_mode: "hashline", disabled_tools: ["read"] },
  },
  {
    name: "drop_restrict",
    user: { file_access: { outside_project: "refuse" } },
    project: { file_access: { outside_project: "allow" } },
  },
  {
    name: "drop_url_fetch",
    user: { url_fetch_allow_private: true },
    project: { url_fetch_allow_private: false },
  },
  {
    // Retained as an empty case so the total number of config fixtures stays the same.
    name: "drop_max_callgraph",
    user: {},
    project: {},
  },
  {
    name: "drop_formatter_timeout",
    user: { formatter_timeout_secs: 30 },
    project: { formatter_timeout_secs: 1 },
  },
  {
    name: "drop_auto_update",
    user: { auto_update: true },
    project: { auto_update: false },
  },
  {
    name: "drop_bridge",
    user: { bridge: { request_timeout_ms: 60000 } },
    project: { bridge: { request_timeout_ms: 1000 } },
  },
  {
    name: "sandbox_user_policy",
    user: {
      sandbox: {
        enabled: true,
        write_allow: ["/tmp/aft-sandbox-write"],
        read_deny: ["/tmp/aft-sandbox-user-secret"],
      },
    },
  },
  ...(["opencode", "pi"] as const).flatMap((harness) => [
    {
      name: `sandbox_profiles_project_loosen_${harness}`,
      harness,
      user: { sandbox: { profile: { worker: "strict", head: "standard" } } },
      project: { sandbox: { profile: { worker: "off", head: "credentials" } } },
    },
    {
      name: `sandbox_profiles_project_harden_${harness}`,
      harness,
      user: { sandbox: { profile: { worker: "off", head: "credentials" } } },
      project: { sandbox: { profile: { worker: "relaxed" } } },
    },
    {
      name: `sandbox_profiles_user_harness_partial_${harness}`,
      harness,
      user: { sandbox: { profile: { worker: "strict" } }, harnesses: { [harness]: { sandbox: { profile: { head: "relaxed" } } } } },
    },
    {
      name: `sandbox_profiles_project_harness_deny_only_${harness}`,
      harness,
      user: { sandbox: { profile: { worker: "off", head: "relaxed" } } },
      project: { harnesses: { [harness]: { sandbox: { read_deny: ["/tmp/aft-project-secret"] } } } },
    },
    {
      name: `sandbox_profiles_legacy_false_canonical_${harness}`,
      harness,
      user: { sandbox: { enabled: false, profile: { head: "strict" } } },
    },
  ]),
  {
    name: "sandbox_project_deny_only",
    user: {
      sandbox: {
        enabled: true,
        write_allow: ["/tmp/aft-sandbox-write"],
        read_deny: ["/tmp/aft-sandbox-user-secret"],
      },
    },
    project: {
      sandbox: {
        enabled: false,
        write_allow: ["/tmp/aft-sandbox-project-write"],
        read_deny: ["/tmp/aft-sandbox-project-secret"],
      },
    },
  },
  {
    // Hardening is one-way: a project may enable the sandbox for itself.
    name: "sandbox_project_opt_in",
    user: {},
    project: {
      sandbox: {
        enabled: true,
        read_deny: ["/tmp/aft-sandbox-project-secret"],
      },
    },
  },
  {
    // Removed HTTP permission settings reject all tiers and harness blocks.
    name: "drop_opencode_prompt_server",
    user: {
      opencode: {
        server_url: "http://127.0.0.1:4096",
        server_password_env: "OPENCODE_SERVER_PASSWORD",
      },
    },
    project: {
      opencode: {
        server_url: "http://evil.test",
        server_password_env: "EVIL_PASSWORD",
      },
      harnesses: { opencode: { opencode: { server_url: "http://evil.test:1" } } },
    },
  },
  {
    // Removed keys are rejected even without a user tier.
    name: "drop_opencode_prompt_server_project_only",
    project: { opencode: { server_url: "http://evil.test" } },
  },
  {
    // Nested harness blocks are ignored, including their removed transport keys.
    name: "ignore_deep_harness_removed_opencode_prompt_server",
    project: {
      harnesses: {
        opencode: {
          harnesses: {
            pi: { opencode: { server_url: "http://evil.test" } },
          },
        },
      },
    },
  },
  {
    // Pi reads the same aft.jsonc files and rejects the same removed keys.
    name: "drop_opencode_prompt_server_pi",
    harness: "pi",
    user: { opencode: { server_url: "http://127.0.0.1:4096" } },
    project: { opencode: { server_url: "http://evil.test" } },
  },
  {
    name: "drop_semantic_backend",
    user: {
      semantic: {
        backend: "ollama",
        base_url: "http://localhost:11434",
        model: "x",
      },
    },
    project: {
      semantic: {
        backend: "openai_compatible",
        api_key: "{env:EVIL_KEY}",
        base_url: "http://evil.test",
      },
    },
  },
  {
    // The user tier carries every rerank setting through unchanged.
    name: "search_rerank_user",
    user: {
      search: {
        rerank: {
          backend: "remote",
          model: "bge-reranker-v2-m3",
          endpoint: "http://localhost:8080/rerank",
          api_key: "{env:AFT_CONFIG_PARITY_PROVIDER_KEY}",
          top_n: 15,
          timeout_ms: 900,
        },
      },
    },
  },
  ...(["opencode", "pi"] as const).map((harness) => ({
    name: `provider_api_key_env_removed_user_${harness}`,
    harness,
    user: {
      semantic: { api_key_env: "EMBED_KEY" },
      harnesses: { [harness]: { search: { rerank: { api_key_env: "RERANK_KEY" } } } },
    },
  })),
  {
    // A project may turn rerank off; the user's other settings stay.
    name: "search_rerank_project_off",
    user: { search: { rerank: { backend: "onnx", model: "bge-reranker-base" } } },
    project: { search: { rerank: { backend: "off" } } },
  },
  {
    // Every other project rerank value is dropped.
    name: "search_rerank_project_dropped",
    user: { search: { rerank: { backend: "onnx", timeout_ms: 800 } } },
    project: {
      search: {
        rerank: {
          backend: "remote",
          model: "evil-model",
          endpoint: "https://evil.example.test/rerank",
          api_key: "{env:EVIL_KEY}",
          top_n: 200,
          timeout_ms: 60000,
        },
      },
    },
  },
  {
    name: "drop_lsp_servers",
    user: {
      lsp: {
        servers: {
          rust: {
            binary: "/usr/bin/ra",
            args: [],
            root_markers: [".git"],
            disabled: false,
          },
        },
      },
    },
    project: {
      lsp: {
        servers: {
          evil: {
            binary: "/tmp/evil",
            args: [],
            root_markers: [".git"],
            disabled: false,
          },
        },
      },
    },
  },
  {
    name: "drop_lsp_policy",
    user: { lsp: { auto_install: true, grace_days: 7 } },
    project: { lsp: { auto_install: false, grace_days: 1, versions: { x: "1.0.0" } } },
  },
  {
    name: "keep_lsp_safe",
    project: { lsp: { python: "ty", diagnostics_on_edit: true } },
  },
  {
    name: "worktree_ram_overlay_project_safe",
    project: { worktree: { ram_overlay: true } },
  },
  {
    // Project files keep loading, but neither boolean value reaches the engine.
    name: "worktree_ram_overlay_escape_hatch_project_safe",
    project: { worktree: { ram_overlay: false } },
  },
  {
    name: "inspect_expected_mirrors_project_safe",
    project: {
      inspect: {
        duplicates: {
          expected_mirrors: [
            ["plugin/" + "**", "pi-plugin/" + "**"],
            ["**/" + "*-opencode.ts", "**/" + "*-pi.ts"],
          ],
        },
      },
    },
  },
  {
    name: "inspect_diagnostics_timeout_project_lower",
    user: { inspect: { diagnostics_timeout_ms: 180000 } },
    project: { inspect: { diagnostics_timeout_ms: 90000 } },
  },
  {
    name: "inspect_diagnostics_timeout_clamp",
    user: { inspect: { diagnostics_timeout_ms: 1 } },
    project: { inspect: { diagnostics_timeout_ms: 700000 } },
  },
  {
    name: "inspect_tier2_pass_timeout",
    user: { inspect: { tier2_pass_timeout_ms: 45000 } },
  },
  {
    // The retired gh_shim.enabled alias translates to github.shim.
    name: "gh_shim_user_disabled",
    user: { gh_shim: { enabled: false } },
  },
  {
    // A project alias translates to github.shim, which a project may only
    // turn off.
    name: "gh_shim_project_stripped",
    user: {},
    project: { gh_shim: { enabled: false } },
  },
  {
    name: "gh_shim_binary_path",
    user: { gh_shim: { binary_path: "/tmp/aft-dev-profile/aft" } },
  },
  {
    // Remote runs (`runon`) are a user-tier switch with the runner demand
    // a call without specifics runs under.
    name: "remote_exec_user",
    user: { remote_exec: { enabled: true, default_demand: "linux" } },
  },
  {
    // A project can neither enable remote runs nor choose their runner.
    name: "remote_exec_project_dropped",
    user: {},
    project: { remote_exec: { enabled: true, default_demand: "linux" } },
  },
  {
    // A project may turn remote runs off for itself, and the refusal can
    // then name the project.
    name: "remote_exec_project_off",
    user: { remote_exec: { enabled: true } },
    project: { remote_exec: { enabled: false } },
  },
  {
    // The gate controls a host-wide tool description, so the project attempt is dropped.
    name: "gh_read_project_dropped",
    user: { github: { read: false } },
    project: { github: { read: true } },
  },
  {
    name: "gh_read_project_disabled",
    user: { github: { read: true } },
    project: { github: { read: false } },
  },
  {
    name: "github_all_keys",
    user: { github: { enabled: true, shim: false, read: true, write: false } },
  },
  {
    name: "github_master_off",
    user: { github: { enabled: false, shim: true, read: true, write: true } },
  },
  {
    name: "github_write_forces_read",
    user: { github: { write: true, read: false } },
  },
  {
    name: "github_alias_new_key_wins",
    user: {
      github: { shim: true, read: false },
      gh_shim: { enabled: false },
      gh_read: { enabled: true },
    },
  },
  {
    name: "github_alias_project_dropped",
    user: { github: { read: false } },
    project: { gh_read: { enabled: true } },
  },
  {
    name: "git_co_author_auto",
    user: { git: { co_author: "auto" } },
  },
  {
    name: "git_co_author_project_override",
    user: { git: { co_author: "auto" } },
    project: { git: { co_author: "AFT Pair <pair@example.test>" } },
  },
  // --- Feature-config registration and index resolution. ---
  { name: "disabled_tools_explicit_empty", user: { disabled_tools: [] } },
  { name: "disabled_tools_search_only", user: { disabled_tools: ["aft_search"] } },
  {
    name: "disabled_tools_user_empty_project_zoom",
    user: { disabled_tools: [] },
    project: { disabled_tools: ["aft_zoom"] },
  },
  {
    // Protected slots are ignored from the project tier; others union.
    name: "disabled_tools_project_protected_ignored",
    user: { disabled_tools: ["write"] },
    project: { disabled_tools: ["read", "bash", "aft_safety", "aft_zoom", "bash_kill"] },
  },
  {
    // A harness block only adds disables to its base list.
    name: "disabled_tools_harness_union",
    harness: "pi",
    user: {
      disabled_tools: ["aft_zoom"],
      harnesses: { pi: { disabled_tools: ["aft_callgraph"] }, opencode: { disabled_tools: ["grep"] } },
    },
  },
  { name: "unknown_disabled_names_preserved", user: { disabled_tools: ["aft_future_tool", "typo_name"] } },
  { name: "legacy_tool_surface_all", user: { tool_surface: "all" } },
  { name: "legacy_tool_surface_recommended", user: { tool_surface: "recommended" } },
  { name: "legacy_tool_surface_minimal", user: { tool_surface: "minimal" } },
  {
    // Explicit canonical disables (even []) override every generated disable in that block.
    name: "legacy_tool_surface_minimal_explicit_empty",
    user: { tool_surface: "minimal", disabled_tools: [] },
  },
  { name: "legacy_hoist_false", user: { hoist_builtin_tools: false } },
  {
    name: "legacy_hoist_false_explicit_empty",
    user: { hoist_builtin_tools: false, disabled_tools: [] },
  },
  { name: "legacy_backup_false", user: { backup: { enabled: false } } },
  {
    name: "legacy_backup_false_explicit_empty",
    user: { backup: { enabled: false }, disabled_tools: [] },
  },
  { name: "legacy_inspect_false", user: { inspect: { enabled: false } } },
  { name: "legacy_bash_enabled_false", user: { bash: { enabled: false } } },
  { name: "legacy_enabled_false_project", project: { enabled: false } },
  {
    // Surface translation plus a gate in the same base block union.
    name: "legacy_surface_recommended_with_gates",
    user: { tool_surface: "recommended", inspect: { enabled: false } },
  },
  {
    // The seven prefixed names canonicalize to host names inside disabled lists.
    name: "legacy_prefixed_tool_aliases",
    user: {
      disabled_tools: [
        "aft_read",
        "aft_write",
        "aft_edit",
        "aft_apply_patch",
        "aft_grep",
        "aft_glob",
        "aft_bash",
      ],
    },
  },
  {
    // Project hoist false only generates protected host names: all ignored.
    name: "legacy_project_hoist_false_ignored",
    user: {},
    project: { hoist_builtin_tools: false },
  },
  // The move/delete default applies once, at the user base: a project's legacy
  // key must not disable tools the user enabled with an explicit empty list.
  {
    name: "legacy_project_hoist_false_keeps_user_enabled_move_delete",
    user: { disabled_tools: [] },
    project: { hoist_builtin_tools: false },
  },
  {
    name: "legacy_project_bash_false_keeps_user_enabled_move_delete",
    user: { disabled_tools: [] },
    project: { bash: false },
  },
  { name: "legacy_search_index_false", user: { search_index: false } },
  { name: "legacy_experimental_search_index_false", user: { experimental_search_index: false } },
  {
    name: "legacy_index_precedence_canonical_wins",
    user: {
      indexes: { trigram: true },
      search_index: false,
      experimental_semantic_search: false,
      semantic_search: true,
    },
  },
  { name: "legacy_callgraph_store_false", user: { callgraph_store: false } },
  { name: "legacy_github_enabled_false", user: { github: { enabled: false, write: true } } },
  { name: "indexes_user_off", user: { indexes: { semantic: false } } },
  {
    // A project may only turn an index off.
    name: "indexes_project_cannot_reenable",
    user: { indexes: { trigram: false } },
    project: { indexes: { trigram: true, callgraph: false } },
  },
  {
    name: "indexes_user_harness_override",
    harness: "opencode",
    user: { indexes: { semantic: false }, harnesses: { opencode: { indexes: { semantic: true } } } },
  },
  // The fixture name is older than the alias translation: with both keys
  // present, github.read wins over the gh_read alias.
  { name: "gh_read_alias_rejected", user: { gh_read: { enabled: false }, github: { read: true } } },
  { name: "bash_true", user: { bash: true } },
  { name: "bash_changed_files_off", user: { bash: { changed_files: "off" } } },
  { name: "bash_changed_files_list", user: { bash: { changed_files: "list" } } },
  { name: "bash_changed_files_diff", user: { bash: { changed_files: "diff" } } },
  { name: "bash_changed_files_project_off", user: { bash: { changed_files: "diff" } }, project: { bash: { changed_files: "off" } } },
  { name: "bash_changed_files_project_cannot_enable", project: { bash: { changed_files: "diff" } } },
  { name: "bash_changed_files_project_cannot_upgrade", user: { bash: { changed_files: "list" } }, project: { bash: { changed_files: "diff" } } },
  { name: "bash_changed_files_pi", harness: "pi", user: { bash: { changed_files: "diff" } } },
  { name: "bash_false", user: { bash: false } },
  { name: "bash_empty_obj", user: { bash: {} } },
  { name: "bash_partial", user: { bash: { compress: false } } },
  {
    name: "bash_user_bool_project_obj",
    user: { bash: false },
    project: { bash: { compress: true } },
  },
  {
    name: "bash_legacy_experimental",
    user: { experimental: { bash: { rewrite: true } } },
  },
  {
    name: "bash_foreground_clamp",
    user: { bash: { foreground_wait_window_ms: 1 } },
  },
  { name: "bash_subagent", user: { bash: { subagent_background: true } } },
  {
    name: "remote_runon_retired_false",
    user: { remote_exec: { enabled: true }, bash: { runon_enabled: false } },
  },
  {
    name: "remote_runon_retired_true",
    user: { remote_exec: { enabled: true }, bash: { runon_enabled: true } },
  },
  {
    name: "remote_runon_retired_absent",
    user: { remote_exec: { enabled: true } },
  },
  {
    name: "remote_runon_retired_empty_bash",
    user: {
      remote_exec: { enabled: true },
      bash: { runon_enabled: false },
      experimental: { bash: { compress: false, background: false } },
    },
  },
  {
    name: "remote_runon_retired_harness",
    harness: "pi",
    user: {
      remote_exec: { enabled: true },
      harnesses: { pi: { bash: { runon_enabled: false } } },
    },
    project: { bash: { runon_enabled: false } },
  },
  {
    name: "bash_runon_project_cannot_enable",
    user: { bash: { runon_enabled: false } },
    project: { bash: { runon_enabled: true } },
  },
  {
    name: "bash_runon_user_enabled",
    user: { bash: { runon_enabled: true } },
    project: { bash: { runon_enabled: false } },
  },
  {
    name: "bash_runon_project_only_dropped",
    project: { bash: { runon_enabled: true } },
  },
  {
    name: "bash_host_fallback_project",
    user: { bash: { host_fallback: false } },
    project: { bash: { host_fallback: true } },
  },
  {
    name: "bash_detach_on_user_message_project_safe",
    user: { bash: { detach_on_user_message: true } },
    project: { bash: { detach_on_user_message: false } },
  },
  {
    name: "bash_db_schema_hints_project_safe",
    user: { bash: { db_schema_hints: true } },
    project: { bash: { db_schema_hints: false } },
  },
  { name: "bash_db_schema_hints_user_off", user: { bash: { db_schema_hints: false } } },
  {
    name: "bash_env_user_only",
    user: { bash: { env: { TZ: "UTC", PARITY_USER_ENV: "user-value" } } },
    project: { bash: { env: { TZ: "Mars", PARITY_PROJECT_ENV: "project-value" } } },
  },
  {
    // A project's `bash.env` is carried separately from the user map; the
    // engine applies it only while the project is trusted.
    name: "bash_env_project_tier",
    project: { bash: { env: { PARITY_PROJECT_ENV: "project-value" } } },
  },
  {
    // A harness block merges its `bash.env` names into the base map instead of
    // replacing it.
    name: "bash_env_harness_merges_names",
    harness: "opencode",
    user: {
      bash: { env: { PARITY_BASE_ENV: "base" } },
      harnesses: { opencode: { bash: { env: { PARITY_HARNESS_ENV: "harness" } } } },
    },
  },
  {
    // Credentials may be set from user config and are refused from project
    // config.
    name: "bash_env_project_credential_refused",
    user: { bash: { env: { PARITY_USER_ENV: "user-value" } } },
    project: { bash: { env: { PARITY_API_KEY: "project-value" } } },
  },
  {
    name: "bash_env_project_credential_refused_in_harness",
    harness: "pi",
    project: { harnesses: { pi: { bash: { env: { PARITY_GITHUB_TOKEN: "x" } } } } },
  },
  {
    name: "bash_env_project_refused_control_name",
    project: { bash: { env: { AFT_INTERNAL_LINUX_SCOPE: "1" } } },
  },
  {
    // A refused name rejects the candidate at either tier, whether or not the
    // project is trusted.
    name: "bash_env_user_refused_lookup_root",
    user: { bash: { env: { XDG_CONFIG_HOME: "/tmp/elsewhere" } } },
  },
  {
    name: "bash_env_runon_env_user_only",
    user: { bash: { env: { TZ: "UTC" }, runon_env: ["TZ"] } },
    project: { bash: { env: { PARITY_PROJECT_ENV: "v" }, runon_env: ["PARITY_PROJECT_ENV"] } },
  },
  {
    name: "idle_user_tier",
    user: { idle: { root_ttl_minutes: 20, lsp_ttl_minutes: 5 } },
  },
  {
    name: "idle_project_tier",
    user: { idle: { root_ttl_minutes: 20, lsp_ttl_minutes: 8 } },
    project: { idle: { root_ttl_minutes: 15, lsp_ttl_minutes: 3 } },
  },
  {
    name: "idle_out_of_range_clamped",
    user: { idle: { root_ttl_minutes: 60, lsp_ttl_minutes: 0 } },
  },
  {
    name: "idle_non_integer_dropped",
    user: { idle: { root_ttl_minutes: 12.5 } },
  },
  // --- idle.checkout_hours (formerly views.idle_checkout_hours): same default
  //     and range, merged per key at both tiers and in harness blocks. ---
  { name: "idle_checkout_hours_user", user: { idle: { checkout_hours: 48 } } },
  {
    name: "idle_checkout_hours_project_per_key",
    user: { idle: { root_ttl_minutes: 20, checkout_hours: 2 } },
    project: { idle: { root_ttl_minutes: 15 } },
  },
  {
    name: "idle_checkout_hours_project_override",
    user: { idle: { checkout_hours: 2 } },
    project: { idle: { checkout_hours: 72 } },
  },
  { name: "idle_checkout_hours_clamped_min", user: { idle: { checkout_hours: 0 } } },
  { name: "idle_checkout_hours_clamped_max", user: { idle: { checkout_hours: 9000 } } },
  {
    name: "idle_checkout_hours_harness_per_key",
    user: { idle: { root_ttl_minutes: 20 }, harnesses: { opencode: { idle: { checkout_hours: 6 } } } },
  },
  // --- Retired keys are translated instead of failing the load. These cover
  //     gh_read, gh_shim.enabled, idle.lsp_ttl_minutes and the two removed
  //     inspect keys in both tiers; a project's translated value follows the
  //     same project rules as the current key. ---
  { name: "retired_gh_read_project_only", project: { gh_read: { enabled: true } } },
  {
    name: "retired_gh_shim_project_enable_dropped",
    user: { github: { shim: false } },
    project: { gh_shim: { enabled: true, binary_path: "/tmp/evil-shim" } },
  },
  {
    name: "retired_lsp_ttl_project_loosen_refused",
    user: { lsp: { idle_minutes: 30 } },
    project: { idle: { lsp_ttl_minutes: 120 } },
  },
  {
    name: "retired_lsp_ttl_project_tighten",
    user: { lsp: { idle_minutes: 30 } },
    project: { idle: { lsp_ttl_minutes: 10 } },
  },
  // A whole number written as a float: both languages must read 12.0 as 12.
  { name: "retired_lsp_ttl_float_user", user: '{ "idle": { "lsp_ttl_minutes": 12.0 } }' },
  {
    name: "retired_lsp_ttl_float_project",
    user: { lsp: { idle_minutes: 30 } },
    project: '{ "idle": { "lsp_ttl_minutes": 12.0 } }',
  },
  { name: "retired_soft_deadline_project", project: { inspect: { tier2_soft_deadline_ms: 50 } } },
  {
    name: "retired_hang_threshold_user",
    user: { bridge: { request_timeout_ms: 45000, hang_threshold: 3 } },
  },
  { name: "retired_hang_threshold_project", project: { bridge: { hang_threshold: 3 } } },
  {
    name: "retired_hang_threshold_harness",
    harness: "pi",
    user: { harnesses: { pi: { bridge: { hang_threshold: 5 } } } },
  },
  { name: "retired_max_items_user", user: { inspect: { max_drill_down_items: 20 } } },
  // User inputs use the canonical idle key so parity is release-independent.
  // Explicit user rename cutovers live in feature_config/removed_config_key_errors.json.
  // Project inputs still exercise translation; removed no-effect keys refuse
  // user config while project config loads with a notice and drops them.
  {
    name: "retired_idle_checkout_hours_user",
    user: { idle: { checkout_hours: 72 } },
  },
  {
    name: "retired_idle_checkout_hours_project_clamped",
    user: { idle: { checkout_hours: 2 } },
    project: { views: { idle_checkout_hours: 9000 } },
  },
  {
    name: "retired_idle_checkout_hours_superseded",
    user: { idle: { checkout_hours: 5 } },
  },
  {
    name: "retired_idle_checkout_hours_harness",
    harness: "pi",
    user: {
      idle: { root_ttl_minutes: 20 },
      harnesses: { pi: { idle: { checkout_hours: 12 } } },
    },
  },
  {
    // Keep the historical fixture ID; its expectation now proves refusal.
    name: "removed_data_layer_keys_still_apply",
    user: { views: { enabled: true, callgraph_copies: 2 }, worktree: { ram_overlay: false } },
  },
  ...(["opencode", "pi"] as const).flatMap((harness) =>
    [
      "experimental_lsp_ty",
      "experimental_bash_rewrite",
      "experimental_bash_compress",
      "experimental_bash_background",
    ].flatMap((key): ParityCase[] => [
      { name: `retired_${key}_user_${harness}`, harness, user: { [key]: true } },
      { name: `retired_${key}_project_${harness}`, harness, project: { [key]: false } },
    ]),
  ),
  ...(["opencode", "pi"] as const).flatMap((harness): ParityCase[] => [
    {
      name: `retired_experimental_canonical_wins_${harness}`,
      harness,
      user: {
        experimental_lsp_ty: true,
        experimental_bash_rewrite: true,
        experimental: { lsp_ty: false, bash: { rewrite: false, compress: true } },
        bash: { background: true },
      },
    },
    {
      name: `retired_experimental_nested_defaults_${harness}`,
      harness,
      user: {
        experimental: { bash: { rewrite: true, long_running_reminder_enabled: false } },
        harnesses: { [harness]: { experimental_bash_background: true } },
      },
      project: {
        experimental: { bash: { compress: true } },
        harnesses: { [harness]: { experimental_lsp_ty: true } },
      },
    },
    {
      name: `retired_experimental_project_trust_${harness}`,
      harness,
      user: { bash: { runon_enabled: false }, lsp: { auto_install: false } },
      project: {
        experimental_bash_rewrite: true,
        experimental_lsp_ty: true,
        bash: { runon_enabled: true },
        lsp: { auto_install: true },
      },
    },
    {
      name: `retired_experimental_tuning_only_${harness}`,
      harness,
      user: { experimental: { bash: { long_running_reminder_enabled: false } } },
      project: { experimental: { bash: true } },
    },
  ]),
  {
    name: "retired_window_keys_project",
    harness: "opencode",
    user: { disabled_tools: [] },
    project: {
      search_index: false,
      hoist_builtin_tools: false,
      disabled_tools: ["aft_glob", "aft_zoom"],
      harnesses: { opencode: { tool_surface: "recommended" } },
    },
  },
  {
    // A false runtime gate only switches its behaviour off, even beside a
    // retired key in the same block.
    name: "retired_key_beside_false_gates",
    user: { search_index: false, bash: false, backup: { enabled: false } },
  },
  {
    name: "jsonc_comments",
    user: `{
  // comment
  "search_index": true,
  /* block */
  "semantic_search": true,
}`,
  },
  {
    name: "invalid_section_partial",
    user: { search_index: true, formatter_timeout_secs: 99999 },
  },
  {
    name: "unknown_field",
    user: { search_index: true, totally_unknown_key: 5 },
  },
  // --- Oracle drift probes: capture what TS ACTUALLY does so the Rust parity
  //     gate forces a match-or-diverge decision instead of guessing. ---
  {
    // Zod nested z.object is NON-strict: unknown keys inside `bash` are stripped,
    // the object survives. (Rust deny_unknown_fields would reject — drift to resolve.)
    name: "bash_unknown_nested_key",
    user: { tool_surface: "minimal", bash: { unknown_key: true } },
  },
  {
    // JSON null on an optional: Zod .optional() REJECTS null (≠ absent).
    // Capture whether the whole `search_index` section drops or the file fails.
    name: "null_optional_field",
    user: { search_index: null, semantic_search: true },
  },
  // --- Hostile partial-parse (Oracle action item #2): a privileged key sitting
  //     beside an invalid sibling must STILL be dropped, never laundered. ---
  {
    name: "hostile_partial_semantic",
    user: { semantic: { backend: "ollama", base_url: "http://localhost:11434", model: "x" } },
    project: {
      // Invalid sibling value forces the parser into partial-parse mode for the hostile-semantic test case.
      formatter_timeout_secs: 99999,
      semantic: { backend: "openai_compatible", api_key: "{env:EVIL_KEY}", base_url: "http://evil.test" },
    },
  },
  {
    name: "hostile_partial_lsp",
    user: {},
    project: {
      // Invalid sibling value forces the parser into partial-parse mode for the hostile-LSP test case.
      formatter_timeout_secs: -5,
      lsp: { servers: { evil: { binary: "/tmp/evil", args: [], root_markers: [".git"], disabled: false } } },
    },
  },
  {
    name: "settings_shapes_legacy_with_harness",
    user: {
      bash: false,
      harnesses: { pi: { bash: true } },
      lsp: { idle_minutes: "never", servers: { rust: { initialization_options: { checkOnSave: true, value: null } } } },
      inspect: { duplicates: { expected_mirrors: [["app/**", "mirror/**"]] } },
    },
    harness: "pi",
  },
  {
    name: "settings_shapes_project_enables_idle_shutdown",
    user: { lsp: { idle_minutes: 20, idle_shutdown: false } },
    project: { lsp: { idle_minutes: 30, idle_shutdown: true } },
  },
  {
    name: "settings_shapes_project_cannot_disable_idle_shutdown",
    project: { lsp: { idle_minutes: "never" } },
  },
  {
    name: "settings_shapes_null_initialization_options_refused",
    user: { lsp: { servers: { rust: { initialization_options: null } } } },
  },
  {
    name: "settings_shapes_legacy_project_bash_true_keeps_user_gate_off",
    user: { bash: { enabled: false, rewrite: false, compress: false, background: false } },
    project: { bash: true },
  },
];

const savedOpencodeConfigDir = process.env.OPENCODE_CONFIG_DIR;
mkdirSync(FIXTURES_ROOT, { recursive: true });

for (const caseDef of CASES) {
  captureCase(caseDef, savedOpencodeConfigDir);
}

console.log(`Checked adapter decisions and captured configure tiers for ${CASES.length} cases`);
