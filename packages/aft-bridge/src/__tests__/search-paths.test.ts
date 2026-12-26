import { expect, test } from "bun:test";
import * as path from "node:path";
import { splitSearchPaths } from "../search-paths.js";

const root = path.resolve("/project");
const outside = path.resolve("/outside");
const at = (...parts: string[]) => path.join(root, ...parts);

function split(raw: string, existing: string[]) {
  return splitSearchPaths(raw, {
    resolve: (target) => path.resolve(root, target),
    exists: (absolute) => absolute === root || existing.includes(absolute),
  }).map((entry) => [entry.path, entry.folder]);
}

test("a path argument can name several folders, each asked for on its own", () => {
  const existing = [at("src"), at("docs"), at("packages"), at("my notes"), outside];
  expect(split("src", existing)).toEqual([[at("src"), at("src")]]);
  expect(split(`src,${outside}`, existing)).toEqual([
    [at("src"), at("src")],
    [outside, outside],
  ]);
  expect(split("src, my notes,missing", existing).map(([folder]) => folder)).toEqual([
    at("src"),
    at("my notes"),
    at("missing"),
  ]);
  expect(split("src docs", existing).map(([folder]) => folder)).toEqual([at("src"), at("docs")]);
  expect(split("packages/*/src,docs", existing)).toEqual([
    [at("packages", "*", "src"), at("packages")],
    [at("docs"), at("docs")],
  ]);
  expect(split("src/**/*.{rs,ts}", existing)).toEqual([[at("src/**/*.{rs,ts}"), at("src")]]);
  expect(split("none,nowhere", existing)).toEqual([[at("none,nowhere"), at("none,nowhere")]]);
});

test("a real folder with a comma or a star in its name wins", () => {
  expect(split("a,b", [at("a"), at("b"), at("a,b")])).toEqual([[at("a,b"), at("a,b")]]);
  expect(split("a*", [at("a*"), at("ab")])).toEqual([[at("a*"), at("a*")]]);
});
