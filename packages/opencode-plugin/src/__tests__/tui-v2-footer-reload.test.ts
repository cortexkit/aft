/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

/**
 * End-to-end OpenCode 2 footer reload tests with the REAL `setupV2Tui` footer
 * mounted in OpenTUI's test renderer and REAL `makeServerEffect` server reloads
 * (see `fixtures/render-v2-footer-reload.tsx`).
 *
 * The mounted footer stays subscribed to the Location's RPC event stream across
 * server plugin reloads with zero manual `getStatus` reads from the harness.
 */

const FRAME_SEPARATOR = "=====frame=====";
const RENDER_PROCESS_TIMEOUT_MS = 30_000;
const TEST_TIMEOUT_MS = 45_000;

let dir: string;
let prefsFile: string;

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "aft-tui-footer-reload-test-"));
  prefsFile = join(dir, "tui-preferences.jsonc");
});

afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

async function runScenario(scenario: string): Promise<Map<string, string[]>> {
  const child = spawn(
    process.execPath,
    [
      "--preload",
      "@opentui/solid/preload",
      join(__dirname, "fixtures", "render-v2-footer-reload.tsx"),
    ],
    {
      cwd: join(__dirname, "..", ".."),
      env: {
        ...process.env,
        OPENCODE_TUI_PREFERENCES_FILE: prefsFile,
        AFT_RELOAD_SCENARIO: scenario,
      },
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  let stdout = "";
  let stderr = "";
  child.stdout?.setEncoding("utf8");
  child.stderr?.setEncoding("utf8");
  child.stdout?.on("data", (chunk: string) => {
    stdout += chunk;
  });
  child.stderr?.on("data", (chunk: string) => {
    stderr += chunk;
  });

  const output = await new Promise<string>((resolve, reject) => {
    const describeOutput = () =>
      `stderr: ${stderr.trim() || "(empty)"}; stdout: ${stdout.trim() || "(empty)"}`;
    const timeout = setTimeout(() => {
      child.kill("SIGKILL");
      reject(
        new Error(
          `footer reload child timed out after ${RENDER_PROCESS_TIMEOUT_MS}ms; ${describeOutput()}`,
        ),
      );
    }, RENDER_PROCESS_TIMEOUT_MS);
    child.once("error", (error) => {
      clearTimeout(timeout);
      reject(new Error(`footer reload child failed to start: ${error.message}`));
    });
    child.once("close", (code, signal) => {
      clearTimeout(timeout);
      if (code !== 0) {
        reject(
          new Error(
            `footer reload child exited with code ${code ?? "null"}${signal ? ` and signal ${signal}` : ""}; ${describeOutput()}`,
          ),
        );
        return;
      }
      resolve(stdout);
    });
  });

  const frames = new Map<string, string[]>();
  for (const chunk of output.split(`\n${FRAME_SEPARATOR}\n`)) {
    const lines = chunk.split("\n");
    const header = lines[0]?.trim() ?? "";
    expect(header.startsWith("LABEL:")).toBe(true);
    const label = header.slice("LABEL:".length);
    const body = lines.slice(1).map((line) => line.trim());
    frames.set(label, body);
  }
  return frames;
}

function footerLines(frame: string[] | undefined, raw = false): string[] {
  expect(frame).toBeDefined();
  const lines = frame!;
  const above = lines.indexOf("above");
  const below = lines.indexOf("below");
  expect(above).toBeGreaterThan(-1);
  expect(below).toBeGreaterThan(above);
  const between = lines.slice(above + 1, below);
  return raw ? between : between.filter((line) => line.length > 0);
}

describe("the OpenCode 2 prompt footer across server plugin reloads", () => {
  test(
    "keeps the real footer mounted across server reload: clears stale counts when cold, shows fresh counts when warm, and keeps the second Location live",
    async () => {
      const frames = await runScenario("reload-warm-to-cold-and-back");
      expect(footerLines(frames.get("cold-a"), true)).toEqual([]);
      expect(footerLines(frames.get("cold-b"), true)).toEqual([]);
      expect(footerLines(frames.get("warm-a"))).toEqual(["AFT E1 W0 | T0"]);
      expect(footerLines(frames.get("warm-b"))).toEqual(["AFT E2 W0 | T0"]);
      expect(footerLines(frames.get("reloaded-cold-a"), true)).toEqual([]);
      expect(footerLines(frames.get("reloaded-still-b"))).toEqual(["AFT E2 W0 | T0"]);
      expect(footerLines(frames.get("recovered-a"))).toEqual(["AFT E11 W0 | T0"]);
      expect(footerLines(frames.get("updated-b"))).toEqual(["AFT E22 W0 | T0"]);
      expect(footerLines(frames.get("evicted-a"), true)).toEqual([]);
      expect(footerLines(frames.get("reactivated-a"))).toEqual(["AFT E15 W0 | T0"]);
    },
    TEST_TIMEOUT_MS,
  );

  test(
    "reloading from a warm start into invalid config automatically shows AFT config error on the mounted footer while the second Location stays live",
    async () => {
      const frames = await runScenario("reload-warm-into-config-error");
      expect(footerLines(frames.get("warm-a"))).toEqual(["AFT E3 W0 | T0"]);
      expect(footerLines(frames.get("warm-b"))).toEqual(["AFT E4 W0 | T0"]);
      expect(footerLines(frames.get("config-error-a"))).toEqual(["AFT config error"]);
      expect(footerLines(frames.get("still-live-b"))).toEqual(["AFT E44 W0 | T0"]);
    },
    TEST_TIMEOUT_MS,
  );

  test(
    "starting with invalid config, then fixing it and reloading automatically clears the error on the mounted footer and allows recovery",
    async () => {
      const frames = await runScenario("start-config-error-then-fix-and-reload");
      expect(footerLines(frames.get("initial-error-a"))).toEqual(["AFT config error"]);
      expect(footerLines(frames.get("warm-b"))).toEqual(["AFT E8 W0 | T0"]);
      expect(footerLines(frames.get("cleared-cold-a"), true)).toEqual([]);
      expect(footerLines(frames.get("recovered-warm-a"))).toEqual(["AFT E7 W0 | T0"]);
      expect(footerLines(frames.get("still-live-b"))).toEqual(["AFT E88 W0 | T0"]);
    },
    TEST_TIMEOUT_MS,
  );
});
