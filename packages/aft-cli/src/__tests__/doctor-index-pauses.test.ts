import { expect, test } from "bun:test";
import { indexPauseLines } from "../doctor/index-pauses.js";

const since = Date.parse("2026-10-19T10:00:00Z");
const after = Date.parse("2026-10-19T10:30:00Z");
const noSample = Date.parse("2026-10-19T10:00:05Z");

function render(reply: unknown) {
  return indexPauseLines((args) => {
    expect(args).toEqual(["doctor-index-pauses"]);
    return { ok: true, stdout: JSON.stringify(reply), status: 0, stderr: "" };
  });
}

test("doctor lists both projects in a paused family with their write classes and retry conditions", () => {
  const report = render({
    status: "checked",
    families: [
      {
        roots: ["/projects/a", "/projects/b"],
        writes: [
          {
            class: "large",
            since_ms: since,
            retry: {
              kind: "free_space_growth",
              max_growth_bytes: 2 ** 30,
              no_growth_after_ms: after,
              no_sample_after_ms: noSample,
            },
          },
          { class: "small", since_ms: since, retry: { kind: "backoff", after_ms: noSample } },
        ],
      },
    ],
  });
  const details = [
    "  Large writes paused since 2026-10-19 10:00:00 UTC.",
    "  Retry when free space grows by 1% of the disk (up to 1 GiB), or from 2026-10-19 10:30:00 UTC.",
    "  If free space can't be measured: eligible from 2026-10-19 10:00:05 UTC.",
    "  Small writes paused since 2026-10-19 10:00:00 UTC.",
    "  Eligible to retry from 2026-10-19 10:00:05 UTC.",
  ];
  expect(report).toEqual({
    paused: true,
    lines: ["/projects/a", ...details, "/projects/b", ...details],
  });
});

test("doctor distinguishes a checked empty pause report from an absent or unreachable module", () => {
  expect(render({ status: "checked", families: [] })).toEqual({
    paused: false,
    lines: ["No index writes are paused."],
  });
  expect(render({ status: "not_running" })).toEqual({
    paused: false,
    lines: ["No running AFT module found. Pauses do not survive restart."],
  });
  expect(render({ status: "not_configured" })).toEqual({
    paused: false,
    lines: ["Could not check index pauses: no CortexKit daemon connection is configured."],
  });
  expect(
    render({ status: "unavailable", error: "daemon connection failed: connection refused" }),
  ).toEqual({
    paused: false,
    lines: ["Could not check index pauses: daemon connection failed: connection refused"],
  });
  expect(render({ status: "checked", families: null })).toEqual({
    paused: false,
    lines: ["Could not check index pauses: the AFT binary returned an invalid pause report."],
  });
});
