/**
 * Shared handling of raw bash output pages. `bash_status` returns task output
 * in byte pages of at most 64 KiB, with `output_has_more` / `stderr_has_more`
 * saying whether captured bytes remain past the page.
 */

/**
 * Watch result text when the watch limit ends while an exited task still has
 * captured output left to scan. The wording matches the engine's own watch
 * (`commands/bash_watch.rs`), so every host reports this case the same way.
 */
export const TERMINAL_SCAN_INCOMPLETE_TEXT =
  "watch limit reached while scanning captured output. The task already exited; the pattern scan is incomplete. Use a longer watch or paged raw output to inspect the remaining bytes.";

/**
 * Added to an exited task's no-match watch result when a regex scan had to
 * drop older output from its 64 KiB window, so the non-match is not a
 * complete answer. Literal patterns never get it: the tail they keep is
 * exact. The text is the engine's `REGEX_WINDOW_SCAN_INCOMPLETE` in
 * `commands/bash_watch.rs`; a bridge test keeps the two identical.
 */
export const REGEX_WINDOW_SCAN_INCOMPLETE_TEXT =
  "No match found, but the scan is incomplete: a regex match longer than 64 KiB may have been missed. Literal patterns are always scanned in full.";

/**
 * Added to a no-match watch result when the output limit removed bytes the
 * watch had not read. The text is the engine's
 * `OUTPUT_DROPPED_SCAN_INCOMPLETE` in `commands/bash_watch.rs`; a bridge test
 * keeps the two identical.
 */
export const OUTPUT_DROPPED_SCAN_INCOMPLETE_TEXT =
  "Some output was dropped before this watch read it (the 100 MiB output limit); a match there was not checked.";

/**
 * Decodes one stream's raw pages without turning a UTF-8 character split
 * across a page edge into replacement characters. The incomplete tail of a
 * page (at most three bytes) is held back and decoded with the next page;
 * `end` flushes it when the stream really ends. `baseOffset` is the byte
 * offset in the stream where the returned text starts.
 */
export class BashOutputPageDecoder {
  private pending: Buffer = Buffer.alloc(0);
  private pendingOffset = 0;

  /** Bytes at the end of the last page that are held back for the next one. */
  get pendingBytes(): number {
    return this.pending.length;
  }

  decode(bytes: Buffer, offset: number, end: boolean): { text: string; baseOffset: number } {
    const complete = this.completeBytes(bytes, offset, end);
    return { text: complete.bytes.toString("utf8"), baseOffset: complete.baseOffset };
  }

  /** Returns the same complete prefix as `decode` without losing the original bytes. */
  completeBytes(
    bytes: Buffer,
    offset: number,
    end: boolean,
  ): { bytes: Buffer; baseOffset: number } {
    const contiguous =
      this.pending.length > 0 && offset === this.pendingOffset + this.pending.length;
    const baseOffset = contiguous ? this.pendingOffset : offset;
    const combined = contiguous ? Buffer.concat([this.pending, bytes]) : bytes;
    const cut = end ? combined.length : completePrefixLength(combined);
    // Copy the at-most-three-byte carry instead of retaining a whole page's backing buffer.
    this.pending = Buffer.from(combined.subarray(cut));
    this.pendingOffset = baseOffset + cut;
    return { bytes: combined.subarray(0, cut), baseOffset };
  }
}

/**
 * Length of the longest prefix of `bytes` that does not end inside a
 * character that the next bytes could still complete. A trailing sequence
 * that can never become valid UTF-8 is kept, so it decodes as replacement
 * characters now rather than being held back.
 */
function completePrefixLength(bytes: Buffer): number {
  if (bytes.length === 0) return 0;
  let lead = bytes.length - 1;
  for (let count = 0; count < 3 && lead > 0 && (bytes.readUInt8(lead) & 0xc0) === 0x80; count++) {
    lead--;
  }
  const width = utf8Width(bytes.readUInt8(lead));
  const available = bytes.length - lead;
  return available < width && utf8PrefixWidth(bytes, lead, width) === available
    ? lead
    : bytes.length;
}

/** Maps a character boundary in the decoded text back to the original capture bytes. */
export function originalByteOffset(bytes: Buffer, offset: number, decodedLength: number): number {
  // Lossy decoding cannot shorten the byte length: each replacement takes three
  // bytes and replaces at most three. Equal lengths need no offset adjustment.
  if (decodedLength === bytes.length) return offset;
  let decoded = 0;
  let raw = 0;
  while (decoded < offset) {
    const width = utf8Width(bytes.readUInt8(raw));
    const consumed = utf8PrefixWidth(bytes, raw, width);
    decoded += width === consumed ? width : 3;
    raw += consumed;
  }
  return raw;
}

function utf8Width(first: number): number {
  if (first < 0x80) return 1;
  if (first >= 0xc2 && first <= 0xdf) return 2;
  if (first >= 0xe0 && first <= 0xef) return 3;
  if (first >= 0xf0 && first <= 0xf4) return 4;
  return 0;
}

/** A malformed sequence consumes only the prefix that could have made one valid character. */
function utf8PrefixWidth(bytes: Buffer, lead: number, width: number): number {
  if (width <= 1) return 1;
  const first = bytes.readUInt8(lead);
  let count = 1;
  for (; count < width && lead + count < bytes.length; count++) {
    const byte = bytes.readUInt8(lead + count);
    if ((byte & 0xc0) !== 0x80) break;
    if (
      count === 1 &&
      ((first === 0xe0 && byte < 0xa0) ||
        (first === 0xed && byte >= 0xa0) ||
        (first === 0xf0 && byte < 0x90) ||
        (first === 0xf4 && byte >= 0x90))
    )
      break;
  }
  return count;
}
