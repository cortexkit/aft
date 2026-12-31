import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, readFile, readdir, rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { DOCUMENT_ERRORS_HEADING } from "../../harness/document-errors-t6.js";
import { expectedIgnoredEntriesDisclosure } from "../../harness/ignored-entries-t6.js";
import { assertComparison, assertT6Trailer } from "../../harness/projection.js";
import { loadScenarios, materializeParityScenarios } from "../../harness/scenario-loader.js";
import type { ScenarioLifecycleContext } from "../../harness/types.js";
import extension from "./grep.extension.js";
describe("grep OpenCode 2 scenarios", () => {
  test("load through the harness loader and satisfy the slice validator", async () => {
    const scenarios = materializeParityScenarios(await loadScenarios(resolve(import.meta.dir)));
    expect(scenarios.length).toBe(12);
    await extension.validate?.({ repo_root: resolve(import.meta.dir, "../../../../../.."), platform: "linux", scenarios, matrix: {}, pinned_host_version: "2.0.3" });
  });
  for (const kind of ["complete", "incomplete"] as const) {
    test(`ignored_entries ${kind} fixture pins ignored boundaries rather than matching content`, async () => {
      const scenarios = materializeParityScenarios(await loadScenarios(resolve(import.meta.dir)));
      const scenario = scenarios.find((candidate) => candidate.id === `grep/T6/grep-payload-ignored-entries/${kind}`);
      if (!scenario) throw new Error(`ignored_entries ${kind} fixture missing`);
      const scratch = resolve(import.meta.dir, "../../../../../target/scratch");
      await mkdir(scratch, { recursive: true });
      const project = await mkdtemp(join(scratch, "grep-ignored-entries-"));
      const context: ScenarioLifecycleContext = {
        scenario, project_root: project, run_root: project, forensic_dir: project, host_generation: "v2",
      };
      try {
        expect(scenario.env).toEqual({ AFT_TEST_GREP_IGNORE_PROBE: "ready" });
        await extension.beforeScenario?.(context);
        const directory = join(project, "ignore-boundaries");
        expect(await readFile(join(directory, ".aftignore"), "utf8")).toBe("ignored-*/\n");
        expect((await readdir(directory)).filter((name) => name.startsWith("ignored-")).sort()).toEqual(
          kind === "complete" ? ["ignored-a"] : ["ignored-a", "ignored-b", "ignored-c", "ignored-d", "ignored-e", "ignored-f"],
        );
        expect(await readFile(join(directory, "ignored-a/nested/extra-not-searched.txt"), "utf8")).toBe("ignoredScope ScenarioMarker\n");
        const response = scenario.turns[0].response;
        if (response.kind !== "tool_calls" || !scenario.comparison) throw new Error("ignored_entries fixture lacks its call or comparison");
        const text = `ignore-boundaries/visible.txt\n1: ignoredScope ScenarioMarker\n\nFound 1 match in 1 file\n\n${expectedIgnoredEntriesDisclosure(kind)}`;
        expect(() => assertT6Trailer(scenario, response.calls[0], text)).not.toThrow();
        expect(() => assertComparison(text, scenario.comparison!)).not.toThrow();
        expect(() => assertComparison(text.replace("Found 1 match in 1 file", "Found 2 matches across 2 files"), scenario.comparison!)).toThrow();
        expect(() => assertComparison(text.replace("visible.txt", "ignored-a/not-searched.txt"), scenario.comparison!)).toThrow();
      } finally {
        await extension.afterScenario?.(context, { id: scenario.id, status: "passed", forensic_dir: project });
        await rm(project, { recursive: true, force: true });
      }
    });
  }
  for (const kind of ["complete", "incomplete"] as const) {
    test(`document_errors ${kind} fixture names the broken documents`, async () => {
      const scenarios = materializeParityScenarios(await loadScenarios(resolve(import.meta.dir)));
      const scenario = scenarios.find((candidate) => candidate.id === `grep/T6/grep-payload-document-errors/${kind}`);
      if (!scenario) throw new Error(`document_errors ${kind} fixture missing`);
      const scratch = resolve(import.meta.dir, "../../../../../target/scratch");
      await mkdir(scratch, { recursive: true });
      const project = await mkdtemp(join(scratch, "grep-document-errors-"));
      const context: ScenarioLifecycleContext = {
        scenario, project_root: project, run_root: project, forensic_dir: project, host_generation: "v2",
      };
      try {
        await extension.beforeScenario?.(context);
        const files = (await readdir(join(project, "document-errors"))).sort();
        expect(files.length).toBe(kind === "complete" ? 1 : 6);
        const response = scenario.turns[0].response;
        if (response.kind !== "tool_calls" || !scenario.comparison) throw new Error("document_errors fixture lacks its call or comparison");
        const line = (file: string) => `document-errors/${file}: The file is damaged or incomplete, so AFT can't read its text.`;
        const shown = files.slice(0, 5).map(line);
        const text = [`Found 0 matches in 0 files`, "", DOCUMENT_ERRORS_HEADING, ...shown, ...(kind === "incomplete" ? ["and 1 more"] : [])].join("\n");
        const check = (reply: string) => () => assertT6Trailer(scenario, response.calls[0], reply);
        expect(check(text)).not.toThrow();
        expect(() => assertComparison(text, scenario.comparison!)).not.toThrow();
        expect(check(text.replace(shown[0], "document-errors/other.docx: Something else."))).toThrow("unexpected file lines");
        expect(check(kind === "complete" ? `${text}\nand 1 more` : text.replace("and 1 more", "and 2 more"))).toThrow("after the files");
        expect(check(`${text}\nshown 5 of 6 files (cap) · narrow: path, include`)).toThrow("generic truncation trailer");
      } finally {
        await extension.afterScenario?.(context, { id: scenario.id, status: "passed", forensic_dir: project });
        await rm(project, { recursive: true, force: true });
      }
    });
  }
});
