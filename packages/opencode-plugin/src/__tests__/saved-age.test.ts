import { describe, expect, test } from "bun:test";

import { FUTURE_SKEW_TOLERANCE_MS, savedAgeMs } from "../shared/saved-age.js";

describe("savedAgeMs", () => {
  test("gives null only beyond a minute ahead of the set clock", () => {
    const now = 1_700_000_000_000;
    expect(savedAgeMs(now - 10_000, now)).toBe(10_000);
    expect(savedAgeMs(now, now)).toBe(0);
    expect(savedAgeMs(now + FUTURE_SKEW_TOLERANCE_MS, now)).toBe(0);
    expect(savedAgeMs(now + FUTURE_SKEW_TOLERANCE_MS + 1, now)).toBeNull();
    expect(savedAgeMs(Number.NaN, now)).toBeNull();
    expect(savedAgeMs(Number.POSITIVE_INFINITY, now)).toBeNull();
  });
});
