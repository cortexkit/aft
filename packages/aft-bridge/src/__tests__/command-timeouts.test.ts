import { expect, test } from "bun:test";
import { timeoutForCommand } from "../command-timeouts.js";

test("tree-wide commands share the 60 second transport budget", () => {
  for (const command of ["ast_search", "ast_replace", "outline", "zoom", "import", "safety"]) {
    expect(timeoutForCommand(command)).toBe(60_000);
  }
  expect(timeoutForCommand("read")).toBeUndefined();
});

test("direct call-graph tools have transport headroom beyond the first-build wait", () => {
  for (const command of [
    "callgraph",
    "callers",
    "call_tree",
    "impact",
    "trace_to",
    "trace_to_symbol",
    "trace_data",
  ]) {
    expect(timeoutForCommand(command)).toBe(75_000);
  }
  for (const command of ["search", "semantic_search", "zoom", "inspect"]) {
    expect(timeoutForCommand(command)).toBe(60_000);
  }
});
