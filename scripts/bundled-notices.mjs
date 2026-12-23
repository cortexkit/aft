/**
 * Writes the notices of the packages that `bun build` copied into a dist folder.
 *
 * Our npm packages contain copies of some of their dependencies, and the
 * licenses of those ask for their text beside every copy. The bundler's metafile
 * says which files it copied, so the list can't miss a new dependency, and the
 * texts come from the installed versions that were copied.
 *
 * The result goes into dist, which isn't in Git: each build writes it anew, and
 * npm publishes it with the bundle it belongs to.
 *
 * Usage, in a package's folder after `bun build ... --metafile=dist/meta.json`:
 *   bun ../../scripts/bundled-notices.mjs dist
 */

import { existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const repositoryRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const NOTICE = "THIRD-PARTY-NOTICES.txt";
const LICENSE_FILE = /^(?:licen[cs]e|copying|notice)(?:$|[-_.])/i;
const RULE = `\n${"=".repeat(79)}\n\n`;

const MIT = `Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
`;

// Packages that npm delivers without a license file. The copyright lines are
// from the LICENSE in the package's own repository.
const WITHOUT_LICENSE_FILE = {
  "@earendil-works/pi-tui": {
    license: "MIT",
    source: "https://github.com/earendil-works/pi",
    copyright: ["Copyright (c) 2026 Earendil Inc.", "Copyright (c) 2025 Mario Zechner"],
  },
  "@opencode-ai/plugin": {
    license: "MIT",
    source: "https://github.com/anomalyco/opencode",
    copyright: ["Copyright (c) 2025 opencode"],
  },
};

/** The folder and manifest of the package a file belongs to. */
function packageOf(file) {
  for (let folder = dirname(file); folder !== dirname(folder); folder = dirname(folder)) {
    const path = join(folder, "package.json");
    if (!existsSync(path)) continue;
    const manifest = JSON.parse(readFileSync(path, "utf8"));
    // Some packages have further package.json files inside that only set "type".
    if (manifest.name && manifest.version) return { folder, manifest };
  }
  return undefined;
}

/** The packages with at least one file in the bundle, without the built one. */
export function bundledPackages(metafile, packageFolder) {
  const packages = new Map();
  for (const output of Object.values(metafile.outputs)) {
    for (const input of Object.keys(output.inputs)) {
      const file = resolve(packageFolder, input);
      const found = existsSync(file) ? packageOf(file) : undefined;
      if (!found) {
        const own = relative(repositoryRoot, file).split(sep);
        // A repository file outside every package, such as an issue template.
        if (existsSync(file) && own[0] !== ".." && !own.includes("node_modules")) continue;
        throw new Error(`can't tell which package the bundled file ${input} belongs to`);
      }
      if (found.folder === resolve(packageFolder)) continue;
      packages.set(`${found.manifest.name} ${found.manifest.version}`, found);
    }
  }
  return [...packages].sort(([a], [b]) => (a < b ? -1 : 1)).map(([, found]) => found);
}

/** One package's part of the notices, or "" if there is nothing to say about it. */
export function packageNotice({ folder, manifest }) {
  const { name, version, license } = manifest;
  if (name.startsWith("@cortexkit/")) {
    // Our own code. Its notice file names what it contains from other projects.
    const path = join(folder, NOTICE);
    if (!existsSync(path)) return "";
    return `${name} ${version}, which contains the following\n\n${readFileSync(path, "utf8")}`;
  }
  const files = readdirSync(folder).filter((file) => LICENSE_FILE.test(file));
  if (files.length > 0) {
    const texts = files.sort().map((file) => readFileSync(join(folder, file), "utf8").trim());
    if (texts.some((text) => text === "")) throw new Error(`${name}: empty license file`);
    return `${name} ${version}\nLicense: ${license}\n\n${texts.join("\n\n")}\n`;
  }
  const known = Object.hasOwn(WITHOUT_LICENSE_FILE, name) ? WITHOUT_LICENSE_FILE[name] : undefined;
  if (!known || known.license !== license) {
    throw new Error(
      `${name} ${version} (${license}) is in the bundle but has no license file. Look up the ` +
        "license in its repository and add it to WITHOUT_LICENSE_FILE in scripts/bundled-notices.mjs.",
    );
  }
  const copyright = known.copyright.join("\n");
  return `${name} ${version}\n${known.source}\nLicense: ${license}\n\n${copyright}\n\n${MIT}`;
}

function main() {
  const dist = process.argv[2];
  if (!dist) throw new Error("usage: bundled-notices.mjs <dist folder>");
  const metafilePath = join(dist, "meta.json");
  const metafile = JSON.parse(readFileSync(metafilePath, "utf8"));
  const packages = bundledPackages(metafile, process.cwd());
  const notices = packages.map(packageNotice).filter((notice) => notice !== "");
  const introduction =
    "The JavaScript files in this folder contain copies of the packages below. Their\n" +
    "licenses follow. The build writes this file from what it copied.\n";
  writeFileSync(join(dist, NOTICE), [introduction, ...notices].join(RULE));
  // Only an input of this script; npm would publish it with the folder.
  rmSync(metafilePath);
  console.log(`Wrote ${join(dist, NOTICE)} for ${notices.length} bundled packages`);
}

if (import.meta.main) main();
