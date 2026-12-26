/**
 * The output scan behind the plugins' synchronous `bash_watch`: it follows a
 * task's captures page by page and looks for one pattern in them. The engine's
 * own watch (`crates/aft-tools/src/commands/bash_watch.rs`) follows the same
 * rules.
 */

import { isTerminalStatus } from "./bash-format.js";
import {
  BashOutputPageDecoder,
  OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT,
  REGEX_WINDOW_SCAN_INCOMPLETE_TEXT,
} from "./bash-output-page.js";

/** How much scanned output a regex watch keeps for a match that continues on the next page. */
const REGEX_SCAN_WINDOW_BYTES = 64 * 1024;

export type BashWaitPattern =
  | { kind: "substring"; value: string }
  | { kind: "regex"; source: string };

export type BashStatusWaited = {
  reason: "matched" | "exited" | "timeout" | "user_message" | "unavailable" | "aborted";
  /** Real time the watch held the call, measured on a monotonic clock. */
  elapsed_ms: number;
  /** Longest time this watch was allowed to hold the call; absent when it had no deadline. */
  limit_ms?: number;
  match?: string;
  match_offset?: number;
  match_stream?: "stdout" | "stderr";
  /** The watch ended without a match, but it did not check all of the output. */
  scan_incomplete?: boolean;
  /**
   * What was not checked. `output_dropped`: the output limit removed bytes
   * before the watch read them. `regex_window`: a regex match longer than the
   * scan window may have been missed.
   */
  scan_incomplete_reasons?: ("output_dropped" | "regex_window")[];
};

export type BashWatchMatch = Required<Pick<BashStatusWaited, "match" | "match_offset">> &
  Pick<BashStatusWaited, "match_stream">;

/** Sends `bash_regex_match` to the engine. A refused pattern must throw. */
export type BashRegexMatcher = (params: {
  pattern: string;
  text: string;
  start?: number;
}) => Promise<Record<string, unknown>>;

export function parseBashWaitPattern(value: unknown): BashWaitPattern | undefined {
  if (typeof value === "string") return { kind: "substring", value };
  if (
    typeof value === "object" &&
    value !== null &&
    "regex" in value &&
    typeof value.regex === "string"
  ) {
    return { kind: "regex", source: value.regex };
  }
  return undefined;
}

/** The sentences for what a watch did not check, each with a leading space. */
export function scanIncompleteText(waited: BashStatusWaited): string {
  return (waited.scan_incomplete_reasons ?? [])
    .map(
      (reason) =>
        ` ${reason === "output_dropped" ? OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT : REGEX_WINDOW_SCAN_INCOMPLETE_TEXT}`,
    )
    .join("");
}

/** One stream's position in its capture and the scanned text a later match may still need. */
class StreamScan {
  text = "";
  /** Byte offset in the capture where `text` starts. */
  baseOffset = 0;
  /**
   * The character just before a trimmed regex window. It is sent with the text
   * but the search starts after it, so the trimmed start never looks like the
   * start of the output.
   */
  context = "";
  /** Byte offset in the capture where the next page starts. */
  cursor = 0;
  hasMore = false;
  /** A regex match reached the end of `text` while more output was to be read. */
  held = false;
  /** The output limit removed bytes that this scan had not read. */
  outputDropped = false;
  decoder = new BashOutputPageDecoder();
  /** Bytes the output limit had removed from the front of the capture at the last page. */
  private removed = 0;

  /**
   * Moves every offset after the output limit removed the first `removed`
   * bytes of the capture. Returns whether the page just read, which was asked
   * for at the old offset, is still the one that comes next.
   */
  followCut(removed: number): boolean {
    const shift = removed - this.removed;
    if (shift <= 0) return true;
    this.removed = removed;
    const requested = this.cursor;
    if (requested < shift) {
      // What follows the gap must not be joined to the text before it.
      this.outputDropped = true;
      this.text = "";
      this.context = "";
      this.held = false;
      this.cursor = 0;
    } else {
      // Read the start of a character split across the page edge again.
      this.cursor = Math.max(0, requested - shift - this.decoder.pendingBytes);
      this.dropLeadingText(shift - this.baseOffset);
      this.baseOffset -= shift;
    }
    this.decoder = new BashOutputPageDecoder();
    return this.cursor === requested;
  }

  /** Cuts the text to what a match continuing on the next page can need. */
  trim(pattern: BashWaitPattern): boolean {
    const keepFrom =
      pattern.kind === "substring"
        ? substringKeepStart(this.text, pattern.value)
        : regexKeepStart(this.text);
    if (keepFrom <= 0) return false;
    if (pattern.kind === "regex") this.context = characterBefore(this.text, keepFrom);
    this.baseOffset += Buffer.byteLength(this.text.slice(0, keepFrom), "utf8");
    this.text = this.text.slice(keepFrom);
    return true;
  }

  /** Forgets text that no longer has an offset in the shortened capture. */
  private dropLeadingText(bytes: number): void {
    if (bytes <= 0) return;
    this.context = "";
    let kept = Buffer.from(this.text, "utf8").subarray(bytes);
    while (kept.length > 0 && (kept.readUInt8(0) & 0xc0) === 0x80) {
      kept = kept.subarray(1);
      bytes++;
    }
    this.text = kept.toString("utf8");
    this.baseOffset += bytes;
  }
}

/** Follows both captures of one task and looks for one pattern in them. */
export class BashWatchScan {
  private readonly output = new StreamScan();
  private readonly stderr = new StreamScan();
  /** Text was cut from the regex window and then more output was scanned. */
  private windowDropped = false;

  constructor(
    private readonly pattern: BashWaitPattern,
    private readonly matchRegex: BashRegexMatcher,
  ) {}

  /** Rejects an invalid regex before the watch starts to wait. */
  async validate(): Promise<void> {
    if (this.pattern.kind === "regex") {
      await this.matchRegex({ pattern: this.pattern.source, text: "" });
    }
  }

  /** Where the next `bash_status` page of each stream starts. */
  get cursor(): { output: number; stderr: number } {
    return { output: this.output.cursor, stderr: this.stderr.cursor };
  }

  /** Whether captured output remains that this scan has not read yet. */
  get hasMore(): boolean {
    return this.output.hasMore || this.stderr.hasMore;
  }

  /** What a watch that ends without a match did not check. */
  incomplete(
    exited: boolean,
  ): Pick<BashStatusWaited, "scan_incomplete" | "scan_incomplete_reasons"> {
    const reasons: BashStatusWaited["scan_incomplete_reasons"] = [];
    if (this.output.outputDropped || this.stderr.outputDropped) reasons.push("output_dropped");
    if (exited && this.windowDropped) reasons.push("regex_window");
    return reasons.length > 0 ? { scan_incomplete: true, scan_incomplete_reasons: reasons } : {};
  }

  /**
   * Scans the pages of a `bash_status` reply that was asked for at `cursor`.
   * The streams have separate buffers, so the end of stdout and the start of
   * stderr never form a match together; stdout is checked first and wins.
   */
  async scan(data: Record<string, unknown>): Promise<BashWatchMatch | undefined> {
    for (const name of ["output", "stderr"] as const) {
      const found = await this.scanStream(this[name], name, data);
      if (!found) continue;
      if (data.mode === "pty") return found;
      return { ...found, match_stream: name === "output" ? "stdout" : "stderr" };
    }
    return undefined;
  }

  private async scanStream(
    scan: StreamScan,
    name: "output" | "stderr",
    data: Record<string, unknown>,
  ): Promise<BashWatchMatch | undefined> {
    const page = data[`${name}_chunk_base64`];
    const bytes = typeof page === "string" ? Buffer.from(page, "base64") : Buffer.alloc(0);
    scan.hasMore = data[`${name}_has_more`] === true;
    const removed = data[`${name}_removed_bytes`];
    if (typeof removed === "number" && !scan.followCut(removed)) {
      scan.hasMore = true;
      return undefined;
    }

    // A stream really ends only when its task has exited and no captured
    // bytes remain; only then may a held-back partial character be flushed.
    const ended = isTerminalStatus(data.status) && !scan.hasMore;
    const chunk = scan.decoder.decode(bytes, scan.cursor, ended);
    const next = data[`${name}_next_offset`];
    scan.cursor = typeof next === "number" ? next : scan.cursor + bytes.length;

    // A held match is checked again once its stream is known to end there.
    if (chunk.text === "" && !(scan.held && !scan.hasMore)) return undefined;
    scan.held = false;
    if (chunk.text !== "") {
      // Trimmed only now, so a match of up to the window's size that ends on
      // this page is still whole.
      const trimmed = scan.trim(this.pattern);
      if (trimmed && this.pattern.kind === "regex") this.windowDropped = true;
      if (scan.text === "") scan.baseOffset = chunk.baseOffset;
      scan.text += chunk.text;
    }

    const found = await this.find(scan);
    if (!found) return undefined;
    // A page ends where the read stopped, not where the output ends. A regex
    // match reaching the end of the text may depend on what follows ($, \z,
    // \b, a greedy repeat), so it waits for the next page. A literal is
    // complete once its bytes are in.
    if (
      this.pattern.kind === "regex" &&
      scan.hasMore &&
      found.byteOffset + Buffer.byteLength(found.text, "utf8") ===
        Buffer.byteLength(scan.text, "utf8")
    ) {
      scan.held = true;
      return undefined;
    }
    return { match: found.text, match_offset: scan.baseOffset + found.byteOffset };
  }

  /** The first match in the scanned text, with its byte offset in that text. */
  private async find(scan: StreamScan): Promise<{ text: string; byteOffset: number } | undefined> {
    if (this.pattern.kind === "substring") {
      const index = scan.text.indexOf(this.pattern.value);
      if (index < 0) return undefined;
      return {
        text: this.pattern.value,
        byteOffset: Buffer.byteLength(scan.text.slice(0, index), "utf8"),
      };
    }
    const pattern = this.pattern.source;
    const start = Buffer.byteLength(scan.context, "utf8");
    const reply = await this.matchRegex(
      start === 0
        ? { pattern, text: scan.text }
        : { pattern, text: scan.context + scan.text, start },
    );
    if (reply.matched !== true) return undefined;
    // An engine without `start` searches from the beginning of the text, so a
    // match it reports inside the context may rest on a false start of input.
    // Dropping it misses a match rather than inventing one.
    const reported = Number(reply.match_offset ?? 0);
    const offset = Number.isFinite(reported) && reported >= 0 ? reported : 0;
    if (offset < start) return undefined;
    return {
      text: typeof reply.match_text === "string" ? reply.match_text : "",
      byteOffset: offset - start,
    };
  }
}

/** Where the last characters start that could begin a match of `pattern`. */
function substringKeepStart(text: string, pattern: string): number {
  const start = Math.max(0, text.length - Math.max(0, pattern.length - 1));
  // Half a character has no byte length of its own, so keep the whole pair.
  return splitsSurrogatePair(text, start) ? start - 1 : start;
}

function regexKeepStart(text: string): number {
  if (Buffer.byteLength(text, "utf8") <= REGEX_SCAN_WINDOW_BYTES) return 0;

  let low = 0;
  let high = text.length;
  while (low < high) {
    const mid = Math.floor((low + high) / 2);
    if (Buffer.byteLength(text.slice(mid), "utf8") > REGEX_SCAN_WINDOW_BYTES) {
      low = mid + 1;
    } else {
      high = mid;
    }
  }
  // A lone surrogate cannot be sent as JSON text. Moving forward past the
  // pair keeps the byte bound.
  return splitsSurrogatePair(text, low) ? low + 1 : low;
}

/** The whole character (one or two UTF-16 units) just before `index`. */
function characterBefore(text: string, index: number): string {
  return text.slice(splitsSurrogatePair(text, index - 1) ? index - 2 : index - 1, index);
}

function splitsSurrogatePair(text: string, index: number): boolean {
  const before = text.charCodeAt(index - 1);
  const after = text.charCodeAt(index);
  return before >= 0xd800 && before <= 0xdbff && after >= 0xdc00 && after <= 0xdfff;
}
