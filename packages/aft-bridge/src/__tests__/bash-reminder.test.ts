import { expect, test } from "bun:test";
import { formatBashRemoteTiming } from "../bash-reminder.js";

test("formats remote reminder timing and omits the suffix for older frames", () => {
  const duration = (ms: number) => `${ms}ms`;
  expect(formatBashRemoteTiming(undefined, duration)).toBe("");
  expect(formatBashRemoteTiming({ phase: "queued", position: 0 }, duration)).toBe(
    " (queued the whole time, position 0)",
  );
  expect(formatBashRemoteTiming({ phase: "queued" }, duration)).toBe(" (queued the whole time)");
  expect(
    formatBashRemoteTiming({ phase: "running", queued_ms: 500, running_ms: 200 }, duration),
  ).toBe(" (queued 500ms, then running 200ms)");
});
