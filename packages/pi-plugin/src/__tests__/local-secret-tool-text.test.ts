import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import type { BinaryBridge } from "@cortexkit/aft-bridge";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { registerBashTool } from "../tools/bash.js";
import type { PluginContext } from "../types.js";

const APPROVED =
  "Commands that ask for a password or key (sudo, ssh, git over HTTPS) get it only after the user approves each use on their phone or desktop. The secret never enters the shell or its output. Put sudo as a plain word at the start of the command, with literal arguments; the shell cannot build a sudo command from variables or substitutions.";

for (const enabled of [false, true]) {
  test(`Pi local-secret bash catalog bytes ${enabled ? "on" : "off"}`, () => {
    const tools = new Map<
      string,
      { parameters: { properties: Record<string, unknown> }; description: string }
    >();
    const api = {
      registerTool: (tool: {
        name: string;
        parameters: { properties: Record<string, unknown> };
        description: string;
      }) => tools.set(tool.name, tool),
    } as unknown as ExtensionAPI;
    const ctx = {
      pool: {
        getBridge: () => ({ send: async () => ({ success: true }) }) as unknown as BinaryBridge,
      },
      config: {
        disabled_tools: [],
        sandbox: { profile: { head: "strict" } },
        ...(enabled ? { secrets: { local: { enabled: true } } } : {}),
      },
      storageDir: "/tmp/aft-subc-schema",
    } as unknown as PluginContext;
    registerBashTool(api, ctx);
    const bash = tools.get("bash")!;
    const bytes = JSON.stringify({ schema: bash.parameters, description: bash.description });
    expect(createHash("sha256").update(bytes).digest("hex")).toBe(
      enabled
        ? "d2b96e919631666d0f00af736dc113383391c5d3c3ab3e234ad20c8a2f33e9cf"
        : "01fb2b9e3f7ecd483e4d97a0d515a004b145b86bbae1c9188dcfaa2d593c8f70",
    );
    expect(Object.hasOwn(bash.parameters.properties, "sudo")).toBe(enabled);
    expect(bash.description.includes(APPROVED)).toBe(enabled);
    registerBashTool(api, ctx, false, "powershell", false, "powershell");
    expect(Object.hasOwn(tools.get("powershell")!.parameters.properties, "sudo")).toBe(false);
    expect(tools.get("powershell")!.description.includes(APPROVED)).toBe(false);
  });
}
