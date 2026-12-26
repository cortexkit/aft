/// <reference path="../bun-test.d.ts" />
import { describe, expect, test } from "bun:test";
import {
  OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT,
  REGEX_WINDOW_SCAN_INCOMPLETE_TEXT,
} from "../bash-output-page.js";
import {
  type BashWaitPattern,
  BashWatchScan,
  parseBashWaitPattern,
  scanIncompleteText,
} from "../bash-watch-scan.js";

/** Serves one stdout capture the way bash_status pages it. */
class Capture {
  removed = 0;
  running = false;

  constructor(
    public bytes: Buffer,
    private readonly pageBytes = 20 * 1024,
  ) {}

  /** The output limit removes the first `count` bytes; offsets count from what is left. */
  cutFront(count: number): void {
    this.bytes = this.bytes.subarray(count);
    this.removed += count;
  }

  status(cursor: { output: number }): Record<string, unknown> {
    const page = this.bytes.subarray(cursor.output, cursor.output + this.pageBytes);
    const next = cursor.output + page.length;
    return {
      status: this.running ? "running" : "completed",
      mode: "pipes",
      output_chunk_base64: page.toString("base64"),
      output_next_offset: next,
      output_has_more: next < this.bytes.length,
      ...(this.removed > 0 ? { output_removed_bytes: this.removed } : {}),
    };
  }
}

/** A scan whose regex engine is a JS RegExp, and the length of every text sent to it. */
function scanFor(pattern: BashWaitPattern) {
  const sent: number[] = [];
  const scan = new BashWatchScan(pattern, async (params) => {
    sent.push(Buffer.byteLength(params.text));
    const regex = new RegExp(params.pattern, "gm");
    regex.lastIndex = Buffer.from(params.text)
      .subarray(0, params.start ?? 0)
      .toString().length;
    const found = regex.exec(params.text);
    return found
      ? {
          matched: true,
          match_text: found[0],
          match_offset: Buffer.byteLength(params.text.slice(0, found.index)),
        }
      : { matched: false };
  });
  return { scan, sent };
}

async function scanToEnd(scan: BashWatchScan, capture: Capture) {
  do {
    const found = await scan.scan(capture.status(scan.cursor));
    if (found) return found;
  } while (scan.hasMore);
  return undefined;
}

describe("watch patterns", () => {
  test("regex wait patterns keep raw source without compiling JS RegExp", () => {
    expect(parseBashWaitPattern({ regex: "(" })).toEqual({ kind: "regex", source: "(" });
    expect(parseBashWaitPattern("needle")).toEqual({ kind: "substring", value: "needle" });
    expect(parseBashWaitPattern({ regex: 1 })).toBeUndefined();
  });
});

describe("matches across output pages", () => {
  test("a regex match a little shorter than the window is found across four pages", async () => {
    const bytes = Buffer.alloc(80 * 1024, "x");
    bytes.write("BEGIN", 0);
    bytes.write("END", 61_440);
    const { scan } = scanFor({ kind: "regex", source: "BEGINx*END" });
    const found = await scanToEnd(scan, new Capture(bytes));
    expect(found?.match_offset).toBe(0);
    expect(found?.match.length).toBe(61_443);
    expect(found?.match_stream).toBe("stdout");
  });

  test("a regex match across a page edge survives a full next page", async () => {
    const page = 64 * 1024;
    const bytes = Buffer.alloc(3 * page, "x");
    bytes.write("READY", page - 2);
    const { scan } = scanFor({ kind: "regex", source: "READY" });
    expect(await scanToEnd(scan, new Capture(bytes, page))).toMatchObject({
      match: "READY",
      match_offset: page - 2,
    });
  });

  test("regex watches keep a 64 KiB window beside the new page", async () => {
    const { scan, sent } = scanFor({ kind: "regex", source: "NEVER" });
    expect(await scanToEnd(scan, new Capture(Buffer.alloc(200 * 1024, "x")))).toBeUndefined();
    // The window, one page and one character of context.
    expect(Math.max(...sent)).toBe(84 * 1024 + 1);
    expect(scan.incomplete(true)).toEqual({
      scan_incomplete: true,
      scan_incomplete_reasons: ["regex_window"],
    });
  });

  test("a no-match over output that was scanned as one text is complete", async () => {
    const { scan } = scanFor({ kind: "regex", source: "NEVER" });
    await scanToEnd(scan, new Capture(Buffer.alloc(80 * 1024, "x")));
    expect(scan.incomplete(true)).toEqual({});
  });

  test("a literal after an emoji at a page edge is reported at its byte offset", async () => {
    const capture = new Capture(Buffer.from("😀"));
    capture.running = true;
    const { scan } = scanFor({ kind: "substring", value: "OK" });
    expect(await scanToEnd(scan, capture)).toBeUndefined();
    capture.bytes = Buffer.from("😀OK");
    const found = await scanToEnd(scan, capture);
    expect(found?.match_offset).toBe(4);
    expect(capture.bytes.subarray(found?.match_offset).toString()).toBe("OK");
  });

  test.each([
    { kind: "substring", value: "OK" },
    { kind: "regex", source: "OK" },
  ] as const)("watch $kind offsets let a raw page start at the match after invalid UTF-8", async (pattern) => {
    const invalid = Buffer.from([0xff, 0x4f, 0x4b]);
    const mixed = Buffer.concat([
      Buffer.from([0xff]),
      Buffer.from("😀"),
      Buffer.from([0xe2, 0x82]),
      Buffer.from("�OK"),
    ]);
    for (const [bytes, offset] of [
      [invalid, 1],
      [mixed, 10],
    ] as const) {
      for (let pageBytes = 2; pageBytes <= bytes.length; pageBytes++) {
        const capture = new Capture(bytes, pageBytes);
        const { scan } = scanFor(pattern);
        const found = await scanToEnd(scan, capture);
        expect(found).toMatchObject({ match: "OK", match_offset: offset });
        const page = capture.status({ output: found?.match_offset ?? -1 });
        expect(Buffer.from(String(page.output_chunk_base64), "base64").toString()).toBe("OK");
      }
    }
  });

  test("a literal replacement character only matches its actual UTF-8 bytes", async () => {
    const bytes = Buffer.concat([Buffer.from([0xff]), Buffer.from("�")]);
    const { scan } = scanFor({ kind: "substring", value: "�" });
    expect(await scanToEnd(scan, new Capture(bytes, 2))).toMatchObject({
      match: "�",
      match_offset: 1,
    });
  });

  test("a regex scan keeps its raw byte position when the window drops invalid UTF-8", async () => {
    const page = 64 * 1024;
    const bytes = Buffer.alloc(page + 2, 0xff);
    bytes.write("OK!", page - 1);
    const { scan } = scanFor({ kind: "regex", source: "OK" });
    expect(await scanToEnd(scan, new Capture(bytes, page))).toMatchObject({
      match: "OK",
      match_offset: page - 1,
    });
  });

  test("a pending UTF-8 prefix after a match is not the end of regex input", async () => {
    const { scan } = scanFor({ kind: "regex", source: "OK$" });
    const capture = new Capture(Buffer.from([0x4f, 0x4b, 0xe2]));
    capture.running = true;
    expect(await scanToEnd(scan, capture)).toBeUndefined();
    capture.bytes = Buffer.from("OK€");
    capture.running = false;
    expect(await scanToEnd(scan, capture)).toBeUndefined();
  });

  test("a growing match that starts in the first page survives trimming on later pages", async () => {
    // 16 KiB preamble, then BEGIN and payload up to 129 KiB of output: the match
    // is about 113 KiB long, past the 64 KiB window and within twice the window.
    const total = 129 * 1024;
    const start = 16 * 1024;
    const bytes = Buffer.concat([
      Buffer.alloc(start, "p"),
      Buffer.from("BEGIN"),
      Buffer.alloc(total - start - 5, "x"),
    ]);
    const { scan } = scanFor({ kind: "regex", source: "BEGIN[\\s\\S]*" });
    const found = await scanToEnd(scan, new Capture(bytes, 64 * 1024));
    expect(found).toEqual({
      match: bytes.subarray(start).toString("utf8"),
      match_offset: start,
      match_stream: "stdout",
    });
  });

  test.each([
    64 * 1024,
    20 * 1024,
    7 * 1024,
  ])("a long held match keeps its raw start after multi-byte and invalid bytes (page %i)", async (pageBytes) => {
    const pre = Buffer.concat([
      Buffer.alloc(19 * 1024, "a"),
      Buffer.from([0xff]),
      Buffer.from("😀€"),
    ]);
    const middle = Buffer.alloc(90 * 1024, 0x78);
    middle[100] = 0xff;
    middle[500] = 0x80;
    const bytes = Buffer.concat([pre, Buffer.from("BEGIN"), middle, Buffer.from("€END")]);
    const expectedMatch = bytes.subarray(pre.length).toString("utf8");
    const capture = new Capture(bytes, pageBytes);
    const { scan } = scanFor({ kind: "regex", source: "BEGIN[\\s\\S]*" });
    const found = await scanToEnd(scan, capture);
    expect(found).toMatchObject({
      match: expectedMatch,
      match_offset: pre.length,
      match_stream: "stdout",
    });
    // The offset is a raw capture offset that bash_status can page from directly.
    const rawPage = Buffer.from(
      String(capture.status({ output: found?.match_offset ?? -1 }).output_chunk_base64),
      "base64",
    );
    expect(rawPage.subarray(0, 5).toString()).toBe("BEGIN");
  });

  test("a held match is still returned on a final page with no new bytes", async () => {
    const { scan } = scanFor({ kind: "regex", source: "BEGIN[\\s\\S]*" });
    const first = await scan.scan({
      status: "running",
      mode: "pipes",
      output_chunk_base64: Buffer.from("BEGINabc").toString("base64"),
      output_next_offset: 8,
      output_has_more: true,
    });
    expect(first).toBeUndefined();
    const last = await scan.scan({
      status: "completed",
      mode: "pipes",
      output_chunk_base64: "",
      output_next_offset: 8,
      output_has_more: false,
    });
    expect(last).toEqual({ match: "BEGINabc", match_offset: 0, match_stream: "stdout" });
  });

  test("a held match that outgrows twice the window is let go within the bound", async () => {
    const bytes = Buffer.concat([Buffer.from("BEGIN"), Buffer.alloc(300 * 1024, "x")]);
    const { scan, sent } = scanFor({ kind: "regex", source: "BEGIN[\\s\\S]*" });
    expect(await scanToEnd(scan, new Capture(bytes, 64 * 1024))).toBeUndefined();
    // The held match grew to fill twice the 64 KiB window, and never retained more.
    expect(Math.max(...sent)).toBeGreaterThanOrEqual(128 * 1024);
    expect(Math.max(...sent)).toBeLessThanOrEqual(128 * 1024 + 4);
    expect(scan.incomplete(true)).toEqual({
      scan_incomplete: true,
      scan_incomplete_reasons: ["regex_window"],
    });
  });
});

describe("output removed from the front of a capture", () => {
  test("text on both sides of removed output is not joined into a match", async () => {
    // The watch reads `RE`. Then `RExx` is removed, two bytes of it unread.
    const capture = new Capture(Buffer.from("REx"), 2);
    capture.running = true;
    const { scan } = scanFor({ kind: "substring", value: "READY" });
    expect(await scan.scan(capture.status(scan.cursor))).toBeUndefined();
    capture.bytes = Buffer.from("RExxADY more");
    capture.running = false;
    capture.cutFront(4);
    expect(await scanToEnd(scan, capture)).toBeUndefined();
    expect(scan.incomplete(true).scan_incomplete_reasons).toEqual(["output_dropped"]);
  });

  test("the old offset is not used in the shortened capture", async () => {
    // Two scanned bytes are removed: an unchanged offset would skip `xx`.
    const capture = new Capture(Buffer.from("..RExxADY"), 4);
    const { scan } = scanFor({ kind: "substring", value: "READY" });
    expect(await scan.scan(capture.status(scan.cursor))).toBeUndefined();
    capture.cutFront(2);
    expect(await scanToEnd(scan, capture)).toBeUndefined();
    expect(scan.incomplete(true)).toEqual({});
  });

  test("a match across the page edge is still found after scanned output is removed", async () => {
    // The page ends inside `€`, whose bytes must not be lost either.
    const capture = new Capture(Buffer.from("....RE€ADY"), 7);
    const { scan } = scanFor({ kind: "substring", value: "RE€ADY" });
    expect(await scan.scan(capture.status(scan.cursor))).toBeUndefined();
    capture.cutFront(3);
    expect(await scanToEnd(scan, capture)).toMatchObject({ match: "RE€ADY", match_offset: 1 });
  });

  test("a regex window follows the capture and drops only the removed text", async () => {
    const capture = new Capture(Buffer.from("START😀aREADY!"), 10);
    const { scan } = scanFor({ kind: "regex", source: "(START|READY)!" });
    expect(await scan.scan(capture.status(scan.cursor))).toBeUndefined();
    // The new capture begins partway through the emoji.
    capture.cutFront(7);
    expect(await scanToEnd(scan, capture)).toMatchObject({ match: "READY!", match_offset: 3 });
  });

  test.each([
    { kind: "substring", value: "READY" },
    { kind: "regex", source: "READY" },
  ] as const)("watch $kind offsets follow a capture cut after invalid bytes", async (pattern) => {
    const capture = new Capture(
      Buffer.concat([Buffer.from([0x2e, 0xff]), Buffer.from("READY")]),
      4,
    );
    const { scan } = scanFor(pattern);
    expect(await scan.scan(capture.status(scan.cursor))).toBeUndefined();
    capture.cutFront(2);
    expect(await scanToEnd(scan, capture)).toMatchObject({ match: "READY", match_offset: 0 });
  });

  test("output removed before the first read is reported, and the rest is scanned", async () => {
    const bytes = Buffer.from("FINAL-MATCH and the rest");
    const missed = new Capture(bytes);
    missed.cutFront(11);
    const literal = scanFor({ kind: "substring", value: "FINAL-MATCH" });
    expect(await scanToEnd(literal.scan, missed)).toBeUndefined();
    expect(literal.scan.incomplete(true)).toEqual({
      scan_incomplete: true,
      scan_incomplete_reasons: ["output_dropped"],
    });

    // The first page is not read again: it already starts at the first byte left.
    let pages = 0;
    const kept = new Capture(bytes);
    kept.cutFront(11);
    const rest = scanFor({ kind: "substring", value: "rest" });
    const status = kept.status.bind(kept);
    kept.status = (cursor) => {
      pages++;
      return status(cursor);
    };
    expect(await scanToEnd(rest.scan, kept)).toMatchObject({ match: "rest", match_offset: 9 });
    expect(pages).toBe(1);
  });

  test("each kind of unchecked output has its own sentence", () => {
    expect(
      scanIncompleteText({
        reason: "exited",
        elapsed_ms: 1,
        scan_incomplete: true,
        scan_incomplete_reasons: ["output_dropped", "regex_window"],
      }),
    ).toBe(` ${OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT} ${REGEX_WINDOW_SCAN_INCOMPLETE_TEXT}`);
    expect(scanIncompleteText({ reason: "exited", elapsed_ms: 1 })).toBe("");
  });
});
