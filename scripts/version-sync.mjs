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
 * CLI, and the publishable Cargo manifests. Plugin optional dependencies and
 * bridge dependency versions are synchronized along with each package's version.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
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

function updateCargoToml(filePath, version, dryRun) {
  const content = readFileSync(filePath, "utf-8");
  const changes = [];

  // Match the version line under [package] — first version = line in [package] section
  const versionRe = /^(version\s*=\s*)"([^"]+)"/m;
  const match = content.match(versionRe);

  if (!match) {
    return { path: filePath, changes: ["  WARNING: could not find version field"] };
  }

  if (match[2] === version) {
    return { path: filePath, changes: ["  (already at target version)"] };
  }

  changes.push(`  version: ${match[2]} → ${version}`);

  if (!dryRun) {
    const updated = content.replace(versionRe, `$1"${version}"`);
    writeFileSync(filePath, updated, "utf-8");
  }

  return { path: filePath, changes };
}

/**
 * Update an inline path-dep version pin in a Cargo.toml.
 *
 * Matches a line of the form:
 *   <depName> = { path = "...", version = "<old>" [, ...] }
 *
 * and rewrites just the `version = "..."` segment. The path remains
 * load-bearing for workspace builds; the version is required so cargo
 * accepts the manifest for publication and so consumers resolving from
 * crates.io get the matching version.
 */
function updateCargoPathDep(filePath, depName, version, dryRun) {
  const content = readFileSync(filePath, "utf-8");
  // depName can contain hyphens — escape for safe regex insertion.
  const depEscaped = depName.replace(/[-/\\^$*+?.()|[\]{}]/g, "\\$&");
  // Match every inline path dependency, including its dev-dependency entry.
  // Capture the prefix up to (and including) `version = "` so we can rewrite
  // just the version literal without touching path or other fields.
  const re = new RegExp(
    `^(${depEscaped}\\s*=\\s*\\{(?=[^}\\n]*\\bpath\\s*=)[^}\\n]*\\bversion\\s*=\\s*)"([^"]+)"`,
    "gm",
  );
  const matches = [...content.matchAll(re)];
  const match = matches[0];

  if (!match) {
    return {
      path: filePath,
      changes: [`  WARNING: could not find ${depName} path-dep with version pin`],
    };
  }

  if (matches.every((entry) => entry[2] === version)) {
    return { path: filePath, changes: [`  (${depName} dep already at target version)`] };
  }

  const changes = [`  ${depName} dep version: ${match[2]} → ${version}`];

  if (!dryRun) {
    const updated = content.replace(re, `$1"${version}"`);
    writeFileSync(filePath, updated, "utf-8");
  }

  return { path: filePath, changes };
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

// 10: Cargo.toml — agent-file-tools (main crate)
const cargoPath = join(root, "crates", "aft", "Cargo.toml");
results.push(updateCargoToml(cargoPath, version, dryRun));

// 11: Cargo.toml — aft-tokenizer (leaf crate, published first so the main
// crate can resolve its `version =` constraint from crates.io). Also keep
// the inline path-dep version pin (`aft-tokenizer = { path = "...",
// version = "<version>" }`) in `crates/aft/Cargo.toml` in lockstep — cargo
// refuses to publish a crate whose path-dep has no `version =`.
const tokenizerPath = join(root, "crates", "aft-tokenizer", "Cargo.toml");
results.push(updateCargoToml(tokenizerPath, version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-tokenizer", version, dryRun));

// 12: Cargo.toml — aft-secret-rules. The workspace refers to this published
// package as `secret-rules` via `package =`.
const secretRulesPath = join(root, "crates", "secret-rules", "Cargo.toml");
results.push(updateCargoToml(secretRulesPath, version, dryRun));

// 13: Cargo.toml — aft-store (leaf crate holding the on-disk index formats,
// published before the main crate for the same reason as aft-tokenizer).
const storePath = join(root, "crates", "aft-store", "Cargo.toml");
results.push(updateCargoToml(storePath, version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-store", version, dryRun));

// Layered libraries publish after their local dependencies and before AFT.
const basePath = join(root, "crates", "aft-base", "Cargo.toml");
const compressPath = join(root, "crates", "aft-compress", "Cargo.toml");
const netPath = join(root, "crates", "aft-net", "Cargo.toml");
const dbPath = join(root, "crates", "aft-db", "Cargo.toml");
const parsePath = join(root, "crates", "aft-parse", "Cargo.toml");
const editPath = join(root, "crates", "aft-edit", "Cargo.toml");
const indexPath = join(root, "crates", "aft-index", "Cargo.toml");
const inspectPath = join(root, "crates", "aft-inspect", "Cargo.toml");
const githubPath = join(root, "crates", "aft-github", "Cargo.toml");
const shellPath = join(root, "crates", "aft-shell", "Cargo.toml");
const enginePath = join(root, "crates", "aft-engine", "Cargo.toml");
const toolsPath = join(root, "crates", "aft-tools", "Cargo.toml");
const subcPath = join(root, "crates", "aft-subc", "Cargo.toml");
results.push(updateCargoToml(basePath, version, dryRun));
results.push(updateCargoToml(compressPath, version, dryRun));
results.push(updateCargoToml(netPath, version, dryRun));
results.push(updateCargoToml(dbPath, version, dryRun));
results.push(updateCargoToml(parsePath, version, dryRun));
results.push(updateCargoToml(editPath, version, dryRun));
results.push(updateCargoToml(indexPath, version, dryRun));
results.push(updateCargoToml(inspectPath, version, dryRun));
results.push(updateCargoToml(githubPath, version, dryRun));
results.push(updateCargoToml(shellPath, version, dryRun));
results.push(updateCargoToml(enginePath, version, dryRun));
results.push(updateCargoToml(toolsPath, version, dryRun));
results.push(updateCargoToml(subcPath, version, dryRun));
results.push(updateCargoPathDep(basePath, "aft-store", version, dryRun));
results.push(updateCargoPathDep(compressPath, "aft-base", version, dryRun));
results.push(updateCargoPathDep(netPath, "aft-base", version, dryRun));
results.push(updateCargoPathDep(netPath, "secret-rules", version, dryRun));
results.push(updateCargoPathDep(dbPath, "aft-base", version, dryRun));
results.push(updateCargoPathDep(parsePath, "aft-base", version, dryRun));
results.push(updateCargoPathDep(parsePath, "aft-store", version, dryRun));
for (const dep of ["aft-base", "aft-db", "aft-parse", "aft-store"]) {
  results.push(updateCargoPathDep(editPath, dep, version, dryRun));
}
for (const dep of ["aft-base", "aft-compress", "aft-db", "aft-edit", "aft-net", "aft-parse", "aft-store", "secret-rules"]) {
  results.push(updateCargoPathDep(indexPath, dep, version, dryRun));
}
for (const dep of ["aft-base", "aft-db", "aft-edit", "aft-index", "aft-parse", "aft-store"]) {
  results.push(updateCargoPathDep(inspectPath, dep, version, dryRun));
}
for (const dep of ["aft-base", "aft-db", "aft-edit", "aft-net", "aft-store"]) {
  results.push(updateCargoPathDep(githubPath, dep, version, dryRun));
}
for (const dep of [
  "aft-base",
  "aft-compress",
  "aft-db",
  "aft-edit",
  "aft-github",
  "aft-index",
  "aft-inspect",
  "aft-net",
  "aft-parse",
  "aft-store",
  "aft-tokenizer",
  "secret-rules",
]) {
  results.push(updateCargoPathDep(shellPath, dep, version, dryRun));
}
for (const dep of [
  "aft-base",
  "aft-compress",
  "aft-db",
  "aft-edit",
  "aft-github",
  "aft-index",
  "aft-inspect",
  "aft-net",
  "aft-parse",
  "aft-shell",
  "aft-store",
  "aft-tokenizer",
  "secret-rules",
]) {
  results.push(updateCargoPathDep(enginePath, dep, version, dryRun));
}
for (const dep of ["aft-base", "aft-compress", "aft-db", "aft-net", "aft-parse", "aft-store", "secret-rules"]) {
  results.push(updateCargoPathDep(toolsPath, dep, version, dryRun));
}
for (const dep of ["aft-base", "aft-compress", "aft-db", "aft-net", "aft-store", "aft-tokenizer", "secret-rules"]) {
  results.push(updateCargoPathDep(subcPath, dep, version, dryRun));
}
results.push(updateCargoPathDep(cargoPath, "aft-base", version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-compress", version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-net", version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-db", version, dryRun));
results.push(updateCargoPathDep(cargoPath, "aft-parse", version, dryRun));
// Keep the engine, tools, daemon, and facade in lockstep on their internal edges.
for (const [manifest, deps] of [
  [toolsPath, ["aft-engine"]],
  [subcPath, ["aft-engine", "aft-tools"]],
  [cargoPath, ["aft-engine", "aft-tools", "aft-subc"]],
]) {
  for (const dep of deps) {
    results.push(updateCargoPathDep(manifest, dep, `=${version}`, dryRun));
  }
}

// Report
let updateCount = 0;
for (const { path, changes } of results) {
  const relativePath = path.replace(`${root}/`, "");
  console.log(`${relativePath}:`);
  for (const change of changes) {
    console.log(change);
    if (!change.includes("already at")) updateCount++;
  }
}

console.log(
  `\n${dryRun ? "[DRY RUN] " : ""}${updateCount} update(s) across ${results.length} files.`,
);
