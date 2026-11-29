import { describe, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { loadScenarios, materializeParityScenarios } from "../../harness/scenario-loader.js";
import { runCommand } from "../../harness/util.js";
import extension from "./conflicts.extension.js";
describe("conflicts OpenCode 2 scenarios", () => {
  test("load through the harness loader and satisfy the slice validator", async () => {
    const scenarios = materializeParityScenarios(await loadScenarios(resolve(import.meta.dir)));
    expect(scenarios.length).toBe(5);
    await extension.validate?.({ repo_root: resolve(import.meta.dir, "../../../../../.."), platform: "linux", scenarios, matrix: {}, pinned_host_version: "2.0.3" });
  });

  for (const [fixture, files] of [["complete", 1], ["incomplete", 6]] as const) {
    test(`the ${fixture} fixture stages ${files} files with conflict markers for Git's sweep`, async () => {
      const scenarios = await loadScenarios(resolve(import.meta.dir));
      const scenario = scenarios.find((row) => row.id === `conflicts/T6/conflicts-payload-lines/${fixture}`);
      if (!scenario || !extension.beforeScenario) throw new Error(`missing ${fixture} fixture setup`);
      const project = await mkdtemp(join(tmpdir(), "opencode-conflicts-"));
      try {
        const init = await runCommand("git", ["init", "-q"], { cwd: project });
        expect(init.exit_code).toBe(0);
        await extension.beforeScenario({ scenario, project_root: project, run_root: project, forensic_dir: project, host_generation: "v2" });
        const markers = await runCommand("git", ["grep", "-lE", "^(<<<<<<< |>>>>>>> )", "--", "conflicts"], { cwd: project });
        expect(markers.exit_code).toBe(0);
        expect(markers.stdout.trim().split("\n")).toHaveLength(files);
      } finally {
        await rm(project, { recursive: true, force: true });
      }
    });
  }
});
