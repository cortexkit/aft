import { afterEach, expect, test } from "bun:test";
import { announceStepAside, clearStepAside } from "../steps-aside.js";

const key = Symbol.for("cortexkit.steps-aside/v1");
const shared = globalThis as Record<symbol, unknown>;
const name = "@cortexkit/aft-opencode";

afterEach(() => {
  delete shared[key];
});

test("names the folder in OpenCode and keeps the entries of other plugins", () => {
  const others = new Set(["@cortexkit/opencode-magic-context\n/work/one"]);
  shared[key] = others;
  const one = announceStepAside(name, "/work/one");
  const two = announceStepAside(name, "/work/two");
  expect(shared[key]).toBe(others);
  expect([...others]).toEqual([
    "@cortexkit/opencode-magic-context\n/work/one",
    `${name}\n/work/one`,
    `${name}\n/work/two`,
  ]);
  one();
  one();
  two();
  expect([...others]).toEqual(["@cortexkit/opencode-magic-context\n/work/one"]);
});

test("a folder that starts again before its old start ends stays announced", () => {
  const before = announceStepAside(name, "/work/one");
  const after = announceStepAside(name, "/work/one");
  before();
  expect(shared[key]).toEqual(new Set([`${name}\n/work/one`]));
  after();
  expect(shared[key]).toEqual(new Set());
});

test("Pi's entry is the package alone and can be taken back without its clean-up", () => {
  announceStepAside("@cortexkit/aft-pi");
  expect(shared[key]).toEqual(new Set(["@cortexkit/aft-pi"]));
  clearStepAside("@cortexkit/aft-pi");
  expect(shared[key]).toEqual(new Set());
});
