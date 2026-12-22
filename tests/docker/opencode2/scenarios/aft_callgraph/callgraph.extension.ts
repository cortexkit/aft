import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { HarnessExtension, HarnessValidationContext } from "../../harness/types.js";
const here = dirname(fileURLToPath(import.meta.url));
const expectedIds = ["callgraph/T1/happy","callgraph/T2/invalid_arguments","callgraph/T2/missing_target","callgraph/T6/callgraph-call-tree-payload-tree/complete","callgraph/T6/callgraph-call-tree-payload-tree/incomplete","callgraph/T6/callgraph-callers-payload-callers/complete","callgraph/T6/callgraph-callers-payload-callers/incomplete","callgraph/T6/callgraph-callers-payload-unresolved-callers-sites/complete","callgraph/T6/callgraph-callers-payload-unresolved-callers-sites/incomplete","callgraph/T6/callgraph-impact-payload-sites/complete","callgraph/T6/callgraph-impact-payload-sites/incomplete","callgraph/T6/callgraph-trace-data-payload-hops/complete","callgraph/T6/callgraph-trace-data-payload-hops/incomplete","callgraph/T6/callgraph-trace-to-payload-paths/complete","callgraph/T6/callgraph-trace-to-payload-paths/incomplete","callgraph/T6/callgraph-trace-to-payload-unresolved-callers-sites/complete","callgraph/T6/callgraph-trace-to-payload-unresolved-callers-sites/incomplete","callgraph/T6/callgraph-trace-to-symbol-payload-unresolved-callers-sites/complete","callgraph/T6/callgraph-trace-to-symbol-payload-unresolved-callers-sites/incomplete","callgraph/T7/happy"];
async function validate(context: HarnessValidationContext): Promise<void> {
  const scenarios = context.scenarios.filter((scenario) => scenario.tool === "callgraph");
  const actual = scenarios.map((scenario) => scenario.id).sort();
  if (JSON.stringify(actual) !== JSON.stringify(expectedIds)) throw new Error("callgraph" + " scenario identity mismatch: " + actual.join(","));
  for (const scenario of scenarios) for (const turn of scenario.turns) if (turn.response.kind === "tool_calls") for (const call of turn.response.calls) {
    if (call.disk_effects !== undefined && call.non_mutating_evidence !== undefined) throw new Error(scenario.id + ":" + call.id + " has two disk classifications");
    if (call.disk_effects === undefined && call.non_mutating_evidence === undefined) throw new Error(scenario.id + ":" + call.id + " lacks a disk classification");
  }
  const matrix = JSON.parse(await readFile(join(here, "matrix.json"), "utf8"));
  if (JSON.stringify(matrix.rows?.[0]?.trajectories) !== JSON.stringify({"T1":"applicable","T2":"applicable","T3":"n/a:no-permission-operation","T4":"n/a:no-abortable-operation","T5":"n/a:no-background-capability","T6":"applicable","T7":"applicable"})) throw new Error("callgraph" + " applicability mismatch");
}
const extension: HarnessExtension = { name: "callgraph-scenarios-v1", validate };
export default extension;
