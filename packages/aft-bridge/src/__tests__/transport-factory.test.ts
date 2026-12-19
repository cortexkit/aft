import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  type BindIdentity,
  type ControlPush,
  type RouteHandle,
  type RouteOpenOptions,
  type RouteTarget,
  SubcClient,
} from "@cortexkit/subc-client";

import { RevivableTransportPool } from "../revivable-transport.js";
import type { SubcClientLike } from "../subc-transport.js";
import { createAftTransportPool } from "../transport-factory.js";

describe("createAftTransportPool", () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "aft-transport-factory-"));
  });
  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  const baseOpts = () => ({
    harness: "opencode",
    binaryPath: "/nonexistent/aft", // never spawned in these tests
    poolOptions: {} as never,
    configOverrides: {},
  });

  test("no subc.connection_file ⇒ standalone transport behind the ownership layer (the default)", async () => {
    const pool = await createAftTransportPool(baseOpts());
    expect(pool).toBeInstanceOf(RevivableTransportPool);
    await pool.shutdown();
  });

  test("empty/whitespace subc.connection_file ⇒ standalone (not subc)", async () => {
    const pool = await createAftTransportPool({ ...baseOpts(), subcConnectionFile: "   " });
    expect(pool).toBeInstanceOf(RevivableTransportPool);
    await pool.shutdown();
  });

  test("present + existing connection file ⇒ SubcTransportPool", async () => {
    const connFile = join(dir, "subc-connection.json");
    writeFileSync(connFile, JSON.stringify({ port: 1, token: "x" }));
    const pool = await createAftTransportPool({
      ...baseOpts(),
      subcConnectionFile: connFile,
    });
    expect(pool).toBeInstanceOf(RevivableTransportPool);
    await pool.shutdown();
  });

  for (const harness of ["opencode", "pi"]) {
    test(`${harness} opens only unscoped AFT tool and background routes`, async () => {
      const connectionFile = join(dir, "subc-connection.json");
      writeFileSync(connectionFile, "{}");
      const opens: Array<{ target: RouteTarget; identity: BindIdentity; opts?: RouteOpenOptions }> =
        [];
      const requestedChannels: number[] = [];
      const subscribed = Promise.withResolvers<number>();
      const closed = Promise.withResolvers<void>();
      let onControlPush: ((push: ControlPush) => void) | undefined;
      const client: SubcClientLike = {
        async routeOpen(target, identity, opts) {
          opens.push({ target, identity, opts });
          return { channel: opens.length, epoch: 1 } as RouteHandle;
        },
        async request(route) {
          requestedChannels.push(route.channel);
          return { structuredContent: { success: true, text: "ok" } };
        },
        subscribe(route) {
          subscribed.resolve(route.channel);
          return { closed: closed.promise, unsubscribe: closed.resolve };
        },
        async closeRouteChannel() {},
        close() {},
      };
      const connect = spyOn(SubcClient, "connect").mockImplementation(async (opts) => {
        onControlPush = opts.onControlPush;
        return client as unknown as SubcClient;
      });
      try {
        const pool = await createAftTransportPool({
          harness,
          binaryPath: null,
          poolOptions: {},
          configOverrides: {},
          subcConnectionFile: connectionFile,
          subcConsumerIdentity: null,
          onBgEventsNudge: () => {},
        });
        try {
          const bridge = pool.getBridge(dir);
          await bridge.toolCall("head", "read", {});
          const bgChannel = await subscribed.promise;
          expect(opens).toHaveLength(2);
          expect(requestedChannels).toHaveLength(1);
          const [toolChannel] = requestedChannels;
          expect(toolChannel).not.toBe(bgChannel);

          // A daemon route-close push still retires the affected cached tool route.
          expect(onControlPush).toBeDefined();
          onControlPush?.({ op: "route.closed", body: { channels: [toolChannel] } });
          await bridge.toolCall("head", "read", {});
          expect(requestedChannels).toEqual([toolChannel, 3]);

          for (const open of opens) {
            expect(open.target).toEqual({ kind: "tool_provider", module_id: "aft" });
            expect(open.identity).toMatchObject({ harness, session: "head" });
            expect(open.opts).toEqual({ consumerIdentity: null });
          }
        } finally {
          await pool.shutdown();
        }
      } finally {
        connect.mockRestore();
      }
    });
  }

  test("present but MISSING connection file ⇒ FAILS LOUD (no silent downgrade)", async () => {
    const missing = join(dir, "does-not-exist.json");
    await expect(
      createAftTransportPool({ ...baseOpts(), subcConnectionFile: missing }),
    ).rejects.toThrow(/no subc.*connection file exists/i);
  });

  test("the fail-loud error names the path and the remedy", async () => {
    const missing = join(dir, "absent.json");
    let message = "";
    try {
      await createAftTransportPool({ ...baseOpts(), subcConnectionFile: missing });
    } catch (err) {
      message = err instanceof Error ? err.message : String(err);
    }
    expect(message).toContain(missing);
    expect(message).toContain("Start the Subconscious daemon");
    expect(message).toContain("remove subc.connection_file");
  });
});
