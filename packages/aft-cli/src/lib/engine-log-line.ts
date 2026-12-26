export const ISO_LOG_TIMESTAMP = "(\\d{4}-\\d{2}-\\d{2}T\\d{2}:\\d{2}:\\d{2}(?:\\.\\d{3})?Z)";
const LEVEL = "(TRACE|DEBUG|INFO|WARN|ERROR)";
const FLEET_LINE = new RegExp(`^${ISO_LOG_TIMESTAMP} ${LEVEL} {1,2}aft(?:\\.lsp)?:(?: |$)`);
const LEGACY_LINE = new RegExp(`^${ISO_LOG_TIMESTAMP} \\[aft(?:-lsp)?\\] ${LEVEL}(?: |$)`);

/** Rotated native logs can still use the old wire format. */
export function engineLogLine(line: string) {
  const fleet = FLEET_LINE.exec(line);
  const head = fleet ?? LEGACY_LINE.exec(line);
  if (!head) return undefined;
  const message = line.slice(head[0].length);
  // Only a bound field immediately after the logger identifies the session.
  // A message can mention a different session as part of its diagnostic text.
  const session = fleet ? /^\[session=([^\s\]]+:[^\s\]]+)\]/.exec(message)?.[1] : undefined;
  return { stamp: head[1], level: head[2], message, session, fleet: fleet !== null };
}
