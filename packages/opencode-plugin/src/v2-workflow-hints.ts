import type { SessionDomain } from "@opencode/plugin/effect/session";
import { Effect } from "effect";

import type { AftConfig } from "./config.js";
import { log } from "./logger.js";
import { renameV2ToolReferences, v2HostToolName } from "./v2-host-tool-names.js";
import { buildHintsForRegisteredTools } from "./workflow-hints.js";

/** V2 consumes session system hooks, not V1's chat.system.transform. */
export function registerV2WorkflowHints(
  context: unknown,
  config: AftConfig,
  registeredTools: ReadonlySet<string>,
  hashlineEffective = false,
) {
  const host = context as { session?: SessionDomain };
  const buildHints = (tools: ReadonlySet<string>) =>
    buildHintsForRegisteredTools(
      config,
      tools,
      // The hashline hint always names read and grep, even when AFT does not register them.
      hashlineEffective && tools.has("read") && tools.has("grep"),
    );
  return Effect.gen(function* () {
    if (typeof host.session?.hook !== "function") return false;
    const fullBlock = buildHints(registeredTools);
    if (!fullBlock) return false;
    for (const name of ["context", "compaction"] as const) {
      yield* host.session.hook(name, (event) =>
        Effect.sync(() => {
          const offered = new Set(
            [...registeredTools].filter((tool) => Object.hasOwn(event.tools, v2HostToolName(tool))),
          );
          // Use the shared renderer's fixed order regardless of the host's tool order.
          const block = buildHints(offered);
          if (block) event.system.push({ type: "text", text: renameV2ToolReferences(block) });
        }),
      );
    }
    log(`Workflow hints injected (${renameV2ToolReferences(fullBlock).length} chars)`);
    return true;
  });
}
