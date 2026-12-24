/// <reference path="../bun-test.d.ts" />

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { spawnSync } from "../child-process.js";

const TOOLS_MISSING = spawnSync("openssl", ["version"]).status !== 0;

describe.skipIf(TOOLS_MISSING)("outboundFetch behind a company proxy", () => {
  let folder: string;
  let scenario: string;

  beforeAll(async () => {
    folder = mkdtempSync(join(tmpdir(), "aft-outbound-fetch-"));
    const made = spawnSync("openssl", [
      ..."req -x509 -nodes -newkey rsa:2048 -days 2 -subj /CN=server.test".split(" "),
      ..."-addext subjectAltName=DNS:server.test".split(" "),
      ...["-keyout", join(folder, "key.pem"), "-out", join(folder, "certificate.pem")],
    ]);
    expect(made.status, String(made.stderr)).toBe(0);
    const built = await Bun.build({
      entrypoints: [join(import.meta.dir, "test-utils", "outbound-fetch-scenario.ts")],
      target: "node",
      outdir: folder,
      naming: "scenario.mjs",
    });
    expect(built.success, built.logs.join("\n")).toBe(true);
    scenario = join(folder, "scenario.mjs");
  });

  afterAll(() => rmSync(folder, { recursive: true, force: true }));

  for (const program of ["bun", "node"]) {
    const file = program === "bun" ? process.execPath : program;
    const isMissing = spawnSync(file, ["--version"]).status !== 0;
    test.skipIf(isMissing)(
      `works in ${program}`,
      () => {
        const certificate = join(folder, "certificate.pem");
        const run = spawnSync(file, [scenario, certificate, join(folder, "key.pem")], {
          env: { ...process.env, NODE_EXTRA_CA_CERTS: certificate },
          encoding: "utf8",
          timeout: 60_000,
        });
        expect(`${run.stdout}${run.stderr}`).toContain("scenario passed");
      },
      60_000,
    );
  }
});
