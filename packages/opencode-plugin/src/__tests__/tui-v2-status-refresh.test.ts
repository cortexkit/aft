/// <reference path="../bun-test.d.ts" />

import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Other suites stub the Solid runtime. Mount both real slots in a clean process.
test("V2 shares passive status across mounted slots and isolates sessions and Locations", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-tui-status-"));
  try {
    const child = spawnSync(
      process.execPath,
      ["--preload", "@opentui/solid/preload", "src/__tests__/fixtures/render-v2-status.tsx"],
      {
        cwd: join(__dirname, "..", ".."),
        env: { ...process.env, OPENCODE_TUI_PREFERENCES_FILE: join(dir, "prefs.jsonc") },
        encoding: "utf8",
        timeout: 30_000,
      },
    );
    if (child.error) throw child.error;
    if (child.status !== 0) throw new Error(child.stderr || `Render exited ${child.status}`);
    expect(child.stdout).toContain("status checks passed");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 45_000);
