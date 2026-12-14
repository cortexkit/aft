import type { BashRemoteTiming } from "./protocol.js";

export function formatBashRemoteTiming(
  timing: BashRemoteTiming | undefined,
  formatDurationMs: (ms: number) => string,
): string {
  if (timing?.phase === "queued") {
    const position = timing.position === undefined ? "" : `, position ${timing.position}`;
    return ` (queued the whole time${position})`;
  }
  if (timing?.phase === "running") {
    return ` (queued ${formatDurationMs(timing.queued_ms)}, then running ${formatDurationMs(timing.running_ms)})`;
  }
  return "";
}
