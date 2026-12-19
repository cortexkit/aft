import { expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { BindIdentity, RouteHandle } from "@cortexkit/subc-client";
import { RevivableTransportPool } from "../revivable-transport.js";
import { type SubcClientLike, SubcTransportPool } from "../subc-transport.js";

function fixtureClient() {
  const opens: BindIdentity[] = [];
  const client = {
    routeOpen: async (_target: unknown, identity: BindIdentity) => {
      opens.push(identity);
      return { channel: opens.length, epoch: 1 } as RouteHandle;
    },
    request: async () => ({ structuredContent: { success: true, text: "ok" } }),
    subscribe: () => ({ unsubscribe() {} }),
    closeRouteChannel: async () => {},
    close() {},
  } satisfies SubcClientLike;
  return { client, opens };
}

function makePool(client: SubcClientLike) {
  return new SubcTransportPool({
    connectionFile: "/unused/connection.json",
    harness: "opencode",
    connect: async () => client,
  });
}

test("A14 dispatch canonicalizes once and retains fresh root stats", async () => {
  const rawRoot = fs.mkdtempSync(join(tmpdir(), "aft-a14-root-"));
  // macOS temp paths can alias /private/var; resolve the expected identity before counting request work.
  const root = fs.realpathSync(rawRoot);
  const { client, opens } = fixtureClient();
  const pool = new RevivableTransportPool(makePool(client), async () => makePool(client));
  const realpaths = spyOn(fs, "realpathSync");
  const stats = spyOn(fs, "statSync");
  try {
    for (let i = 0; i < 10; i++) {
      expect((await pool.toolCall(rawRoot, { sessionID: "resumed" }, "read")).text).toBe("ok");
    }
    expect(opens[0].project_root).toBe(root);
    expect(stats.mock.calls.length).toBeGreaterThanOrEqual(10);
    expect(realpaths.mock.calls.length).toBe(10);
    fs.rmSync(root, { recursive: true });
    await expect(pool.toolCall(rawRoot, { sessionID: "resumed" }, "read")).rejects.toThrow();
    fs.mkdirSync(root);
    expect((await pool.toolCall(rawRoot, { sessionID: "resumed" }, "read")).text).toBe("ok");
  } finally {
    stats.mockRestore();
    realpaths.mockRestore();
    await pool.shutdown();
    fs.rmSync(root, { recursive: true, force: true });
  }
});
