import { afterEach, describe, expect, test } from "bun:test";
import { type AftConfig, remoteRunsOffered } from "../config.js";

const platform = Object.getOwnPropertyDescriptor(process, "platform") as PropertyDescriptor;

afterEach(() => {
  Object.defineProperty(process, "platform", platform);
});

describe("remote runs", () => {
  test("are offered by the same rule on every system", () => {
    const subc = { connection_file: "/run/subc-connection.json" };
    const configs: [Record<string, unknown>, boolean][] = [
      [{ subc, remote_exec: { enabled: true } }, true],
      [{ subc, remote_exec: { enabled: false } }, false],
      [{ subc, remote_exec: { enabled: true, project_off: true } }, false],
      [{ remote_exec: { enabled: true } }, false],
    ];
    for (const system of ["win32", "darwin", "linux"]) {
      Object.defineProperty(process, "platform", { ...platform, value: system });
      for (const [config, offered] of configs) {
        expect([system, remoteRunsOffered(config as AftConfig)]).toEqual([system, offered]);
      }
    }
  });
});
