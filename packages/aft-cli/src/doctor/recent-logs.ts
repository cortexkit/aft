import { dirname } from "node:path";
import { stripVTControlCharacters } from "node:util";
import { engineLogFiles } from "../lib/engine-log-files.js";
import { engineLogLine, ISO_LOG_TIMESTAMP } from "../lib/engine-log-line.js";
import { type SanitizeContext, sanitizeContent } from "../lib/sanitize.js";
import { scanLogLines } from "../lib/session-log.js";

const WINDOW_HOURS = 24;
const NEWEST_LINES = 5;
const TOP_KIND_LINES = 3;
const KIND_MAX_CHARS = 80;
const PLUGIN_LINE = new RegExp(`^\\[${ISO_LOG_TIMESTAMP}\\] (WARN|ERROR) `);
// A kind groups log lines that differ only in numbers or trailing metadata.
// Like the perf sweep's top-WARN shapes, digit runs become N and the text is
// truncated; the field cuts additionally drop trailing metadata. Sanitizing
// before grouping keeps paths, secrets and user names out of the counts.
const KIND_CUT_FIELDS = [" session=", " channel=", " corr=", " root="];
const KIND_TAG_PREFIX = /^\[[^\]\r\n]+\]\s*/;
const DIGIT_RUN = /\d+/g;

/**
 * Group key for one WARN/ERROR message: the text after the level and its
 * optional `[tag]`, with digit runs replaced by N, cut before trailing
 * metadata fields (or 80 characters), and sanitized like the newest lines so
 * grouped counts never leak paths, secrets or user names.
 */
function normalizeKind(message: string, context: SanitizeContext): string {
  const untagged = message.replace(KIND_TAG_PREFIX, "");
  const sanitized = sanitizeContent(stripVTControlCharacters(untagged), context);
  const normalized = sanitized.replace(DIGIT_RUN, "N");
  let end = normalized.length;
  for (const field of KIND_CUT_FIELDS) {
    const index = normalized.indexOf(field);
    if (index !== -1 && index < end) end = index;
  }
  return normalized.slice(0, end).slice(0, KIND_MAX_CHARS).trim();
}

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
  const kindCounts = new Map<string, { level: string; kind: string; count: number }>();
  const { boundHit, filesRead, readFailed } = scanLogLines(
    [...files],
    (line) => {
      const plugin = PLUGIN_LINE.exec(line);
      const entry = plugin
        ? { stamp: plugin[1], level: plugin[2], message: line.slice(plugin[0].length) }
        : engineLogLine(line);
      if (!entry || (entry.level !== "WARN" && entry.level !== "ERROR")) return false;
      const time = Date.parse(entry.stamp);
      if (!Number.isFinite(time) || time < since || time > now) return false;
      const { level } = entry;
      if (level === "WARN") warnings++;
      else errors++;
      const kind = normalizeKind(entry.message, context);
      const key = `${level}\n${kind}`;
      const previous = kindCounts.get(key);
      if (previous) previous.count++;
      else kindCounts.set(key, { level, kind, count: 1 });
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

  const topKinds = [...kindCounts.values()]
    .sort(
      (a, b) =>
        b.count - a.count ||
        (a.level < b.level ? -1 : a.level > b.level ? 1 : 0) ||
        (a.kind < b.kind ? -1 : a.kind > b.kind ? 1 : 0),
    )
    .slice(0, TOP_KIND_LINES)
    .map(({ level, kind, count }) => `  ${count.toLocaleString("en-US")} × ${level} ${kind}`);

  return [
    `${warnings} WARN, ${errors} ERROR in the last ${WINDOW_HOURS} hours${boundHit || readFailed ? " (partial scan)" : ""}.`,
    ...topKinds,
    ...newest.map(({ line }) => sanitizeContent(stripVTControlCharacters(line), context)),
  ];
}
