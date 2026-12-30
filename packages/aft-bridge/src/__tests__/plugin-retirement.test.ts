import { afterEach, beforeEach, describe, expect, mock, spyOn, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { SocketClosedError, SubcClient, SubcError } from "@cortexkit/subc-client";
import { BinaryBridge } from "../bridge.js";
import { notifyPluginRetirementOnce } from "../plugin-retirement.js";
import type { AftTransportPool } from "../transport.js";
import { createAftTransportPool } from "../transport-factory.js";
import { TEST_OTHER_ROOT, TEST_PROJECT_ROOT } from "./subc-test-roots.js";
import { RetirementStandIn } from "./test-utils/retirement-stand-in.js";

describe("plugin retirement", () => {
  let directory: string;
  let pool: AftTransportPool;

  beforeEach(() => {
    directory = mkdtempSync(join(tmpdir(), "aft-plugin-retirement-"));
  });

  afterEach(async () => {
    await pool?.shutdown();
    mock.restore();
    rmSync(directory, { recursive: true, force: true });
  });

  async function setup(
    resolveBinary = mock(async (): Promise<string | null> => "/aft/plugin"),
    notify = mock(() => {}),
  ) {
    const connectionFile = join(directory, "connection.json");
    writeFileSync(connectionFile, "{}");
    const standalone = spyOn(BinaryBridge.prototype, "toolCall").mockResolvedValue({
      success: true,
      text: "own program",
    });
    const options = {
      harness: "opencode",
      subcConnectionFile: connectionFile,
      binaryPath: null,
      configOverrides: {},
      poolOptions: {},
      pluginRetirement: { resolveBinary, notify },
    };
    pool = await createAftTransportPool(options);
    return { standalone, resolveBinary, notify, options };
  }

  const tool = (id: string, root = TEST_PROJECT_ROOT) =>
    pool.getBridge(root).toolCall(id, "read", { path: `${id}.txt` });

  test.each([
    "0.82.0",
    "1.0.0-alpha.1",
    "1.0.0",
    "2.1.0",
  ])("catalog version %s chooses the carrier before the bind", async (version) => {
    const service = new RetirementStandIn(version);
    const connect = spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
    const { notify, resolveBinary, standalone } = await setup();
    const retired = version !== "0.82.0";
    for (const root of [TEST_PROJECT_ROOT, TEST_OTHER_ROOT]) {
      expect((await tool("first", root)).text).toBe(retired ? "own program" : "service");
    }
    expect(service.catalogRequests).toEqual(["aft"]);
    expect(service.binds).toHaveLength(retired ? 0 : 2);
    expect(service.requests).toHaveLength(retired ? 0 : 2);
    expect(connect).toHaveBeenCalledTimes(1);
    expect(standalone).toHaveBeenCalledTimes(retired ? 2 : 0);
    expect(resolveBinary).toHaveBeenCalledTimes(retired ? 1 : 0);
    expect(notify).toHaveBeenCalledTimes(retired ? 1 : 0);
  });

  test.each([
    "plugin_retired",
    "forbidden",
  ])("treats bind code %s independently of the catalog", async (code) => {
    const service = new RetirementStandIn();
    service.bindError = new SubcError("cannot bind", code);
    spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
    const { standalone, notify } = await setup();
    if (code === "plugin_retired") {
      expect((await tool("bind")).text).toBe("own program");
      expect(notify).toHaveBeenCalledTimes(1);
    } else {
      await expect(tool("bind")).rejects.toThrow("cannot bind");
      expect(standalone).not.toHaveBeenCalled();
      expect(notify).not.toHaveBeenCalled();
    }
    expect(service.binds).toHaveLength(1);
    expect(service.requests).toEqual([]);
  });

  test("an unreachable service does not start the plugin's program", async () => {
    spyOn(SubcClient, "connect").mockRejectedValue(new Error("ECONNREFUSED"));
    const { resolveBinary, notify } = await setup();
    await expect(tool("offline")).rejects.toThrow("ECONNREFUSED");
    expect(resolveBinary).not.toHaveBeenCalled();
    expect(notify).not.toHaveBeenCalled();
  });

  test("waiting calls share one switch and each goes to its own program exactly once", async () => {
    const service = new RetirementStandIn("1.0.0-alpha.1");
    const catalog = Promise.withResolvers<void>();
    service.beforeCatalog = () => catalog.promise;
    spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
    const binary = Promise.withResolvers<string>();
    const resolving = Promise.withResolvers<void>();
    const { resolveBinary, standalone } = await setup(
      mock(() => {
        resolving.resolve();
        return binary.promise;
      }),
    );
    const first = tool("first");
    const second = tool("second", TEST_OTHER_ROOT);
    catalog.resolve();
    await resolving.promise;
    const third = tool("third");
    expect(standalone).not.toHaveBeenCalled();
    binary.resolve("/aft/plugin");
    expect((await Promise.all([first, second, third])).map((reply) => reply.text)).toEqual([
      "own program",
      "own program",
      "own program",
    ]);
    expect(service.requests).toEqual([]);
    expect(resolveBinary).toHaveBeenCalledTimes(1);
    expect(standalone.mock.calls.map(([session]) => session).sort()).toEqual([
      "first",
      "second",
      "third",
    ]);
  });

  test("reconnecting after an upgrade switches, but a dispatched call is not replayed", async () => {
    const old = new RetirementStandIn("0.82.0");
    const upgraded = new RetirementStandIn("1.0.0");
    const connect = spyOn(SubcClient, "connect")
      .mockResolvedValueOnce(old.asClient())
      .mockResolvedValue(upgraded.asClient());
    const { standalone, notify } = await setup();
    expect((await tool("before")).text).toBe("service");
    old.requestError = new SocketClosedError("service socket broke");
    await expect(tool("dispatched")).rejects.toThrow("service socket broke");
    expect((await tool("after")).text).toBe("own program");
    expect((await tool("later")).text).toBe("own program");
    expect(old.requests).toHaveLength(2);
    expect(upgraded.binds).toEqual([]);
    expect(connect).toHaveBeenCalledTimes(2);
    expect(standalone.mock.calls.map(([session]) => session)).toEqual(["after", "later"]);
    expect(notify).toHaveBeenCalledTimes(1);
  });

  test("a missing standalone binary names both facts without retrying the service", async () => {
    const service = new RetirementStandIn("2.1.0");
    const connect = spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
    await setup(mock(async () => null));
    await expect(tool("first")).rejects.toThrow(/reported 2\.1\.0.*not found or downloaded/);
    await expect(tool("again")).rejects.toThrow(/reported 2\.1\.0.*not found or downloaded/);
    expect(connect).toHaveBeenCalledTimes(1);
  });

  test("a second project does not reconnect or repeat the app notice", async () => {
    const service = new RetirementStandIn("1.0.0");
    const connect = spyOn(SubcClient, "connect").mockResolvedValue(service.asClient());
    const deliver = mock(() => {});
    const { options } = await setup(
      undefined,
      mock(() => notifyPluginRetirementOnce(directory, deliver)),
    );
    await tool("first");
    const sibling = await createAftTransportPool(options);
    try {
      expect((await sibling.getBridge(TEST_OTHER_ROOT).toolCall("second", "read")).text).toBe(
        "own program",
      );
      expect(connect).toHaveBeenCalledTimes(1);
      expect(deliver).toHaveBeenCalledTimes(1);
    } finally {
      await sibling.shutdown();
    }
  });
});
