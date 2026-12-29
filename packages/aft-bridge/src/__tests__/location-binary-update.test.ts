import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { acquireBridge, getBridgeLifecycleTopology, releaseBridge } from "../location-lifecycle.js";
import type { AftTransportPool } from "../transport.js";
import { acquireLegacyLocation } from "./fixtures/legacy-location-owner.js";
import { cachedExecutable } from "./test-utils/cached-executable.js";

const options = (binaryPath: string) => ({
  binaryPath,
  harness: "opencode",
  poolOptions: { idleTimeoutMs: Infinity, timeoutMs: 8_000 },
  configOverrides: {},
});

function program(label: string): string {
  return cachedExecutable(String.raw`#!/usr/bin/env node
const fs = require('node:fs');
const label = ${JSON.stringify(label)};
const write = (value) => process.stdout.write(JSON.stringify(value) + '\n');
const lines = require('node:readline').createInterface({ input: process.stdin });
lines.on('line', (line) => {
  const req = JSON.parse(line);
  const reply = () => write({ id: req.id, success: true, warnings: [], binary: label, pid: process.pid });
  if (req.command === 'hold') {
    write({ type: 'progress', request_id: req.id, kind: 'stdout', chunk: 'held' });
    const timer = setInterval(() => {
      if (!fs.existsSync('resume')) return;
      clearInterval(timer);
      reply();
    }, 10);
    return;
  }
  if (req.command === 'resume') fs.writeFileSync('resume', '');
  reply();
});
process.stdin.once('end', () => {
  fs.writeFileSync(label + '-eof', String(process.pid));
  process.exit(0);
});
`);
}

test.skipIf(process.platform === "win32")(
  "another module copy starts the new binary without moving a live Location or call",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "aft-live-update-"));
    const leases: AftTransportPool[] = [];
    try {
      const oldBinary = program("old");
      const newBinary = program("new");
      // Load the second copy from a different file, as the host does for an
      // updated plugin bundle. Bun treats import URL queries as the same module.
      const bundle = await Bun.build({
        entrypoints: [join(import.meta.dir, "../location-lifecycle.ts")],
        outdir: root,
        naming: "updated.mjs",
        target: "bun",
      });
      expect(bundle.success).toBe(true);
      const updated: typeof import("../location-lifecycle.js") = await import(
        join(root, "updated.mjs")
      );
      expect(updated.acquireBridge).not.toBe(acquireBridge);
      const old = await acquireBridge(root, options(oldBinary));
      leases.push(old);
      const oldBridge = old.getBridge(root);
      const before = await oldBridge.send("ping");
      expect(before.binary).toBe("old");
      const started = Promise.withResolvers<void>();
      const result = oldBridge.send("hold", {}, { onProgress: () => started.resolve() });
      // Let a transport error also settle the barrier instead of timing out there.
      void result.catch(started.reject);
      await started.promise;

      const current = await updated.acquireBridge(root, options(newBinary));
      const shared = await acquireBridge(root, options(newBinary));
      leases.push(current, shared);
      expect(current.getBridge(root)).toBe(shared.getBridge(root));
      expect(current.getBridge(root)).not.toBe(oldBridge);
      const after = await current.getBridge(root).send("resume");
      expect(after.binary).toBe("new");
      expect(after.pid).not.toBe(before.pid);
      expect(await result).toMatchObject({ binary: "old", pid: before.pid });
      expect(old.getActiveBridgeForRoot(root)).toBe(oldBridge);
      expect(current.getActiveBridgeForRoot(root)).toBe(shared.getActiveBridgeForRoot(root));
      expect(getBridgeLifecycleTopology()).toMatchObject({ daemonProcesses: 2, locations: 3 });
      await releaseBridge(old);
      expect(old.isShutdown()).toBe(true);
      expect(() => process.kill(Number(before.pid), 0)).toThrow(/ESRCH/);
      expect(getBridgeLifecycleTopology()).toMatchObject({ daemonProcesses: 1, locations: 2 });
      expect(await shared.getBridge(root).send("ping")).toMatchObject({
        binary: "new",
        pid: after.pid,
      });
    } finally {
      await Promise.all(leases.map(releaseBridge));
      rmSync(root, { recursive: true, force: true });
    }
  },
  20_000,
);

test.skipIf(process.platform === "win32")(
  "an already-running legacy module can still acquire and release the same folder",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "aft-legacy-location-"));
    const legacyBinary = program("legacy");
    const original = await acquireLegacyLocation(root, legacyBinary);
    let current: AftTransportPool | undefined;
    let other: Awaited<ReturnType<typeof acquireLegacyLocation>> | undefined;
    try {
      current = await acquireBridge(root, options(program("new")));
      other = await acquireLegacyLocation(root, legacyBinary);
      expect(original.pool).toBe(other.pool);
      expect(await current.getBridge(root).send("ping")).toMatchObject({ binary: "new" });
      expect(await original.pool.getBridge(root).send("ping")).toMatchObject({ binary: "legacy" });
      expect(getBridgeLifecycleTopology()).toMatchObject({ daemonProcesses: 2, locations: 3 });
      await original.release();
      expect(other.pool.isShutdown()).toBe(false);
      await other.release();
      expect(original.pool.isShutdown()).toBe(true);
      expect(current.isShutdown()).toBe(false);
    } finally {
      await Promise.all([original.release(), other?.release(), current && releaseBridge(current)]);
      rmSync(root, { recursive: true, force: true });
    }
  },
  20_000,
);

test.skipIf(process.platform === "win32")(
  "host exit closes the children of both registries",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "aft-location-exit-"));
    const labels = ["legacy", "old", "new"];
    try {
      const child = spawnSync(
        process.execPath,
        [
          join(import.meta.dir, "fixtures", "location-exit-harness.ts"),
          root,
          ...labels.map(program),
        ],
        { encoding: "utf8", timeout: 10_000 },
      );
      expect(child.error).toBeUndefined();
      if (child.status !== 0) throw new Error(`Host exited with ${child.status}: ${child.stderr}`);
      expect(child.stdout).toContain(JSON.stringify(labels));
      const deadline = Date.now() + 5_000;
      const sawEof = () => labels.filter((label) => existsSync(join(root, `${label}-eof`)));
      while (sawEof().length < labels.length && Date.now() < deadline) await Bun.sleep(20);
      expect(sawEof()).toEqual(labels);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
  20_000,
);
