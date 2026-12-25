/// <reference path="../bun-test.d.ts" />
import { afterEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { networkShareInText, reachesNetworkShare } from "../network-share.js";

const samples = JSON.parse(
  readFileSync(
    join(import.meta.dir, "../../../../test-vectors/network-share/samples.json"),
    "utf8",
  ),
) as { network: string[]; local: string[] };

const platform = process.platform;

function onWindows(): void {
  Object.defineProperty(process, "platform", { value: "win32" });
}

afterEach(() => {
  Object.defineProperty(process, "platform", { value: platform });
});

describe("network folders", () => {
  test("the samples shared with the engine are told apart", () => {
    expect(samples.network.length).toBeGreaterThan(20);
    expect(samples.local.length).toBeGreaterThan(10);
    for (const text of samples.network) {
      expect([text, networkShareInText(text) !== undefined]).toEqual([text, true]);
    }
    for (const text of samples.local) {
      expect([text, networkShareInText(text) !== undefined]).toEqual([text, false]);
    }
  });

  test("the usual spellings name the same share", () => {
    for (const text of [
      "\\\\Server\\Share\\a",
      "//server/share",
      "\\\\?\\UNC\\server\\share\\a",
      "\\\\.\\C:\\..\\UNC\\server\\share",
      "\\\\?\\GLOBALROOT\\Device\\LanmanRedirector\\;Z:0000\\server\\share",
    ]) {
      expect(networkShareInText(text)).toEqual({ server: "server", share: "share" });
    }
  });

  test("only Windows has them", () => {
    if (platform !== "win32") expect(reachesNetworkShare("//server/share/a")).toBe(false);
    onWindows();
    expect(reachesNetworkShare("//server/share/a")).toBe(true);
  });

  test("the share of the project stays open, and no other one", () => {
    onWindows();
    const project = "\\\\corp\\home\\project";
    expect(reachesNetworkShare("//CORP/home/other/a", project)).toBe(false);
    for (const target of [
      "//corp/home2/a",
      "//corp",
      "//other/home/a",
      // Windows keeps the `..` here, so this one starts at the first server.
      "\\\\?\\UNC\\other\\x\\..\\..\\corp\\home\\a",
    ]) {
      expect([target, reachesNetworkShare(target, project)]).toEqual([target, true]);
    }
    const unknown = "\\\\?\\unknown\\a";
    expect(reachesNetworkShare(unknown, unknown)).toBe(true);
  });

  test("a link to a network folder is told by its text", () => {
    const root = realpathSync(mkdtempSync(join(tmpdir(), "aft-network-share-")));
    try {
      mkdirSync(join(root, "src"));
      symlinkSync("//server/share/docs", join(root, "docs"));
      symlinkSync("../docs", join(root, "src/again"));
      symlinkSync("src", join(root, "inside"));
      symlinkSync("loop", join(root, "loop"));
      // Windows follows up to 63 links.
      symlinkSync("//server/share/docs", join(root, "chain0"));
      for (let link = 1; link < 63; link += 1) {
        symlinkSync(`chain${link - 1}`, join(root, `chain${link}`));
      }
      onWindows();
      for (const [target, reaches] of [
        ["docs", true],
        ["docs/a.md", true],
        ["src/again/b", true],
        ["inside/again/b", true],
        ["src/../docs/a", true],
        ["src/a.ts", false],
        ["inside/a.ts", false],
        ["missing/docs", false],
        ["loop/a", false],
        ["chain62/a", true],
      ] as const) {
        expect([target, reachesNetworkShare(`${root}/${target}`, root)]).toEqual([target, reaches]);
      }
      expect(reachesNetworkShare(join(root, "docs/a"), "//server/share/project")).toBe(false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
