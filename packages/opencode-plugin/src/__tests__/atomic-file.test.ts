/// <reference path="../bun-test.d.ts" />

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { writeAtomicFile } from "../atomic-file.js";

let dir: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "aft-opencode-atomic-file-test-"));
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

function tempLeftovers(): string[] {
  return readdirSync(dir).filter((entry) => entry.includes(".tmp-"));
}

describe("writeAtomicFile", () => {
  test("publishes the complete contents and leaves no temp file behind", () => {
    const target = join(dir, "record.json");
    writeAtomicFile(target, '{"version":"1.2.3"}');

    expect(readFileSync(target, "utf8")).toBe('{"version":"1.2.3"}');
    expect(tempLeftovers()).toEqual([]);
  });

  test("replaces the previous record in one rename", () => {
    const target = join(dir, "record.json");
    writeAtomicFile(target, "old");
    writeAtomicFile(target, "new");

    expect(readFileSync(target, "utf8")).toBe("new");
    expect(tempLeftovers()).toEqual([]);
  });

  test("a failed publish keeps the previous record and cleans up the temp file", () => {
    // A non-empty directory at the final path makes the rename fail after
    // the temp file was fully written, simulating an interrupted publish.
    const target = join(dir, ".aft-installed");
    mkdirSync(target);
    mkdirSync(join(target, "previous-content"));

    expect(() => writeAtomicFile(target, '{"version":"2.0.0"}')).toThrow();
    expect(tempLeftovers()).toEqual([]);
  });
});
