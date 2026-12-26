/**
 * How far ahead of the reader's clock a saved wall-clock timestamp may lie
 * before its age is unknown. Small offsets are clock jitter; larger ones mean
 * the clock changed after the time was saved.
 */
export const FUTURE_SKEW_TOLERANCE_MS = 60_000;

/**
 * Age in milliseconds of a saved wall-clock time, or `null` when it lies more
 * than a minute in the future. `null` means unknown age, never fresh: callers
 * that treat a negative or clamped age as fresh keep entries written under a
 * wrong clock until that clock catches up.
 */
export function savedAgeMs(thenMs: number, nowMs: number): number | null {
  if (!Number.isFinite(thenMs) || !Number.isFinite(nowMs)) return null;
  if (thenMs > nowMs) {
    return thenMs - nowMs <= FUTURE_SKEW_TOLERANCE_MS ? 0 : null;
  }
  return nowMs - thenMs;
}
