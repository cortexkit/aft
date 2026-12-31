#!/usr/bin/env node

/**
 * version-sync.mjs
 *
 * Synchronizes the Cargo workspace's published crate versions and path pins.
 *
 * Usage:
 *   node scripts/version-sync.mjs 0.2.0           # set version to 0.2.0
 *   node scripts/version-sync.mjs --from-tag       # read from GITHUB_REF_NAME (e.g. v0.2.0)
 *   node scripts/version-sync.mjs 0.2.0 --dry-run  # preview changes without writing
 *
 * Use --check to refuse a version mismatch without altering any manifests.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const root = join(__dirname, "..");

const SEMVER_RE = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

function parseArgs(argv) {
  const args = argv.slice(2);
  let version = null;
  let fromTag = false;
  let dryRun = false;
  let check = false;

  for (const arg of args) {
    if (arg === "--from-tag") {
      fromTag = true;
    } else if (arg === "--dry-run") {
      dryRun = true;
    } else if (arg === "--check") {
      check = true;
    } else if (!version && !arg.startsWith("-")) {
      version = arg;
    } else {
      console.error(`Unknown argument: ${arg}`);
      process.exit(1);
    }
  }

  if (fromTag) {
    const ref = process.env.GITHUB_REF_NAME;
    if (!ref?.startsWith("v") || version) {
      console.error("--from-tag requires a v-prefixed GITHUB_REF_NAME and no explicit version");
      process.exit(1);
    }
    // Strip leading 'v' from tag (e.g. v0.2.0 → 0.2.0)
    version = ref.replace(/^v/, "");
  }

  if (!version) {
    console.error(
      "Usage: version-sync.mjs <version> [--dry-run | --check]\n" +
        "       version-sync.mjs --from-tag [--dry-run | --check]",
    );
    process.exit(1);
  }

  const parsed = SEMVER_RE.exec(version);
  if (!parsed || parsed[1]?.split(".").some((id) => /^0\d+$/.test(id))) {
    console.error(`Invalid semver version: '${version}'`);
    process.exit(1);
  }

  return { version, dryRun, check };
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
      if ((publishable && /^\[package\]/.test(table)) || /^\[workspace\.package\]/.test(table)) {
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

const { version, dryRun, check } = parseArgs(process.argv);
const prefix = check ? "[CHECK] " : dryRun ? "[DRY RUN] " : "";
console.log(`${prefix}${check ? "Checking" : "Syncing"} version ${version}\n`);

const results = syncCargoWorkspace(version, dryRun || check);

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

console.log(`\n${prefix}${updateCount} update(s) across ${results.length} files.`);
if (check && updateCount > 0) {
  console.error(`Cargo versions do not match ${version}`);
  process.exitCode = 1;
}
