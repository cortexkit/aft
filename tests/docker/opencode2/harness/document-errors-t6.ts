export const DOCUMENT_ERRORS_SURFACE_ID = "grep..payload.document_errors";
export const DOCUMENT_ERRORS_HEADING = "Couldn't search these documents:";
export const DOCUMENT_ERRORS_FOLDER = "document-errors";

const SHOWN = 5;
const LINE = new RegExp(
  `^${DOCUMENT_ERRORS_FOLDER}/broken-\\d\\.docx: The file is damaged or incomplete, so AFT can't read its text\\.$`,
);

/** How many broken documents each fixture has. */
export function documentErrorsCount(fixture: unknown): number | undefined {
  if (fixture === "complete") return 1;
  if (fixture === "incomplete") return SHOWN + 1;
  return undefined;
}

/** The last line that the preview must show: its only file, or how many it left out. */
export function expectedDocumentErrorsEnd(fixture: unknown): string | undefined {
  if (fixture === "complete") return DOCUMENT_ERRORS_HEADING;
  if (fixture === "incomplete") return "and 1 more";
  return undefined;
}

/**
 * What is wrong with the preview in `text`, or undefined. Like the ignored
 * folders, this list tells about a gap; it isn't another page of matches, so
 * it has no trailer. Its files come in the order in which they were read.
 */
export function documentErrorsFault(text: string, fixture: unknown): string | undefined {
  const count = documentErrorsCount(fixture);
  if (count === undefined) return "unknown fixture";
  const lines = text.split(/\r?\n/);
  const start = lines.indexOf(DOCUMENT_ERRORS_HEADING);
  if (start < 0 || lines.lastIndexOf(DOCUMENT_ERRORS_HEADING) !== start) {
    return "the heading must appear exactly once";
  }
  const files = lines.slice(start + 1, start + 1 + Math.min(count, SHOWN));
  if (files.length !== Math.min(count, SHOWN) || !files.every((line) => LINE.test(line))) {
    return `unexpected file lines ${JSON.stringify(files)}`;
  }
  if (new Set(files).size !== files.length) return "a file is named twice";
  const more = lines.filter((line) => /^and \d+ more$/.test(line));
  const expected = count > SHOWN ? [`and ${count - SHOWN} more`] : [];
  if (JSON.stringify(more) !== JSON.stringify(expected)) {
    return `expected ${JSON.stringify(expected)} after the files, got ${JSON.stringify(more)}`;
  }
  return undefined;
}
