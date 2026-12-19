import { expect, test } from "bun:test";
import { isAftToolProvider } from "./e2e/subc-rig.js";

test("the SUBC rig waits for a running AFT tool provider", () => {
  const entry = { module_id: "aft", roles: [{ role: "tool_provider" }], control_ops: [] };
  expect(isAftToolProvider(entry)).toBe(true);
  expect(isAftToolProvider({ ...entry, state: "running" })).toBe(true);
  expect(isAftToolProvider({ ...entry, state: "stopped" })).toBe(false);
  expect(isAftToolProvider({ ...entry, state: "future-state" })).toBe(false);
});
