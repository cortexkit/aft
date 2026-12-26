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
  originalByteOffset,
  REGEX_WINDOW_SCAN_INCOMPLETE_TEXT,
} from "./bash-output-page.js";

/** How much scanned output a regex watch keeps for a match that continues on the next page. */
const REGEX_SCAN_WINDOW_BYTES = 64 * 1024;
/**
 * Most text a held regex match may keep from its start: twice the window. A
 * match still growing past that is let go and the buffer trims as usual.
 */
const REGEX_HELD_MATCH_CAP_BYTES = 2 * REGEX_SCAN_WINDOW_BYTES;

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

/** One stream's position in its capture and the scanned bytes a later match may still need. */
class StreamScan {
  bytes: Buffer = Buffer.alloc(0);
  /** Byte offset in the capture where `bytes` starts. */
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
  /**
   * Byte offset in the capture where a held regex match starts, in the same
   * raw byte coordinates as `baseOffset` so invalid UTF-8 never shifts it.
   */
  heldOffset: number | undefined = undefined;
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
      // What follows the gap must not be joined to the bytes before it.
      this.outputDropped = true;
      this.bytes = Buffer.alloc(0);
      this.context = "";
      this.heldOffset = undefined;
      this.cursor = 0;
    } else {
      // Read the start of a character split across the page edge again.
      this.cursor = Math.max(0, requested - shift - this.decoder.pendingBytes);
      if (shift > this.baseOffset) {
        this.context = "";
        this.dropLeadingBytes(shift - this.baseOffset);
      }
      this.baseOffset -= shift;
      if (this.heldOffset !== undefined) {
        this.heldOffset = this.heldOffset >= shift ? this.heldOffset - shift : undefined;
      }
    }
    this.decoder = new BashOutputPageDecoder();
    return this.cursor === requested;
  }

  /** Keeps enough scanned output for a match continuing on the next page, from its held start if any. */
  trim(literal: Buffer | undefined, incomingBytes: number): boolean {
    if (literal !== undefined) {
      const overlap = Math.max(0, literal.length - 1);
      if (this.bytes.length > overlap) this.dropLeadingBytes(this.bytes.length - overlap);
      return false;
    }
    const text = this.bytes.toString("utf8");
    const textLength = Buffer.byteLength(text, "utf8");
    let keepFrom = regexKeepStart(text, textLength);
    if (this.heldOffset !== undefined) {
      const heldRaw = this.heldOffset - this.baseOffset;
      if (heldRaw >= 0 && heldRaw <= this.bytes.length) {
        // A held start sits on a character boundary, so decoding the raw prefix
        // up to it gives the exact position in `text` where the match begins.
        // The cap counts the page being added so the kept match stays within it.
        if (this.bytes.length - heldRaw + incomingBytes <= REGEX_HELD_MATCH_CAP_BYTES) {
          const heldPrefix = this.bytes.subarray(0, heldRaw).toString("utf8");
          keepFrom = Math.min(keepFrom, heldPrefix.length);
        }
      }
    }
    if (keepFrom === 0) return false;
    this.context = characterBefore(text, keepFrom);
    const prefixLength = Buffer.byteLength(text.slice(0, keepFrom), "utf8");
    this.dropLeadingBytes(originalByteOffset(this.bytes, prefixLength, textLength));
    return true;
  }

  private dropLeadingBytes(bytes: number): void {
    this.bytes = this.bytes.subarray(bytes);
    this.baseOffset += bytes;
  }
}

/** Follows both captures of one task and looks for one pattern in them. */
export class BashWatchScan {
  private readonly output = new StreamScan();
  private readonly stderr = new StreamScan();
  private readonly pattern:
    | { kind: "substring"; value: string; bytes: Buffer }
    | { kind: "regex"; source: string };
  /** Text was cut from the regex window and then more output was scanned. */
  private windowDropped = false;

  constructor(
    pattern: BashWaitPattern,
    private readonly matchRegex: BashRegexMatcher,
  ) {
    this.pattern =
      pattern.kind === "substring"
        ? { ...pattern, bytes: Buffer.from(pattern.value, "utf8") }
        : pattern;
  }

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

    // Regex needs whole characters, even across pages. A literal can search
    // the original bytes as soon as they arrive.
    const literal = this.pattern.kind === "substring" ? this.pattern.bytes : undefined;
    const chunk =
      literal === undefined
        ? scan.decoder.completeBytes(
            bytes,
            scan.cursor,
            isTerminalStatus(data.status) && !scan.hasMore,
          )
        : { bytes, baseOffset: scan.cursor };
    const next = data[`${name}_next_offset`];
    scan.cursor = typeof next === "number" ? next : scan.cursor + bytes.length;

    // A held match is checked again when new text arrives or no bytes follow it.
    const moreText = scan.hasMore || scan.decoder.pendingBytes > 0;
    if (chunk.bytes.length === 0 && !(scan.heldOffset !== undefined && !moreText)) return undefined;
    if (chunk.bytes.length > 0) {
      // Trimmed only now, so a match of up to the window's size that ends on
      // this page is still whole.
      if (scan.trim(literal, chunk.bytes.length)) this.windowDropped = true;
      if (scan.bytes.length === 0) scan.baseOffset = chunk.baseOffset;
      scan.bytes = scan.bytes.length === 0 ? chunk.bytes : Buffer.concat([scan.bytes, chunk.bytes]);
    }

    return this.find(scan, moreText);
  }

  private async find(scan: StreamScan, moreText: boolean): Promise<BashWatchMatch | undefined> {
    // Set again below only if this search leaves a regex match waiting for more output.
    scan.heldOffset = undefined;
    if (this.pattern.kind === "substring") {
      const index = scan.bytes.indexOf(this.pattern.bytes);
      if (index < 0) return undefined;
      return { match: this.pattern.value, match_offset: scan.baseOffset + index };
    }
    const pattern = this.pattern.source;
    const text = scan.bytes.toString("utf8");
    const start = Buffer.byteLength(scan.context, "utf8");
    const reply = await this.matchRegex(
      start === 0 ? { pattern, text } : { pattern, text: scan.context + text, start },
    );
    if (reply.matched !== true) return undefined;
    // An engine without `start` searches from the beginning of the text, so a
    // match it reports inside the context may rest on a false start of input.
    // Dropping it misses a match rather than inventing one.
    const reported = Number(reply.match_offset ?? 0);
    const offset = Number.isFinite(reported) && reported >= 0 ? reported : 0;
    if (offset < start) return undefined;
    const match = typeof reply.match_text === "string" ? reply.match_text : "";
    const textLength = Buffer.byteLength(text, "utf8");
    const decodedOffset = offset - start;
    if (decodedOffset > textLength) return undefined;
    const rawOffset = originalByteOffset(scan.bytes, decodedOffset, textLength);
    // A regex match at the end of the decoded window may depend on what follows
    // ($, \z, \b, a greedy repeat), so wait if there are more bytes to decode.
    if (moreText && decodedOffset + Buffer.byteLength(match, "utf8") === textLength) {
      scan.heldOffset = scan.baseOffset + rawOffset;
      return undefined;
    }
    return {
      match,
      match_offset: scan.baseOffset + rawOffset,
    };
  }
}

function regexKeepStart(text: string, textLength: number): number {
  if (textLength <= REGEX_SCAN_WINDOW_BYTES) return 0;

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
