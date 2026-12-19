/**
 * E2E coverage for aft_outline + aft_zoom.
 */

/// <reference path="../../bun-test.d.ts" />

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { resolve } from "node:path";
import { createHarness, type Harness, prepareBinary, withoutTrailingStatusBar } from "./helpers.js";

const initialBinary = await prepareBinary();
const maybeDescribe = initialBinary.binaryPath ? describe : describe.skip;

test("content assertions strip only an optional trailing status bar", () => {
  const body = "shown 200 of ≥200 files (walk) · narrow: path";
  expect(withoutTrailingStatusBar(`${body}\n\n[AFT E? W? | T0]`)).toBe(body);
  expect(withoutTrailingStatusBar(`${body}\n`)).toBe(`${body}\n`);
  expect(withoutTrailingStatusBar(`${body}\n[AFT E? W? | T0]`, "\n")).toBe(`${body}\n`);
  const internal = "[AFT E? W? | T0]\nsource content";
  expect(withoutTrailingStatusBar(internal)).toBe(internal);
});

maybeDescribe("aft_outline + aft_zoom (real bridge)", () => {
  let harness: Harness;

  beforeAll(async () => {
    harness = await createHarness(initialBinary);
  });

  afterAll(async () => {
    if (harness) await harness.cleanup();
  });

  test("outline single file — sample.ts lists functions and class", async () => {
    const result = await harness.callTool("aft_outline", { target: "sample.ts" });
    const text = harness.text(result);
    expect(text).toContain("funcA");
    expect(text).toContain("funcB");
    expect(text).toContain("SampleService");
  });

  test("outline single file keeps text plus structured details", async () => {
    await writeFile(harness.path("single.ts"), "export function single() { return 1; }\n", "utf8");

    const result = await harness.callTool("aft_outline", { target: "single.ts" });
    const text = harness.text(result);

    expect(result.details).toMatchObject({ success: true, complete: true });
    expect(text).toContain("single.ts");
    expect(text).toContain("single");
  });

  test("outline batched files via array target", async () => {
    const result = await harness.callTool("aft_outline", {
      target: [harness.path("sample.ts"), harness.path("imports.ts")],
    });
    const text = harness.text(result);
    expect(text).toContain("sample.ts");
    expect(text).toContain("imports.ts");
  });

  test("outline array target keeps text plus structured details", async () => {
    await writeFile(harness.path("array-a.ts"), "export function arrayA() { return 1; }\n", "utf8");
    await writeFile(harness.path("array-b.ts"), "export function arrayB() { return 2; }\n", "utf8");

    const result = await harness.callTool("aft_outline", {
      target: [harness.path("array-a.ts"), harness.path("array-b.ts")],
    });
    const text = harness.text(result);

    expect(result.details).toMatchObject({ success: true, complete: true });
    expect(text).toContain("array-a.ts");
    expect(text).toContain("array-b.ts");
    expect(text).toContain("arrayA");
    expect(text).toContain("arrayB");
  });

  test("outline directory via target", async () => {
    const result = await harness.callTool("aft_outline", { target: "." });
    const text = harness.text(result);
    expect(text).toContain("sample.ts");
    // Go file should be included
    expect(text).toContain("sample.go");
  });

  test("outline directory and array preserve the real structure golden", async () => {
    const fixtureRoot = resolve(
      import.meta.dir,
      "../../../../../crates/aft/tests/fixtures/outline_summaries",
    );
    const directory = harness.path("outline-summary");
    await mkdir(directory);
    const paths = [];
    for (const name of ["product.rs", "members.rs", "test_free.ts"]) {
      const path = harness.path("outline-summary", name);
      await writeFile(path, await readFile(resolve(fixtureRoot, name), "utf8"));
      paths.push(path);
    }
    const golden = await readFile(resolve(fixtureRoot, "structure.txt"), "utf8");
    for (const target of [paths, directory]) {
      const result = await harness.callTool("aft_outline", { target });
      // The status bar is appended only when a count changed since the session
      // last saw it, for example when the background TODO count first arrives
      // mid-test. That is timing, not outline structure; the bar has its own
      // tests.
      const text = withoutTrailingStatusBar(harness.text(result), "\n");
      expect(text).toBe(golden);
      expect(result.details).toMatchObject({ success: true, complete: true });
    }
  });

  test("outline files mode lists directory file metadata", async () => {
    const result = await harness.callTool("aft_outline", { target: "directory", files: true });
    const text = harness.text(result);

    expect(text).toMatch(/alpha\.ts\s+typescript\s+1 syms\s+\d+ lines/);
    expect(text).toMatch(/beta\.ts\s+typescript\s+1 syms\s+\d+ lines/);
    expect(text).toMatch(/gamma\.ts\s+typescript\s+1 syms\s+\d+ lines/);
  });

  test("outline files mode accepts array target of directories", async () => {
    await mkdir(harness.path("outline-files-a"), { recursive: true });
    await mkdir(harness.path("outline-files-b"), { recursive: true });
    await writeFile(
      harness.path("outline-files-a", "one.ts"),
      "export function one() { return 1; }\n",
      "utf8",
    );
    await writeFile(
      harness.path("outline-files-b", "two.py"),
      "def two():\n    return 2\n",
      "utf8",
    );

    const result = await harness.callTool("aft_outline", {
      target: [harness.path("outline-files-a"), harness.path("outline-files-b")],
      files: true,
    });
    const text = harness.text(result);

    expect(text).toMatch(/one\.ts\s+typescript\s+1 syms\s+\d+ lines/);
    expect(text).toMatch(/two\.py\s+python\s+1 syms\s+\d+ lines/);
  });

  test("outline rejects empty string target", async () => {
    await expect(harness.callTool("aft_outline", { target: "" })).rejects.toThrow(/non-empty/);
  });

  test("outline auto-detects directory passed as string target", async () => {
    const result = await harness.callTool("aft_outline", { target: "directory" });
    const text = harness.text(result);
    // Directory mode returned (tree output) — real content depends on fixture
    expect(text.length).toBeGreaterThan(0);
  });

  test("outline directory target returns complete true below walk cap", async () => {
    await mkdir(harness.path("outline-small"), { recursive: true });
    await writeFile(
      harness.path("outline-small", "good.ts"),
      "export function good() { return 1; }\n",
      "utf8",
    );

    const result = await harness.callTool("aft_outline", { target: "outline-small" });
    const response = result.details as Record<string, unknown>;

    expect(response.complete).toBe(true);
    expect(response.walk_truncated).toBe(false);
    expect(response.skipped_files).toEqual([]);
    expect(harness.text(result)).toContain("good.ts");
    expect(harness.text(result)).toContain("good");
  });

  test("outline directory target reports recovered files as partial", async () => {
    await mkdir(harness.path("outline-recovered"), { recursive: true });
    await writeFile(
      harness.path("outline-recovered", "good.ts"),
      "export function good() { return 1; }\n",
      "utf8",
    );
    await writeFile(
      harness.path("outline-recovered", "bad.ts"),
      "export function bad( {\n",
      "utf8",
    );

    const result = await harness.callTool("aft_outline", { target: "outline-recovered" });
    const response = result.details as Record<string, unknown>;
    const text = harness.text(result);

    expect(response.complete).toBe(false);
    expect(response.walk_truncated).toBe(false);
    expect(response.skipped_files).toEqual([]);
    expect(text).toContain("good.ts");
    expect(text).toContain("bad.ts");
    expect(text.match(/Partial outline:/g)).toHaveLength(1);
  });

  test("outline directory target returns complete false when Rust walk truncates", async () => {
    await mkdir(harness.path("outline-large"), { recursive: true });
    for (let index = 0; index < 205; index += 1) {
      await writeFile(
        harness.path("outline-large", `file-${String(index).padStart(3, "0")}.ts`),
        `export const value${index} = ${index};\n`,
        "utf8",
      );
    }

    const result = await harness.callTool("aft_outline", { target: "outline-large" });
    const response = result.details as Record<string, unknown>;

    expect(response.complete).toBe(false);
    expect(response.walk_truncated).toBe(true);
    expect(Array.isArray(response.skipped_files)).toBe(true);
    expect(harness.text(result)).toContain("file-000.ts");
    expect(withoutTrailingStatusBar(harness.text(result)).trimEnd().split("\n").at(-1)).toMatch(
      /^shown \d+ of ≥200 files \(walk\) · narrow: path$/,
    );
  });

  test("zoom into single symbol returns source (symbols as string)", async () => {
    const result = await harness.callTool("aft_zoom", {
      filePath: "sample.ts",
      symbols: "funcB",
    });
    const text = harness.text(result);
    expect(text).toContain("funcB");
    expect(text).toContain("normalize");
  });

  test("zoom multi-symbol returns array", async () => {
    const result = await harness.callTool("aft_zoom", {
      filePath: "sample.ts",
      symbols: ["funcA", "funcB"],
    });
    const text = harness.text(result);
    // Array-shaped JSON: two results
    expect(text).toContain("funcA");
    expect(text).toContain("funcB");
  });

  test("zoom with contextLines expands range", async () => {
    const result = await harness.callTool("aft_zoom", {
      filePath: "sample.ts",
      symbols: "funcA",
      contextLines: 10,
    });
    const text = harness.text(result);
    expect(text).toContain("funcA");
  });

  test("zoom merges a placeholder target with a real path + symbols request", async () => {
    // Models that fill every declared property send a real path + symbols
    // lookup next to a placeholder target {path: "x", symbol: "x"}. The real
    // lookup must be answered and the `x` target reported on its own line.
    const result = await harness.callTool("aft_zoom", {
      filePath: "sample.ts",
      symbols: ["funcA", "funcB"],
      url: "",
      targets: { path: "x", symbol: "x" },
      contextLines: 0,
      callgraph: false,
    });
    const text = harness.text(result);
    expect(text).toContain("[function funcA]");
    expect(text).toContain("[function funcB]");
    expect(text).toContain('Symbol "x" not found in x:');
  });
});

/**
 * URL-mode coverage. These exercise the plugin → Rust pass-through path: Rust
 * owns SSRF validation, fetching, and disk cache lookup. The mock server binds
 * to 127.0.0.1, so we need `url_fetch_allow_private` to bypass the SSRF guard.
 */
const urlMaybeDescribe = initialBinary.binaryPath ? describe : describe.skip;

urlMaybeDescribe("aft_outline + aft_zoom — URL targets (real bridge + real fetch)", () => {
  let harness: Harness;
  let server: Server;
  let serverUrl: string;

  const markdown = [
    "# Test Document",
    "",
    "## Section A",
    "",
    "Body of section A.",
    "",
    "## Section B",
    "",
    "Body of section B.",
    "",
    "### Subsection B1",
    "",
    "More content.",
    "",
  ].join("\n");

  beforeAll(async () => {
    harness = await createHarness(initialBinary, {
      // Allow 127.0.0.1 so the SSRF guard accepts our localhost mock server.
      // Plumbed straight through `url_fetch_allow_private`.
      config: { url_fetch_allow_private: true },
    });

    server = createServer((req, res) => {
      // GitHub-like: serve markdown for the .md path, html for /html, return
      // 404 elsewhere so we also exercise the failure path. Strip query
      // strings before matching so cache-busting params still hit the doc.
      const path = (req.url ?? "").split("?")[0];
      if (path === "/doc.md" || path === "/doc") {
        res.writeHead(200, { "content-type": "text/markdown; charset=utf-8" });
        res.end(markdown);
        return;
      }
      if (path === "/doc.html") {
        res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
        res.end(`<!doctype html><html><body><h1>HTML Doc</h1><h2>Section X</h2></body></html>`);
        return;
      }
      res.writeHead(404, { "content-type": "text/plain" });
      res.end("not found");
    });

    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", () => {
        const address = server.address() as AddressInfo;
        serverUrl = `http://127.0.0.1:${address.port}`;
        resolve();
      });
    });
  });

  afterAll(async () => {
    if (harness) await harness.cleanup();
    if (server) {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  test("outline URL — markdown headings extracted via real fetch", async () => {
    const result = await harness.callTool("aft_outline", {
      target: `${serverUrl}/doc.md`,
    });
    const text = harness.text(result);

    // Locks in URL pass-through to Rust fetch/cache.
    expect(text).toContain("Test Document");
    expect(text).toContain("Section A");
    expect(text).toContain("Section B");
    expect(text).toContain("Subsection B1");
  });

  test("outline URL — HTML headings extracted via real fetch", async () => {
    const result = await harness.callTool("aft_outline", {
      target: `${serverUrl}/doc.html`,
    });
    const text = harness.text(result);
    expect(text).toContain("HTML Doc");
    expect(text).toContain("Section X");
  });

  test("zoom URL — fetches and zooms into a section", async () => {
    const result = await harness.callTool("aft_zoom", {
      url: `${serverUrl}/doc.md`,
      symbols: "Section A",
    });
    const text = harness.text(result);
    expect(text).toContain("Section A");
    expect(text).toContain("Body of section A.");
  });

  test("zoom URL — uses cache for repeat fetch (no second HTTP hit)", async () => {
    let hits = 0;
    server.on("request", () => {
      hits += 1;
    });

    // Use a fresh URL the cache hasn't seen yet.
    const url = `${serverUrl}/doc?cache-test`;
    await harness.callTool("aft_outline", { target: url });
    const initialHits = hits;
    await harness.callTool("aft_outline", { target: url });
    // No additional HTTP hit on the second call.
    expect(hits).toBe(initialHits);
  });

  test("outline URL — fetch failure surfaces structured error", async () => {
    await expect(
      harness.callTool("aft_outline", { target: `${serverUrl}/missing.md` }),
    ).rejects.toThrow(/HTTP 404/);
  });

  test("zoom canonical batch mixes a file and a loopback URL", async () => {
    const result = await harness.callTool("aft_zoom", {
      batch: [
        { target: "sample.ts", symbols: ["funcA", "funcB"] },
        { target: `${serverUrl}/doc.md`, symbols: "Section A" },
      ],
    });
    const text = harness.text(result);
    expect(text).toContain("funcA");
    expect(text).toContain("funcB");
    expect(text).toContain("Body of section A.");
  });

  test("zoom URL — rejects when both path and url provided", async () => {
    await expect(
      harness.callTool("aft_zoom", {
        filePath: "sample.ts",
        url: `${serverUrl}/doc.md`,
        symbols: "anything",
      }),
    ).rejects.toThrow(/Conflicting 'filePath'.*'sample.ts'.*'url'/);
  });

  test("zoom URL — multi-section via symbols array", async () => {
    const result = await harness.callTool("aft_zoom", {
      url: `${serverUrl}/doc.md`,
      symbols: ["Section A", "Section B"],
    });
    const text = harness.text(result);
    expect(text).toContain("Section A");
    expect(text).toContain("Body of section A.");
    expect(text).toContain("Section B");
  });
});
