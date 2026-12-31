import { mkdir, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  DOCUMENT_ERRORS_FOLDER,
  DOCUMENT_ERRORS_SURFACE_ID,
  documentErrorsCount,
  expectedDocumentErrorsEnd,
} from "../../harness/document-errors-t6.js";
import type { HarnessExtension, ScenarioLifecycleContext } from "../../harness/types.js";

export function documentErrorsHooks(): Pick<HarnessExtension, "beforeScenario" | "afterScenario"> {
  const t6 = (context: ScenarioLifecycleContext) =>
    context.scenario.metadata?.t6 as Record<string, unknown> | undefined;
  const ownsScenario = (context: ScenarioLifecycleContext) =>
    context.scenario.tool === "grep" && t6(context)?.surface_id === DOCUMENT_ERRORS_SURFACE_ID;

  return {
    async beforeScenario(context) {
      if (!ownsScenario(context)) return;
      const fixture = t6(context)?.fixture;
      const count = documentErrorsCount(fixture);
      const end = expectedDocumentErrorsEnd(fixture);
      if (count === undefined || end === undefined) {
        throw new Error(`${context.scenario.id} has an unknown document_errors fixture`);
      }
      const directory = join(context.project_root, DOCUMENT_ERRORS_FOLDER);
      await mkdir(directory, { recursive: true });
      for (let index = 1; index <= count; index += 1) {
        // The first bytes of a ZIP and nothing behind them: a Word file cut off early.
        await writeFile(join(directory, `broken-${index}.docx`), `PK\u0003\u0004cut off ${index}`);
      }

      context.scenario.comparison = {
        mode: "shape",
        rules: [{
          kind: "field",
          field: "document_errors",
          pattern: `^(?=[\\s\\S]*\\n(?<value>${end})(?:\\n|$))[\\s\\S]+$`,
          min_lines: 1,
          max_lines: 10000,
        }],
        expected: { document_errors: end },
      };
    },
    async afterScenario(context) {
      if (ownsScenario(context)) {
        await rm(join(context.project_root, DOCUMENT_ERRORS_FOLDER), { recursive: true, force: true });
      }
    },
  };
}
