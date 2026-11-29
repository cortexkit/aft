import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { HarnessExtension, HarnessValidationContext, ScenarioLifecycleContext } from "../../harness/types.js";
import { runCommand } from "../../harness/util.js";
const here = dirname(fileURLToPath(import.meta.url));
const completeFixture = "conflicts/T6/conflicts-payload-lines/complete";
const incompleteFixture = "conflicts/T6/conflicts-payload-lines/incomplete";
const expectedIds = ["conflicts/T1/happy", "conflicts/T2/invalid_arguments", completeFixture, incompleteFixture, "conflicts/T7/happy"];
async function validate(context: HarnessValidationContext): Promise<void> {
  const scenarios = context.scenarios.filter((scenario) => scenario.tool === "conflicts");
  const actual = scenarios.map((scenario) => scenario.id).sort();
  if (JSON.stringify(actual) !== JSON.stringify(expectedIds)) throw new Error("conflicts" + " scenario identity mismatch: " + actual.join(","));
  for (const scenario of scenarios) for (const turn of scenario.turns) if (turn.response.kind === "tool_calls") for (const call of turn.response.calls) {
    if (call.disk_effects !== undefined && call.non_mutating_evidence !== undefined) throw new Error(scenario.id + ":" + call.id + " has two disk classifications");
    if (call.disk_effects === undefined && call.non_mutating_evidence === undefined) throw new Error(scenario.id + ":" + call.id + " lacks a disk classification");
  }
  const matrix = JSON.parse(await readFile(join(here, "matrix.json"), "utf8"));
  if (JSON.stringify(matrix.rows?.[0]?.trajectories) !== JSON.stringify({"T1":"applicable","T2":"applicable","T3":"n/a:no-permission-operation","T4":"n/a:no-abortable-operation","T5":"n/a:no-background-capability","T6":"applicable","T7":"applicable"})) throw new Error("conflicts" + " applicability mismatch");
}
export async function prepareConflictFixture(project: string, fixture: "complete" | "incomplete"): Promise<void> {
  const complete = fixture === "complete";
  // The incomplete fixture exercises the renderer's shared byte budget with
  // several files and long lines. Each generated file has one conflict.
  const files = complete ? 1 : 6;
  const sideLines = complete ? 1 : 8;
  const width = complete ? 4 : 1400;
  const ours = `${"o".repeat(width)}\n`.repeat(sideLines);
  const theirs = `${"t".repeat(width)}\n`.repeat(sideLines);
  const directory = join(project, "conflicts");
  await mkdir(directory, { recursive: true });
  for (let index = 0; index < files; index++) {
    const name = `file-${String(index).padStart(2, "0")}.txt`;
    await writeFile(join(directory, name), `<<<<<<< HEAD\n${ours}=======\n${theirs}>>>>>>> branch\n`);
  }
  // The marker sweep only reads files Git tracks, so stage them before the call.
  const staged = await runCommand("git", ["add", "--", "conflicts"], { cwd: project, timeoutMs: 5_000 });
  if (staged.exit_code !== 0) throw new Error(`could not stage conflicts fixture: ${staged.stderr}`);
}

async function beforeScenario({ scenario, project_root }: ScenarioLifecycleContext): Promise<void> {
  if (scenario.id === completeFixture) await prepareConflictFixture(project_root, "complete");
  if (scenario.id === incompleteFixture) await prepareConflictFixture(project_root, "incomplete");
}

const extension: HarnessExtension = { name: "conflicts-scenarios-v1", validate, beforeScenario };
export default extension;
