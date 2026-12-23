import { describe, expect, test } from "bun:test";
import { extractChannel } from "../../hooks/auto-update-checker/channel.js";

const cases: Record<string, [version: string | null, channel: string][]> = {
  "no version means latest": [
    [null, "latest"],
    ["", "latest"],
    ["  ", "latest"],
  ],
  "a tag name is its own channel": [
    ["latest", "latest"],
    ["beta", "beta"],
    ["next", "next"],
    ["my-team_build", "my-team_build"],
    ["v-next", "v-next"],
  ],
  "a release belongs to latest": [
    ["1.0.0", "latest"],
    ["v1.0.0", "latest"],
    ["v1", "latest"],
    ["1.0.0+beta.1", "latest"],
  ],
  "a prerelease belongs to the channel it starts with": [
    ["1.0.0-alpha", "alpha"],
    ["1.0.0-beta.10", "beta"],
    ["1.0.0-beta10", "beta"],
    ["1.0.0-rc.1", "rc"],
    ["0.0.0-canary.20260101.abc", "canary"],
    ["1.0.0-next.0", "next"],
    ["v1.0.0-rc2+build.5", "rc"],
    ["1.0.0-beta.1+alpha", "beta"],
  ],
  "any other prerelease belongs to latest": [
    ["1.0.0-dev", "latest"],
    ["1.0.0-0", "latest"],
    ["1.0.0-betamax.1", "latest"],
    ["1.0.0-20260101.beta", "latest"],
    ["1.0.0-dev.beta.1", "latest"],
  ],
  "a range belongs to the channel of its first version": [
    ["^1.0.0-beta.1", "beta"],
    ["~v1.0.0-rc.1", "rc"],
    [">= 1.0.0-alpha.2 <2.0.0", "alpha"],
    ["^1.0.0", "latest"],
    ["1.x", "latest"],
    ["*", "latest"],
  ],
};

describe("extractChannel", () => {
  for (const [name, examples] of Object.entries(cases)) {
    test(name, () => {
      expect(examples.map(([version]) => [version, extractChannel(version)])).toEqual(examples);
    });
  }
});
