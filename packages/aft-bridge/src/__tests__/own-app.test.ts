import { expect, spyOn, test } from "bun:test";
import * as fs from "node:fs/promises";
import { mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "../child-process.js";
import { type OwnApp, readOwnApp } from "../own-app.js";
import { withEnv } from "./test-utils/env-guard.js";

const now = 1798560000000;
const moving = {
  kind: "step-aside",
  message:
    "Setup is moving your data to the new CortexKit plugin. Close this window and open it again when Setup is done.",
};
const newPlugin = {
  kind: "step-aside",
  message: "The new CortexKit plugin does this now. You can remove this one from your settings.",
};
const vectors = fileURLToPath(new URL("../../../../test-vectors/own-app-v1/", import.meta.url));

async function withDataHome(app: OwnApp, run: (marker: string, dir: string) => Promise<void>) {
  const dir = await mkdtemp(join(tmpdir(), "aft-own-app-"));
  try {
    const markers = join(dir, "cortexkit", "setup", "own-apps");
    await mkdir(markers, { recursive: true });
    await withEnv({ XDG_DATA_HOME: dir }, () => run(join(markers, `${app}.json`), dir));
  } finally {
    await rm(dir, { force: true, recursive: true });
  }
}

test.each([
  ["moving.json", "opencode2", "/home/sam/.config/opencode", moving],
  ["new-plugin.json", "opencode2", "/home/sam/.config/opencode", newPlugin],
  ["new-plugin-only-magic-context.json", "pi", "/home/sam/.pi/agent", { kind: "continue" }],
  ["expired.json", "opencode2", "/home/sam/.config/opencode", { kind: "continue" }],
  ["far-future.json", "opencode2", "/home/sam/.config/opencode", { kind: "continue" }],
] as const)("decides from %s at the specified time", async (file, app, settings, expected) => {
  await withDataHome(app, async (marker) => {
    await writeFile(marker, await Bun.file(join(vectors, file)).text());
    expect(await readOwnApp(app, settings, now)).toEqual(expected);
  });
});

test.each([
  ["opencode2", "/home/sam/.config/opencode", "@cortexkit/aft-opencode"],
  ["pi", "/home/sam/.pi/agent", "@cortexkit/aft-pi"],
] as const)("tells the new plugin in %s when it steps aside, and only then", async (app, settings, name) => {
  const shared = globalThis as Record<symbol, unknown>;
  const key = Symbol.for("cortexkit.steps-aside/v1");
  const before = shared[key];
  try {
    const others = new Set(["@cortexkit/opencode-magic-context"]);
    for (const known of [undefined, others]) {
      shared[key] = known;
      await withDataHome(app, async (marker) => {
        await readOwnApp(app, settings, now);
        expect(shared[key]).toBe(known);
        await writeFile(
          marker,
          JSON.stringify({ ...ownership(settings), app, config_dirs: [settings] }),
        );
        await readOwnApp(app, settings, now);
      });
      expect(shared[key]).toEqual(new Set([...(known ?? []), name]));
    }
    expect(shared[key]).toBe(others);
  } finally {
    if (before === undefined) delete shared[key];
    else shared[key] = before;
  }
});

const ownership = (settings: string) => ({
  schema: "ck.own-app/v1",
  app: "pi",
  state: "new_plugin",
  parts: ["aft"],
  config_dirs: [settings],
  since_ms: now,
});

test("works as today with no file, a different app or settings folder, or an unexpected schema or state", async () => {
  await withDataHome("pi", async (marker, settings) => {
    expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
    for (const change of [
      { app: "opencode2" },
      { config_dirs: [join(settings, "other")] },
      { config_dirs: ["relative"] },
      { state: "future_state" },
      { schema: "ck.own-app/v2" },
      { since_ms: "now" },
    ]) {
      await writeFile(marker, JSON.stringify({ ...ownership(settings), ...change }));
      expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
    }
  });
});

test("ignores unknown members and compares resolved settings paths", async () => {
  await withDataHome("pi", async (marker, dir) => {
    const settings = join(dir, "settings");
    const link = join(dir, "linked-settings");
    await mkdir(settings);
    await symlink(settings, link, process.platform === "win32" ? "junction" : "dir");
    for (const entry of [`${settings}/`, link]) {
      await writeFile(
        marker,
        JSON.stringify({
          ...ownership(entry),
          parts: ["added-later", "aft"],
          added_later: { value: true },
        }),
      );
      expect(await readOwnApp("pi", settings, now)).toEqual(newPlugin);
    }
  });
});

test("falls back to the spelling of a missing settings folder, ignoring case only on Windows", async () => {
  await withDataHome("pi", async (marker, dir) => {
    const settings = join(dir, "missing");
    await writeFile(marker, JSON.stringify(ownership(settings)));
    expect(await readOwnApp("pi", settings, now)).toEqual(newPlugin);
    expect((await readOwnApp("pi", `${settings}/`, now)).kind).toBe("continue");
    const upperCase = await readOwnApp("pi", settings.toUpperCase(), now);
    expect(upperCase.kind).toBe(process.platform === "win32" ? "step-aside" : "continue");
  });
});

test("a stalled filesystem lookup does not hold up the ownership decision", async () => {
  await withDataHome("pi", async (marker, settings) => {
    await writeFile(marker, JSON.stringify(ownership(settings)));
    let finishLookup: (path: string) => void = () => {};
    const lookup = spyOn(fs, "realpath").mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          finishLookup = resolve;
        }),
    );
    try {
      expect(await readOwnApp("pi", settings, now)).toEqual({
        kind: "continue",
        debug: "Setup ownership check timed out",
      });
      expect(lookup).toHaveBeenCalledTimes(1);
    } finally {
      finishLookup(settings);
      lookup.mockRestore();
    }
  });
});

test("accepts a move exactly ten minutes away but not just expired or too far ahead", async () => {
  await withDataHome("pi", async (marker, settings) => {
    for (const [offset, expected] of [
      [0, "continue"],
      [600_000, "step-aside"],
      [600_001, "continue"],
    ] as const) {
      await writeFile(
        marker,
        JSON.stringify({ ...ownership(settings), state: "moving", until_ms: now + offset }),
      );
      expect((await readOwnApp("pi", settings, now)).kind).toBe(expected);
    }
  });
});

test("reads at most 16 KiB and ignores broken JSON or a directory", async () => {
  await withDataHome("pi", async (marker, settings) => {
    const json = JSON.stringify(ownership(settings));
    const limit = 16 * 1024;
    await writeFile(marker, json.padEnd(limit));
    expect(await readOwnApp("pi", settings, now)).toEqual(newPlugin);
    await writeFile(marker, json.padEnd(limit + 1));
    expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
    await writeFile(marker, "{");
    expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
    await rm(marker);
    await mkdir(marker);
    expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
  });
});

test.skipIf(process.platform === "win32")(
  "does not follow a marker symlink or block on a FIFO",
  async () => {
    await withDataHome("pi", async (marker, settings) => {
      const target = join(settings, "owned.json");
      await writeFile(target, JSON.stringify(ownership(settings)));
      await symlink(target, marker);
      expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
      await rm(marker);
      expect(spawnSync("mkfifo", [marker]).status).toBe(0);
      expect((await readOwnApp("pi", settings, now)).kind).toBe("continue");
    });
  },
);
