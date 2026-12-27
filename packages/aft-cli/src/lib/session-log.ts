import { closeSync, fstatSync, openSync, readSync } from "node:fs";
import { engineLogLine } from "./engine-log-line.js";
import { isErrorLogLine } from "./issue-body.js";
import type { RecentSession } from "./sessions.js";

const MAX_SCAN_BYTES = 64 * 1024 * 1024;
const CHUNK_BYTES = 64 * 1024;
// Untagged engine lines often carry `root=/path` rather than a session tag.
// An explicit foreign path must not be attributed by timestamp alone.
const PROJECT_PATH = /\broot\s*=|(?:^|[\s"'(=])(?:\/[^\s"'(),]+|[A-Za-z]:[\\/][^\s"'(),]+)/;

export interface SessionLogResult {
  lines: string[];
  errors: string[];
  boundHit: boolean;
}

/** Read newest matching lines from the active log and its single rotated predecessor. */
export function readSessionLog(
  path: string,
  session: RecentSession,
  maxBytes = MAX_SCAN_BYTES,
): SessionLogResult {
  return readLogHistory([path, `${path}.1`], session, maxBytes);
}

/** Share the scan and output budgets across newest-first diagnostic log files. */
export function readLogHistory(
  files: string[],
  session: RecentSession | null,
  maxBytes = MAX_SCAN_BYTES,
  issuer?: string,
): SessionLogResult {
  const lines: string[] = [];
  const errors: string[] = [];
  const bareId = session?.id.replace(/^ses_/, "");
  const selectedTags = [`[ses_${bareId}]`, `[${bareId}]`];
  const tagPattern = /\[ses_[^\]\s]+\]|\[[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\]/;
  // The shared renderer escapes backslashes in a sentence. Match the root in
  // either spelling without decoding line breaks in the exported log text.
  const escapedRoot = session?.projectRoot?.replaceAll("\\", "\\\\");

  const accept = (line: string) => {
    if (!line) return;
    const engine = engineLogLine(line);
    const tag = engine?.fleet ? undefined : tagPattern.exec(line)?.[0];
    const bound = engine?.session;
    if (session && bound) {
      if (
        issuer !== undefined
          ? bound !== `${issuer}:${session.id}`
          : !bound.endsWith(`:${session.id}`)
      ) {
        return;
      }
    } else if (session && tag) {
      if (!selectedTags.includes(tag)) return;
    } else if (session) {
      const stamp = engine?.stamp ?? /^\[([^\]]+)\]/.exec(line)?.[1];
      const time = stamp ? Date.parse(stamp) : NaN;
      const inWindow =
        Number.isFinite(time) &&
        (session.startedAt === undefined || time >= session.startedAt) &&
        time <= session.lastActivity;
      if (session.projectRoot) {
        // When timestamps are available, a root mention outside the session's lifetime is not enough.
        if (Number.isFinite(time) && session.startedAt !== undefined && !inWindow) return;
        const mentionsRoot =
          line.includes(session.projectRoot) ||
          (engine?.fleet && escapedRoot && line.includes(escapedRoot));
        if (!mentionsRoot && (!inWindow || PROJECT_PATH.test(line))) return;
      } else if (!inWindow) {
        return;
      }
    }
    if (lines.length < 200) lines.push(line);
    if (errors.length < 20 && (engine?.level === "ERROR" || isErrorLogLine(line))) {
      errors.push(line);
    }
  };

  const { boundHit } = scanLogLines(
    files,
    (line) => {
      accept(line);
      return lines.length >= 200 && errors.length >= 20;
    },
    maxBytes,
  );
  return { lines: lines.reverse(), errors: errors.reverse(), boundHit };
}

/** Visit complete lines backwards within each file, until the visitor or byte budget stops the scan. */
export function scanLogLines(
  files: string[],
  visit: (line: string) => boolean,
  maxBytes = MAX_SCAN_BYTES,
): { boundHit: boolean; filesRead: number; readFailed: boolean } {
  let remaining = maxBytes;
  let filesRead = 0;
  let readFailed = false;
  for (const file of files) {
    let fd: number | undefined;
    try {
      fd = openSync(file, "r");
      const stat = fstatSync(fd);
      if (!stat.isFile()) {
        readFailed = true;
        continue;
      }
      filesRead++;
      let position = stat.size;
      let suffix = Buffer.alloc(0);
      // A complete final line is valid even without a trailing newline.
      while (position > 0 && remaining > 0) {
        const length = Math.min(CHUNK_BYTES, position, remaining);
        position -= length;
        remaining -= length;
        const chunk = Buffer.allocUnsafe(length);
        if (readSync(fd, chunk, 0, length, position) !== length) {
          readFailed = true;
          suffix = Buffer.alloc(0);
          break;
        }
        const bytes = Buffer.concat([chunk, suffix]);
        let end = bytes.length;
        for (let i = bytes.length - 1; i >= 0; i -= 1) {
          if (bytes[i] !== 10) continue;
          const line = logLine(bytes.subarray(i + 1, end));
          if (line && visit(line)) return { boundHit: false, filesRead, readFailed };
          end = i;
        }
        suffix = bytes.subarray(0, end);
      }
      if (position === 0) {
        const first = logLine(suffix);
        if (first && visit(first)) return { boundHit: false, filesRead, readFailed };
      } else if (remaining === 0) {
        // The incomplete oldest line is discarded.
        return { boundHit: true, filesRead, readFailed };
      }
    } catch (error) {
      // A missing or unreadable generation should not prevent reading the other one.
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") readFailed = true;
    } finally {
      if (fd !== undefined) closeSync(fd);
    }
  }
  return { boundHit: false, filesRead, readFailed };
}

function logLine(bytes: Buffer): string {
  return bytes.toString("utf8").replace(/\r$/, "");
}
