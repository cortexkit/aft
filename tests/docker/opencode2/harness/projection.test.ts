import { expect, test } from "bun:test";
import { join } from "node:path";
import { projectText, TRUNCATION_TRAILER_PATTERN } from "./projection.js";
import { loadScenarios } from "./scenario-loader.js";

test.each(["results", "ranked results"])("search truncation trailers accept %s", (unit) => {
  const match = new RegExp(TRUNCATION_TRAILER_PATTERN).exec(
    `shown 1 of 2 ${unit} (cap) · narrow: topK`,
  );
  expect(match?.groups).toMatchObject({ unit, reason: "cap" });
});

test.each([
  "Waited 1006ms (limit 1000ms); timeout reached without match. The command is still running.",
  "Still running after 1006ms of waiting (limit 1000ms). Do other work or end your turn; the completion reminder wakes you.",
])("bash_watch projects a still-running reply: %s", async (watchLine) => {
  const scenarios = await loadScenarios(join(import.meta.dir, "..", "scenarios", "bash_watch"));
  const comparison = scenarios.find(({ id }) => id === "bash_watch/T1/happy")?.comparison;
  if (comparison?.mode !== "shape") throw new Error("bash_watch/T1 lost its projection");

  const reply = [
    "Task bash-288f1800f1a302ff: running",
    watchLine,
    "AFT kills this task at 2026-09-10 10:30:00Z, when it has run 30 minutes (its default background limit) unless you pass a longer `timeout`; about 30 minutes remain.",
  ].join("\n");
  expect(projectText(reply, comparison.rules)).toEqual(comparison.expected);
});
