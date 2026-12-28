import { describe, expect, test } from "bun:test";
import { userConfigTurnsHistoryOff } from "../settings-shape.js";

describe("userConfigTurnsHistoryOff", () => {
  test("an explicit base off survives every host backup block", () => {
    const config = {
      backup: { enabled: false, max_depth: "invalid" },
      harnesses: { opencode: { backup: { max_depth: 7 } }, pi: { backup: { enabled: true } } },
    };
    expect(userConfigTurnsHistoryOff(config, "opencode")).toBe(true);
    expect(userConfigTurnsHistoryOff(config, "pi")).toBe(true);
  });

  test("a missing switch is not an unusable one", () => {
    expect(userConfigTurnsHistoryOff({}, "pi")).toBe(false);
    expect(userConfigTurnsHistoryOff({ backup: { max_file_size: 0 } }, "pi")).toBe(false);
    expect(userConfigTurnsHistoryOff({ backup: { enabled: null } }, "pi")).toBe(true);
    expect(userConfigTurnsHistoryOff({ backup: "invalid" }, "pi")).toBe(true);
  });

  test("an unusable switch affects only the host that set it", () => {
    const config = { backup: { enabled: true }, harnesses: { pi: { backup: { enabled: 1 } } } };
    expect(userConfigTurnsHistoryOff(config, "pi")).toBe(true);
    expect(userConfigTurnsHistoryOff(config, "opencode")).toBe(false);
  });
});
