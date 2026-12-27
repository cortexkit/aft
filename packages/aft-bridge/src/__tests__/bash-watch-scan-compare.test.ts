/// <reference path="../bun-test.d.ts" />
import { describe, expect, test } from "bun:test";

import { isTerminalStatus } from "../bash-format.js";
import { BashOutputPageDecoder, originalByteOffset } from "../bash-output-page.js";
import { type BashRegexMatcher, type BashWaitPattern, BashWatchScan } from "../bash-watch-scan.js";

const WINDOW_BYTES = 64 * 1024;
const HELD_CAP_BYTES = 2 * WINDOW_BYTES;

interface OldStreamState {
  text: string;
  baseOffset: number;
  context: string;
  heldAt: number | undefined;
}

/**
 * AFT 0.75.0's `bash_watch` regex/literal scan rules, independent of
 * `BashWatchScan`. Each page is appended first and the text is then trimmed to
 * its last 64 KiB, except that a match held from an earlier page keeps its start
 * as long as the text from that start stays within twice the window. A held
 * match is let go of when the stream is read to its end (`has_more` false).
 */
class OldWatchScan0750 {
  private readonly state: OldStreamState = {
    text: "",
    baseOffset: 0,
    context: "",
    heldAt: undefined,
  };
  private readonly decoder = new BashOutputPageDecoder();
  private cursor = 0;

  constructor(
    private readonly pattern: BashWaitPattern,
    private readonly matchRegex: BashRegexMatcher,
  ) {}

  async scan(
    data: Record<string, unknown>,
  ): Promise<{ match: string; match_offset: number } | undefined> {
    const page = typeof data.output_chunk_base64 === "string" ? data.output_chunk_base64 : "";
    const bytes = Buffer.from(page, "base64");
    const more = data.output_has_more === true;
    const ended = isTerminalStatus(data.status) && !more;
    const decoded = this.decoder.decode(bytes, this.cursor, ended);
    this.cursor =
      typeof data.output_next_offset === "number"
        ? data.output_next_offset
        : this.cursor + bytes.length;

    const state = this.state;
    const chunk = decoded.text.length > 0 ? decoded : undefined;
    const held = state.heldAt;
    if (!chunk && !(held !== undefined && !more)) return undefined;
    state.heldAt = undefined;
    if (chunk) {
      if (state.text.length === 0) state.baseOffset = chunk.baseOffset;
      state.text += chunk.text;
      if (this.pattern.kind === "regex") this.trimRegex(held);
    }

    const found = await this.find();
    if (
      found &&
      this.pattern.kind === "regex" &&
      more &&
      found.byteOffset + Buffer.byteLength(found.text, "utf8") ===
        Buffer.byteLength(state.text, "utf8")
    ) {
      state.heldAt = state.baseOffset + found.byteOffset;
      return undefined;
    }
    if (found) {
      return { match: found.text, match_offset: state.baseOffset + found.byteOffset };
    }
    if (this.pattern.kind === "substring") {
      const overlap = Math.max(0, this.pattern.value.length - 1);
      const keepFrom = Math.max(0, state.text.length - overlap);
      if (keepFrom > 0) {
        state.baseOffset += Buffer.byteLength(state.text.slice(0, keepFrom), "utf8");
        state.text = state.text.slice(keepFrom);
      }
    }
    return undefined;
  }

  private trimRegex(heldAt: number | undefined): void {
    const state = this.state;
    const textLength = Buffer.byteLength(state.text, "utf8");
    let keepFrom = 0;
    if (textLength > WINDOW_BYTES) {
      let low = 0;
      let high = state.text.length;
      while (low < high) {
        const mid = Math.floor((low + high) / 2);
        if (Buffer.byteLength(state.text.slice(mid), "utf8") > WINDOW_BYTES) low = mid + 1;
        else high = mid;
      }
      keepFrom =
        isLowSurrogate(state.text.charCodeAt(low)) &&
        isHighSurrogate(state.text.charCodeAt(low - 1))
          ? low + 1
          : low;
    }
    if (
      heldAt !== undefined &&
      heldAt >= state.baseOffset &&
      textLength - (heldAt - state.baseOffset) <= HELD_CAP_BYTES
    ) {
      const charIndex = Buffer.from(state.text, "utf8")
        .subarray(0, heldAt - state.baseOffset)
        .toString("utf8").length;
      keepFrom = Math.min(keepFrom, charIndex);
    }
    if (keepFrom <= 0) return;
    state.context = characterBefore(state.text, keepFrom);
    state.baseOffset += Buffer.byteLength(state.text.slice(0, keepFrom), "utf8");
    state.text = state.text.slice(keepFrom);
  }

  private async find(): Promise<{ text: string; byteOffset: number } | undefined> {
    const { text, context } = this.state;
    if (this.pattern.kind === "substring") {
      const index = text.indexOf(this.pattern.value);
      return index >= 0
        ? { text: this.pattern.value, byteOffset: Buffer.byteLength(text.slice(0, index), "utf8") }
        : undefined;
    }
    const start = Buffer.byteLength(context, "utf8");
    const reply = await this.matchRegex(
      start === 0
        ? { pattern: this.pattern.source, text }
        : { pattern: this.pattern.source, text: context + text, start },
    );
    if (reply.matched !== true) return undefined;
    const offset = Number(reply.match_offset ?? 0);
    if (!Number.isFinite(offset) || offset < start) return undefined;
    return {
      text: typeof reply.match_text === "string" ? reply.match_text : "",
      byteOffset: offset - start,
    };
  }
}

function isLowSurrogate(code: number): boolean {
  return code >= 0xdc00 && code <= 0xdfff;
}

function isHighSurrogate(code: number): boolean {
  return code >= 0xd800 && code <= 0xdbff;
}

function characterBefore(text: string, index: number): string {
  if (index <= 0) return "";
  const last = text.charCodeAt(index - 1);
  if (isLowSurrogate(last)) {
    return index >= 2 && isHighSurrogate(text.charCodeAt(index - 2))
      ? text.slice(index - 2, index)
      : "";
  }
  return isHighSurrogate(last) ? "" : text.slice(index - 1, index);
}
/** Same matcher for both scanners, reporting UTF-8 byte offsets like bash_regex_match. */
const sharedMatchRegex: BashRegexMatcher = async (params) => {
  const regex = new RegExp(params.pattern, "gm");
  regex.lastIndex = Buffer.from(params.text)
    .subarray(0, params.start ?? 0)
    .toString("utf8").length;
  const found = regex.exec(params.text);
  return found
    ? {
        matched: true,
        match_text: found[0],
        match_offset: Buffer.byteLength(params.text.slice(0, found.index), "utf8"),
      }
    : { matched: false };
};

function mulberry32(seed: number): () => number {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Accumulates pieces of complete characters (or single invalid bytes) and their end offsets. */
class PieceBuilder {
  private readonly parts: Buffer[] = [];
  readonly boundaries: number[] = [0];
  length = 0;

  constructor(private readonly invalid: boolean) {}

  push(piece: Buffer): void {
    this.parts.push(piece);
    this.length += piece.length;
    this.boundaries.push(this.length);
  }

  randomText(rng: () => number, targetBytes: number): void {
    const pool = ["x", "y", " ", "\n", "é", "€", "😀", "ß", "α", "0", "_"].map((s) =>
      Buffer.from(s),
    );
    const bad = [Buffer.from([0xff]), Buffer.from([0x80])];
    const start = this.length;
    while (this.length - start < targetBytes) {
      if (this.invalid && rng() < 0.04) this.push(bad[Math.floor(rng() * bad.length)]!);
      else this.push(pool[Math.floor(rng() * pool.length)]!);
    }
  }

  result(): { bytes: Buffer; boundaries: number[] } {
    return { bytes: Buffer.concat(this.parts), boundaries: this.boundaries };
  }
}

interface GeneratedCase {
  bytes: Buffer;
  pages: Array<Record<string, unknown>>;
  pattern: BashWaitPattern;
  pageBytes: number;
  mode: string;
}

function generateCase(index: number, rng: () => number): GeneratedCase {
  const pageSizes = [65536, 65535, 65539, 20480, 32768, 7168];
  const pageBytes = pageSizes[index % pageSizes.length]!;
  const mode = index % 3 === 0 ? "running" : "completed";
  const invalid = index % 5 === 4;
  const patterns: BashWaitPattern[] = [
    { kind: "regex", source: "BEGIN[\\s\\S]*" },
    { kind: "regex", source: "BEGIN[\\s\\S]*?END" },
    { kind: "regex", source: "€[\\s\\S]*€" },
    { kind: "regex", source: "^READY" },
    { kind: "regex", source: "READY$" },
    { kind: "regex", source: "\\bREADY\\b" },
    { kind: "substring", value: "READY" },
    { kind: "substring", value: "€OK" },
  ];
  const pattern = patterns[index % patterns.length]!;
  const builder = new PieceBuilder(invalid);

  if (index % 4 === 0 || index % 4 === 2) {
    // Preamble then BEGIN and a payload sized 65..126 KiB, so a match held on
    // the first page grows past the 64 KiB window up to twice the window.
    builder.randomText(rng, Math.floor(rng() * 48 * 1024));
    builder.push(Buffer.from("BEGIN"));
    builder.push(Buffer.alloc(60 * 1024 + Math.floor(rng() * 66 * 1024), "x"));
  } else if (index % 4 === 1) {
    // A match placed right at the very end of the capture.
    builder.randomText(rng, 90 * 1024 + Math.floor(rng() * 90 * 1024));
    if (index % 8 === 1) builder.push(Buffer.from("BEGIN"));
    builder.push(Buffer.from(index % 2 === 1 ? "READY€OK" : "€END"));
  } else {
    // Several BEGIN and END markers across pages for competing greedy matches.
    for (let i = 0; i < 6; i++) {
      builder.push(Buffer.from("BEGIN"));
      builder.randomText(rng, 18 * 1024 + Math.floor(rng() * 30 * 1024));
      if (i % 2 === 0) builder.push(Buffer.from("END"));
      builder.push(Buffer.from("READY"));
    }
  }

  const { bytes, boundaries } = builder.result();
  const pages: Array<Record<string, unknown>> = [];
  if (mode === "completed") {
    for (let cursor = 0; ; ) {
      const page = bytes.subarray(cursor, cursor + pageBytes);
      const next = cursor + page.length;
      const hasMore = next < bytes.length;
      pages.push({
        status: "completed",
        mode: "pipes",
        output_chunk_base64: page.toString("base64"),
        output_next_offset: next,
        output_has_more: hasMore,
      });
      cursor = next;
      if (!hasMore || page.length === 0) break;
    }
  } else {
    // Running capture: pages arrive in bursts and the watch also polls when
    // caught up. Bursts end on piece boundaries so no running pause leaves a
    // half-decoded character pending (pinned separately in bash-watch-scan.test.ts).
    const burstBounds = new Set<number>([bytes.length]);
    for (
      let target = pageBytes * (0.5 + rng());
      target < bytes.length;
      target += pageBytes * (0.6 + rng() * 1.3)
    ) {
      const bound = boundaries.find((offset) => offset >= target) ?? bytes.length;
      burstBounds.add(bound);
    }
    let cursor = 0;
    const bounds = [...burstBounds].sort((a, z) => a - z);
    for (let i = 0; i < bounds.length; i++) {
      const avail = bounds[i]!;
      const last = i === bounds.length - 1;
      while (cursor < avail) {
        const page = bytes.subarray(cursor, Math.min(avail, cursor + pageBytes));
        const next = cursor + page.length;
        pages.push({
          status: last && next >= bytes.length ? "completed" : "running",
          mode: "pipes",
          output_chunk_base64: page.toString("base64"),
          output_next_offset: next,
          output_has_more: next < avail,
        });
        cursor = next;
      }
      if (!last && index % 2 === 1) {
        pages.push({
          status: "running",
          mode: "pipes",
          output_chunk_base64: "",
          output_next_offset: cursor,
          output_has_more: false,
        });
      }
    }
    if (bytes.length === 0) {
      pages.push({
        status: "completed",
        mode: "pipes",
        output_chunk_base64: "",
        output_next_offset: 0,
        output_has_more: false,
      });
    }
  }
  return { bytes, pages, pattern, pageBytes, mode };
}

/** Whether `offset` is the raw byte position of an occurrence of `match` in `bytes`. */
function isRealRawMatchOffset(bytes: Buffer, match: string, offset: number): boolean {
  if (offset < 0 || offset > bytes.length) return false;
  if (
    bytes.subarray(offset, offset + Buffer.byteLength(match, "utf8")).toString("utf8") === match
  ) {
    return true;
  }
  // When invalid bytes decoded to U+FFFD, compare through the raw byte mapping.
  const decoded = bytes.toString("utf8");
  const decodedLength = Buffer.byteLength(decoded, "utf8");
  for (let index = decoded.indexOf(match); index >= 0; index = decoded.indexOf(match, index + 1)) {
    const rawStart = originalByteOffset(
      bytes,
      Buffer.byteLength(decoded.slice(0, index), "utf8"),
      decodedLength,
    );
    if (rawStart === offset) return true;
  }
  return false;
}

describe("comparison with the 0.75.0 watch scanner", () => {
  test("finds every match the 0.75.0 scanner found over generated outputs and patterns", async () => {
    const rng = mulberry32(0x5eed2026);
    const total = 480;
    let oldFound = 0;
    for (let index = 0; index < total; index++) {
      const testCase = generateCase(index, rng);
      const oldScan = new OldWatchScan0750(testCase.pattern, sharedMatchRegex);
      let oldResult: { match: string; match_offset: number } | undefined;
      for (const data of testCase.pages) {
        oldResult = await oldScan.scan(data);
        if (oldResult || (isTerminalStatus(data.status) && data.output_has_more !== true)) break;
      }

      const newScan = new BashWatchScan(testCase.pattern, sharedMatchRegex);
      let newResult: { match: string; match_offset: number } | undefined;
      for (const data of testCase.pages) {
        const found = await newScan.scan(data);
        if (found) {
          newResult = { match: found.match, match_offset: found.match_offset };
          break;
        }
        if (isTerminalStatus(data.status) && !newScan.hasMore) break;
      }

      if (oldResult) oldFound++;
      if (oldResult && !newResult) {
        throw new Error(
          `case ${index} (${testCase.mode}, page ${testCase.pageBytes}, pattern ${JSON.stringify(testCase.pattern)}) matched at ${oldResult.match_offset} (length ${oldResult.match.length}) in 0.75.0 but not with the new scanner`,
        );
      }
      if (
        newResult &&
        !isRealRawMatchOffset(testCase.bytes, newResult.match, newResult.match_offset)
      ) {
        throw new Error(
          `case ${index}: match_offset ${newResult.match_offset} does not point at the match in the raw capture`,
        );
      }
    }
    // Guard against a generator that stopped producing matches at all.
    expect(oldFound).toBeGreaterThan(60);
    // 480 cases; a busy macOS test machine needed more than the usual 5 seconds.
  }, 60_000);
});
