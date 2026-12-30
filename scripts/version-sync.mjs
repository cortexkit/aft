#!/usr/bin/env node

/**
 * version-sync.mjs
 *
 * Synchronizes version across all AFT packages from a single source of truth.
 *
 * Usage:
 *   node scripts/version-sync.mjs 0.2.0           # set version to 0.2.0
 *   node scripts/version-sync.mjs --from-tag       # read from GITHUB_REF_NAME (e.g. v0.2.0)
 *   node scripts/version-sync.mjs 0.2.0 --dry-run  # preview changes without writing
 *
 * Updates the platform package manifests, bridge, OpenCode plugin, Pi plugin,
 * CLI, the publishable Cargo manifests, and the workspace versions in bun.lock.
 * Plugin optional dependencies and bridge dependency versions are synchronized
 * along with each package's version.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const root = join(__dirname, "..");

const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[\w.]+)?(?:\+[\w.]+)?$/;

const PLATFORM_DIRS = [
  "darwin-arm64",
  "darwin-x64",
  "linux-arm64",
  "linux-x64",
  "win32-arm64",
  "win32-x64",
];

function parseArgs(argv) {
  const args = argv.slice(2);
  let version = null;
  let fromTag = false;
  let dryRun = false;

  for (const arg of args) {
    if (arg === "--from-tag") {
      fromTag = true;
    } else if (arg === "--dry-run") {
      dryRun = true;
    } else if (!version && !arg.startsWith("-")) {
      version = arg;
    } else {
      console.error(`Unknown argument: ${arg}`);
      process.exit(1);
    }
  }

  if (fromTag) {
    const ref = process.env.GITHUB_REF_NAME;
    if (!ref) {
      console.error("--from-tag requires GITHUB_REF_NAME environment variable");
      process.exit(1);
    }
    // Strip leading 'v' from tag (e.g. v0.2.0 → 0.2.0)
    version = ref.replace(/^v/, "");
  }

  if (!version) {
    console.error(
      "Usage: version-sync.mjs <version> [--dry-run]\n" +
        "       version-sync.mjs --from-tag [--dry-run]",
    );
    process.exit(1);
  }

  if (!SEMVER_RE.test(version)) {
    console.error(`Invalid semver version: '${version}'`);
    process.exit(1);
  }

  return { version, dryRun };
}

function updateJsonFile(filePath, version, updates, dryRun) {
  const content = readFileSync(filePath, "utf-8");
  const pkg = JSON.parse(content);
  const changes = [];

  if (pkg.version !== version) {
    changes.push(`  version: ${pkg.version} → ${version}`);
    pkg.version = version;
  }

  // Update optionalDependencies versions if requested
  if (updates?.optionalDependencies && pkg.optionalDependencies) {
    for (const [dep, oldVer] of Object.entries(pkg.optionalDependencies)) {
      if (oldVer !== version) {
        changes.push(`  optionalDependencies["${dep}"]: ${oldVer} → ${version}`);
        pkg.optionalDependencies[dep] = version;
      }
    }
  }

  // Update internal @cortexkit/aft-* dependencies (e.g. aft-bridge in plugins)
  if (updates?.internalDeps && pkg.dependencies) {
    for (const [dep, oldVer] of Object.entries(pkg.dependencies)) {
      if (dep.startsWith("@cortexkit/aft-") && oldVer !== version) {
        changes.push(`  dependencies["${dep}"]: ${oldVer} → ${version}`);
        pkg.dependencies[dep] = version;
      }
    }
  }

  if (changes.length === 0) {
    return { path: filePath, changes: ["  (already at target version)"] };
  }

  if (!dryRun) {
    writeFileSync(filePath, `${JSON.stringify(pkg, null, 2)}\n`, "utf-8");
  }

  return { path: filePath, changes };
}

// An old version in bun.lock goes unnoticed until the new packages are on npm.
// Then `bun install --frozen-lockfile` finds them and refuses the lockfile.
function syncBunLock(version, dryRun) {
  const path = join(root, "bun.lock");
  const content = readFileSync(path, "utf-8");
  const changes = [];
  const raise = (label) => (line, prefix, old, end) => {
    if (old === version) return line;
    changes.push(`  ${label}: ${old} → ${version}`);
    return `${prefix}${version}${end}`;
  };
  const updated = content
    .replace(
      /("name": "@cortexkit\/aft(?:-bridge|-opencode|-pi)?",\r?\n\s*"version": ")([^"]+)(")/g,
      raise("workspace version"),
    )
    .replace(/("@cortexkit\/aft-[\w-]+": ")(\d[^"]*)(")/g, raise("dependency"));
  if (changes.length === 0) return { path, changes: ["  (already at target version)"] };
  if (!dryRun) writeFileSync(path, updated, "utf-8");
  return { path, changes };
}

function readCargoManifest(path) {
  const content = readFileSync(path, "utf-8");
  const tables = content.split(/^(?=[ \t]*\[[^\r\n]+\][ \t]*(?:#.*)?\r?$)/m);
  const pkg = tables.find((table) => /^\[package\]/.test(table));
  return { path, tables, publishable: pkg && !/^publish\s*=\s*false\b/m.test(pkg) };
}

function syncCargoWorkspace(version, dryRun) {
  const workspace = readCargoManifest(join(root, "Cargo.toml"));
  const membersTable = workspace.tables.find((table) => /^\[workspace\]/.test(table));
  const members = membersTable?.match(/^members\s*=\s*\[([^\]]+)\]/m)?.[1];
  if (!members) throw new Error("Could not find Cargo workspace members");
  const manifests = [...members.replace(/#.*$/gm, "").matchAll(/"([^"]+)"/g)].map(([, dir]) =>
    readCargoManifest(resolve(root, dir, "Cargo.toml")),
  );
  const releasedDirs = new Set(
    manifests.filter(({ publishable }) => publishable).map(({ path }) => dirname(path)),
  );

  return [workspace, ...manifests].flatMap(({ path, tables, publishable }) => {
    const changes = [];
    const updated = tables.map((table) => {
      if (publishable && /^\[package\]/.test(table)) {
        return table.replace(/^(version[ \t]*=[ \t]*)"([^"]+)"/m, (line, prefix, old) => {
          if (old === version) return line;
          changes.push(`  version: ${old} → ${version}`);
          return `${prefix}"${version}"`;
        });
      }
      if (!/^\[(?:(?:target\..+|workspace)\.)?(?:(?:build|dev)-)?dependencies\]/.test(table))
        return table;

      // These manifests use single-line inline tables for path dependencies.
      // Match the resolved path, not the key: a dependency can rename a crate.
      return table.replace(
        /^([ \t]*([\w-]+)[ \t]*=[ \t]*\{)([^}\r\n]+)\}/gm,
        (line, prefix, name, fields) => {
          const depPath = fields.match(/(?:^|,)[ \t]*path[ \t]*=[ \t]*(["'])(.*?)\1/)?.[2];
          if (!depPath || !releasedDirs.has(resolve(dirname(path), depPath))) return line;
          const updatedFields = fields.replace(
            /((?:^|,)[ \t]*version[ \t]*=[ \t]*)(["'])(.*?)\2/,
            (pin, label, quote, old) => {
              const next = `${old.startsWith("=") ? "=" : ""}${version}`;
              if (old === next) return pin;
              changes.push(`  ${name} dep version: ${old} → ${next}`);
              return `${label}${quote}${next}${quote}`;
            },
          );
          return `${prefix}${updatedFields}}`;
        },
      );
    });
    if (changes.length === 0)
      return publishable ? [{ path, changes: ["  (already at target version)"] }] : [];
    if (!dryRun) writeFileSync(path, updated.join(""), "utf-8");
    return [{ path, changes }];
  });
}

// --- Main ---

const { version, dryRun } = parseArgs(process.argv);

console.log(`${dryRun ? "[DRY RUN] " : ""}Syncing version to ${version}\n`);

const results = [];

// 1-5: Platform packages
for (const dir of PLATFORM_DIRS) {
  const filePath = join(root, "packages", "npm", dir, "package.json");
  results.push(updateJsonFile(filePath, version, {}, dryRun));
}

// 6: @cortexkit/aft-bridge (shared transport)
const bridgePath = join(root, "packages", "aft-bridge", "package.json");
results.push(updateJsonFile(bridgePath, version, {}, dryRun));

// 7: @cortexkit/aft-opencode
const corePath = join(root, "packages", "opencode-plugin", "package.json");
results.push(
  updateJsonFile(corePath, version, { optionalDependencies: true, internalDeps: true }, dryRun),
);

// 8: @cortexkit/aft-pi
const piPath = join(root, "packages", "pi-plugin", "package.json");
results.push(
  updateJsonFile(piPath, version, { optionalDependencies: true, internalDeps: true }, dryRun),
);

// 9: @cortexkit/aft (unified CLI)
// internalDeps: true rewrites `@cortexkit/aft-bridge: "workspace:*"` → the
// real semver at publish time. Bun resolves workspace:* in local dev but
// `npm publish` does not, so without this rewrite the published tarball
// leaks the protocol literally and `npx @cortexkit/aft@<version>` fails
// with EUNSUPPORTEDPROTOCOL on install. See note for v0.28.0 → v0.28.1
// regression: aft-bridge wasn't a runtime dep of the CLI before #46 added
// doctor --fix's ensureBinary() call, so this gap stayed latent until that
// commit shipped.
const cliPath = join(root, "packages", "aft-cli", "package.json");
results.push(updateJsonFile(cliPath, version, { internalDeps: true }, dryRun));

results.push(...syncCargoWorkspace(version, dryRun));
results.push(syncBunLock(version, dryRun));

// Report
let updateCount = 0;
for (const { path, changes } of results) {
  const relativePath = relative(root, path);
  console.log(`${relativePath}:`);
  for (const change of changes) {
    console.log(change);
    if (!change.includes("already at")) updateCount++;
  }
}

console.log(
  `\n${dryRun ? "[DRY RUN] " : ""}${updateCount} update(s) across ${results.length} files.`,
);
