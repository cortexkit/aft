import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { loadCorpus } from "../corpus";

test("the frozen AFT corpus requires every source file before running", () => {
  const tree = mkdtempSync(join(tmpdir(), "codegraph-corpus-"));
  try {
    for (const file of ["packages/aft-bridge/src/bridge.ts", "packages/opencode-plugin/src/tools/semantic.ts"]) {
      const path = join(tree, file);
      mkdirSync(dirname(path), { recursive: true });
      writeFileSync(path, "");
    }
    expect(() => loadCorpus("aft", tree)).toThrow(
      "Corpus aft needs an older source tree: check out ba0bfd8843548bb95cf1bb514d31a33887393f8b and pass it with --codebase.",
    );
    const file = join(tree, "crates/aft/src/commands/semantic_search.rs");
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, "");
    expect(loadCorpus("aft", tree).cases).toHaveLength(3);
  } finally {
    rmSync(tree, { recursive: true, force: true });
  }
});

test("a custom corpus without a source pin still loads on any tree", () => {
  const tree = mkdtempSync(join(tmpdir(), "codegraph-custom-"));
  try {
    const corpus = join(tree, "custom.json");
    writeFileSync(corpus, JSON.stringify({
      cases: [{ id: "custom", query: "query", api: "searchNodes", expectedSymbols: [], expectedFiles: ["missing.rs"] }],
    }));
    expect(loadCorpus(corpus, tree).cases[0]?.id).toBe("custom");
    expect(loadCorpus("codegraph-original", tree).cases).not.toHaveLength(0);
  } finally {
    rmSync(tree, { recursive: true, force: true });
  }
});
