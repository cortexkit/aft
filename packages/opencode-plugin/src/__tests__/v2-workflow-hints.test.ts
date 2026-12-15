import { expect, spyOn, test } from "bun:test";
import { Effect } from "effect";

import * as logger from "../logger.js";
import { aftToolNameForV2Host, renameV2ToolReferences } from "../v2-host-tool-names.js";
import { registerV2WorkflowHints } from "../v2-workflow-hints.js";
import { buildHintsForRegisteredTools } from "../workflow-hints.js";
import { bootV2Runtime } from "./helpers/v2-runtime.js";

const HOST_SYSTEM = { type: "text", text: "host system" };

const FULL_V2_HINTS = `# Agent Foundational Toolkit

**Finding code**: start with aft_search; it takes concepts, identifiers, regex and literals. Then aft_outline for structure, aft_zoom for named symbols, read for line ranges. Don't find or read code with grep, find, sed or cat in shell.
**Relationships**: aft_callgraph for callers, impact, and execution or data-flow traces.
**Web pages**: aft_outline with a URL as target, then aft_zoom on a heading.
**Parallel calls**: send independent read-only calls in one response.
**After edits**: run aft_inspect for diagnostics; the project's typecheck and tests are the final check.
**Status bar**: \`[AFT E.. W.. | T..]\` appears when a count changes. E above 0 usually means your last edit broke something; \`?\` means unknown, not zero.
**Commands**: don't pipe test or build output into tail, grep or head; AFT already shortens it. Pass wait: true when you need a long command's result before anything else; a new message from the user detaches the wait. Otherwise a long command moves to the background and a reminder brings its result. Block on it with bash_watch only when nothing else is left; bash_watch with background: true and a pattern tells you when a line appears. Never loop bash_status.

**Hashline edit tags**: Only \`read\` (and accepted AFT \`cat\`/\`head\`/\`tail\` rewrites) mint hashline tags. \`aft_zoom\`, \`aft_outline\`, \`grep\`, \`aft_search\`, and conflict snippets do not. After navigation, call \`read\` on every file and range the patch addresses.`;

async function runHintHook(
  runtime: Awaited<ReturnType<typeof bootV2Runtime>>,
  name: "context" | "compaction",
  offered: Iterable<string>,
) {
  const hook = runtime.sessionHooks.get(name);
  if (!hook) throw new Error(`expected a ${name} hook`);
  const event = {
    sessionID: "s",
    model: { providerID: "p", id: "text" },
    system: [HOST_SYSTEM],
    tools: Object.fromEntries(Array.from(offered, (tool) => [tool, { description: "" }])),
  };
  await Effect.runPromise(hook(event));
  return event.system;
}

test("V2 context keeps the existing workflow guidance bytes when all tools are offered", async () => {
  const runtime = await bootV2Runtime({ edit_mode: "hashline" });
  expect(await runHintHook(runtime, "context", runtime.tools.keys())).toEqual([
    HOST_SYSTEM,
    { type: "text", text: FULL_V2_HINTS },
  ]);
});

test("V2 context and compaction use only offered tools registered by AFT, regardless of tool order", async () => {
  const runtime = await bootV2Runtime({
    edit_mode: "hashline",
    disabled_tools: ["aft_inspect"],
  });
  const offered = ["aft_search", "aft_outline", "shell", "bash_status", "aft_inspect"];
  const expected = `# Agent Foundational Toolkit

**Finding code**: start with aft_search; it takes concepts, identifiers, regex and literals. Don't find or read code with grep, find, sed or cat in shell.
**Parallel calls**: send independent read-only calls in one response.
**Commands**: don't pipe test or build output into tail, grep or head; AFT already shortens it.`;
  for (const name of ["context", "compaction"] as const) {
    for (const order of [offered, [...offered].reverse()]) {
      expect(await runHintHook(runtime, name, order)).toEqual([
        HOST_SYSTEM,
        { type: "text", text: expected },
      ]);
    }
  }
});

test("V2 omits the block when no offered AFT tool can support a hint", async () => {
  const runtime = await bootV2Runtime({ edit_mode: "hashline", disabled_tools: ["bash"] });
  for (const name of ["context", "compaction"] as const) {
    expect(await runHintHook(runtime, name, [])).toEqual([HOST_SYSTEM]);
    expect(await runHintHook(runtime, name, ["shell", "aft_move"])).toEqual([HOST_SYSTEM]);
  }
});

test("V2 omits the hashline hint when either read or grep is not offered", async () => {
  const runtime = await bootV2Runtime({ edit_mode: "hashline" });
  for (const tool of ["read", "grep"]) {
    expect(await runHintHook(runtime, "context", [tool])).toEqual([HOST_SYSTEM]);
  }
});

// The V1 guidance with its tool references renamed to OpenCode 2's `shell`
// and `patch`; nothing else in the block differs from V1.
test("V2 context and compaction inject the V1 workflow guidance under V2 tool names after surface overrides", async () => {
  const runtime = await bootV2Runtime({
    edit_mode: "hashline",
    disabled_tools: ["edit", "aft_inspect"],
  });
  const v1 = buildHintsForRegisteredTools(
    { edit_mode: "hashline" },
    new Set([...runtime.tools.keys()].map(aftToolNameForV2Host)),
    false,
  );
  if (v1 === null) throw new Error("expected a workflow hints block");
  const expected = renameV2ToolReferences(v1);
  expect(expected).not.toBe(v1);
  expect(expected).toContain("cat in shell.");
  expect(runtime.overrides.get("edit_slot_survives")).toBe(false);
  expect(expected).not.toContain("**Hashline edit tags**");
  expect(expected).not.toContain("**Status bar**");
  for (const name of ["context", "compaction"] as const) {
    expect(await runHintHook(runtime, name, runtime.tools.keys())).toEqual([
      HOST_SYSTEM,
      { type: "text", text: expected },
    ]);
  }
});

test("V2 workflow injection is logged only when guidance hooks are registered", async () => {
  const log = spyOn(logger, "log");
  try {
    log.mockClear();
    await bootV2Runtime();
    const guidance = log.mock.calls.filter(([line]) =>
      String(line).startsWith("Workflow hints injected"),
    );
    expect(guidance).toHaveLength(1);
    log.mockClear();
    const registered = new Set(["aft_search"]);
    expect(await Effect.runPromise(registerV2WorkflowHints({}, {}, registered))).toBe(false);
    expect(log.mock.calls).toHaveLength(0);
    const rejected = await Effect.runPromiseExit(
      registerV2WorkflowHints(
        {
          session: { hook: () => Effect.die("registration refused") },
        },
        {},
        registered,
      ),
    );
    expect(rejected._tag).toBe("Failure");
    expect(log.mock.calls).toHaveLength(0);
    // No registered tool can support a hints section on this surface.
    await bootV2Runtime({
      disabled_tools: [
        "aft_outline",
        "aft_zoom",
        "aft_search",
        "aft_callgraph",
        "aft_inspect",
        "bash",
        "grep",
        "read",
      ],
    });
    expect(
      log.mock.calls.some(([line]) => String(line).startsWith("Workflow hints injected")),
    ).toBe(false);
  } finally {
    log.mockRestore();
  }
});
