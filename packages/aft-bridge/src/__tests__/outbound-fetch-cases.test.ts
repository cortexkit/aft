/// <reference path="../bun-test.d.ts" />

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { isIP } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { spawnSync } from "../child-process.js";

const CASES = [
  "wrong-name",
  "untrusted",
  "address-with-the-proxys-certificate",
  "address-with-its-own-certificate",
  "compressed-answer",
  "backpressure-with-delayed-consumer",
  "odd-status",
  "endless-head",
  "silent-after-connect",
  "silent-body",
  "reset-after-connect",
  "changed-binary",
];

describe("a proxy that isn't honest", () => {
  let folder: string;

  beforeAll(async () => {
    folder = mkdtempSync(join(tmpdir(), "aft-outbound-cases-"));
    const trusted: string[] = [];
    for (const name of [
      "server.test",
      "other.test",
      "localhost",
      "github.com",
      "203.0.113.5",
      "untrusted",
    ]) {
      const host = name === "untrusted" ? "server.test" : name;
      const made = spawnSync("openssl", [
        ...`req -x509 -nodes -newkey rsa:2048 -days 2 -subj /CN=${host}`.split(" "),
        ...["-addext", `subjectAltName=${isIP(host) ? "IP" : "DNS"}:${host}`],
        ...["-keyout", join(folder, `${name}.key`), "-out", join(folder, `${name}.pem`)],
      ]);
      expect(made.status, String(made.stderr)).toBe(0);
      if (name !== "untrusted") trusted.push(readFileSync(join(folder, `${name}.pem`), "utf8"));
    }
    writeFileSync(join(folder, "trusted.pem"), trusted.join("\n"));
    const built = await Bun.build({
      entrypoints: [join(import.meta.dir, "test-utils", "outbound-fetch-cases.ts")],
      target: "node",
      outdir: folder,
      naming: "cases.mjs",
    });
    expect(built.success, built.logs.join("\n")).toBe(true);
  });

  afterAll(() => rmSync(folder, { recursive: true, force: true }));

  for (const program of ["bun", "node"]) {
    for (const name of CASES) {
      test(`${name} in ${program}`, () => {
        const file = program === "bun" ? process.execPath : program;
        const run = spawnSync(file, [join(folder, "cases.mjs"), name, folder], {
          env: {
            ...process.env,
            NODE_EXTRA_CA_CERTS: join(folder, "trusted.pem"),
            AFT_CACHE_DIR: join(folder, `cache-${program}`),
          },
          encoding: "utf8",
          timeout: 30_000,
        });
        expect(`${run.stdout}${run.stderr}`).toContain(`${name}: kept`);
      }, 40_000);
    }
  }
});
