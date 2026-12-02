import { dirname } from "node:path";
import { stripVTControlCharacters } from "node:util";
import { engineLogFiles } from "../lib/engine-log-files.js";
import { type SanitizeContext, sanitizeContent } from "../lib/sanitize.js";
import { scanLogLines } from "../lib/session-log.js";

const WINDOW_HOURS = 24;
const NEWEST_LINES = 5;
const ISO_STAMP = "(\\d{4}-\\d{2}-\\d{2}T\\d{2}:\\d{2}:\\d{2}(?:\\.\\d{3})?Z)";
const PLUGIN_LINE = new RegExp(`^\\[${ISO_STAMP}\\] (WARN|ERROR) `);
const ENGINE_LINE = new RegExp(`^${ISO_STAMP} \\[aft(?:-lsp)?\\] (WARN|ERROR) `);

export function recentLogLines(
  logPaths: string[],
  context: SanitizeContext,
  now = Date.now(),
  maxBytes?: number,
): string[] {
  const files = new Set(
    logPaths.flatMap((path) => [path, `${path}.1`, ...engineLogFiles(dirname(path))]),
  );
  const since = now - WINDOW_HOURS * 3_600_000;
  const newest: { time: number; line: string }[] = [];
  let warnings = 0;
  let errors = 0;
  const { boundHit, filesRead, readFailed } = scanLogLines(
    [...files],
    (line) => {
      const match = PLUGIN_LINE.exec(line) ?? ENGINE_LINE.exec(line);
      if (!match) return false;
      const time = Date.parse(match[1]);
      if (!Number.isFinite(time) || time < since || time > now) return false;
      if (match[2] === "WARN") warnings++;
      else errors++;
      if (newest.length < NEWEST_LINES || time > newest[NEWEST_LINES - 1].time) {
        newest.push({ time, line });
        newest.sort((a, b) => b.time - a.time);
        if (newest.length > NEWEST_LINES) newest.pop();
      }
      return false;
    },
    maxBytes,
  );
  if (filesRead === 0) return [readFailed ? "Could not read AFT logs." : "No AFT logs found."];

  return [
    `${warnings} WARN, ${errors} ERROR in the last ${WINDOW_HOURS} hours${boundHit || readFailed ? " (partial scan)" : ""}.`,
    ...newest.map(({ line }) => sanitizeContent(stripVTControlCharacters(line), context)),
  ];
}
