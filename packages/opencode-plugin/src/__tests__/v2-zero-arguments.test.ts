import { expect, test } from "bun:test";
import type { ToolDefinition } from "@opencode-ai/plugin";
import { tool } from "@opencode-ai/plugin";

import { optionalInt } from "../tools/_shared.js";
import { projectV2Tool } from "../tools/definitions/v2.js";

const z = tool.schema;

async function check(value: unknown) {
  const definition = {
    description: "Probe",
    args: {
      batch: z.array(z.string()).min(1),
      contextLines: optionalInt(1, 100),
      offset: optionalInt(0, 100),
      topK: z.number().positive().optional(),
      line: z.number().int().min(1),
    },
    execute: async () => "",
  } as unknown as ToolDefinition;
  const { input } = projectV2Tool("aft_zoom", definition, { directory: "/tmp" });
  return await input["~standard"].validate(value);
}

test("a 0 for an optional number above 0 counts as not given", async () => {
  expect(await check({ batch: ["a"], line: 2, contextLines: 0, offset: 0, topK: 0 })).toEqual({
    value: { batch: ["a"], line: 2, offset: 0 },
  });
});

test("other values outside the limits are still refused", async () => {
  for (const value of [
    { batch: ["a"], line: 2, contextLines: -1 },
    { batch: ["a"], line: 2, contextLines: 101 },
    { batch: ["a"], line: 0 },
    { batch: [], line: 2, contextLines: 0 },
    null,
    "text",
  ]) {
    expect((await check(value)).issues?.length).toBeGreaterThan(0);
  }
});

test("a given number stays", async () => {
  expect(await check({ batch: ["a"], line: 1, contextLines: 1 })).toEqual({
    value: { batch: ["a"], line: 1, contextLines: 1 },
  });
});
