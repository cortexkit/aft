import type { BashRemoteTiming } from "./protocol.js";

export function formatBashRemoteTiming(
  timing: BashRemoteTiming | undefined,
  formatDurationMs: (ms: number) => string,
): string {
  if (timing?.phase === "queued") {
    return " (queued the whole time)";
  }
  if (timing?.phase === "running") {
    return ` (queued ${formatDurationMs(timing.queued_ms)}, then running ${formatDurationMs(timing.running_ms)})`;
  }
  return "";
}
