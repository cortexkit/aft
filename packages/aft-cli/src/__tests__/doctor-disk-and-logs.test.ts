import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { diskSpaceLines } from "../doctor/disk-space.js";
import { recentLogLines } from "../doctor/recent-logs.js";

test("doctor passes resolved roots to the native disk check and displays one row per device", () => {
  const disks = diskSpaceLines(
    [
      {
        storageDir: {
          path: "/durable",
          cacheRoot: "/cache/aft",
          exists: true,
          accessible: true,
          sizesByKey: {},
        },
      },
    ],
    (args) => {
      expect(args).toEqual(["doctor-disk-space", "/durable", "/cache/aft"]);
      return {
        ok: true,
        stdout: JSON.stringify([
          {
            roots: ["/durable", "/cache/aft"],
            space: { free_bytes: 1 << 30, total_bytes: 100 * 2 ** 30, low: true },
          },
        ]),
        stderr: "",
        status: 0,
      };
    },
  );
  expect(disks).toEqual([
    { text: "1.0 GB free of 100.0 GB (low) — /durable, /cache/aft", low: true },
  ]);
});

const now = Date.parse("2026-10-19T12:00:00Z");

test("doctor counts all recent WARN and ERROR lines and redacts the newest five across log generations", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-logs-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    writeFileSync(
      `${plugin}.1`,
      [
        "[2026-10-18T11:59:59.999Z] WARN [aft-plugin] outside the window",
        "[2026-10-18T12:00:00.000Z] WARN [aft-plugin] inclusive window start",
      ].join("\n"),
    );
    writeFileSync(
      plugin,
      [
        "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] older warning",
        ...Array.from(
          { length: 205 },
          (_, i) => `[2026-10-19T10:01:00.000Z] INFO [aft-plugin] WARN is just text ${i}`,
        ),
        "[2026-10-19T11:00:00.000Z] ERROR [aft-plugin] request failed in /private/project/src",
        "[2026-10-19T13:00:00.000Z] ERROR [aft-plugin] future line",
      ].join("\n"),
    );
    writeFileSync(
      join(dir, "aft-41.log.1"),
      "2026-10-19T10:30:00Z [aft] WARN older engine warning",
    );
    writeFileSync(
      join(dir, "aft-41.log"),
      [
        "2026-10-19T10:40:00.000Z WARN  aft: [session=pi:fixture] engine warning",
        "2026-10-19T11:30:00.000Z WARN  aft.lsp: read /home/alice/cache",
        "2026-10-19T11:59:00.000Z ERROR aft: Authorization: Bearer sk-longsecret123",
      ].join("\n"),
    );
    writeFileSync(join(dir, "other.log"), "2026-10-19T12:00:00Z [aft] ERROR wrong file");
    expect(
      recentLogLines(
        [plugin],
        { projectRoots: ["/private/project"], home: "/home/alice", username: "alice" },
        now,
      ),
    ).toEqual([
      "5 WARN, 2 ERROR in the last 24 hours.",
      "  1 × ERROR Authorization: Bearer <REDACTED_SECRET>",
      "  1 × ERROR request failed in <PROJECT>/src",
      "  1 × WARN engine warning",
      "2026-10-19T11:59:00.000Z ERROR aft: Authorization: Bearer <REDACTED_SECRET>",
      "2026-10-19T11:30:00.000Z WARN  aft.lsp: read ~/cache",
      "[2026-10-19T11:00:00.000Z] ERROR [aft-plugin] request failed in <PROJECT>/src",
      "2026-10-19T10:40:00.000Z WARN  aft: [session=pi:fixture] engine warning",
      "2026-10-19T10:30:00Z [aft] WARN older engine warning",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("doctor labels a bounded log scan as partial instead of claiming complete counts", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-logs-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    const recent = "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] recent";
    writeFileSync(plugin, `partial older line\n${recent}\n`);
    expect(recentLogLines([plugin], {}, now, recent.length + 2)).toEqual([
      "1 WARN, 0 ERROR in the last 24 hours (partial scan).",
      "  1 × WARN recent",
      recent,
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("doctor lists the three most common log kinds with counts, normalized and cut", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-kinds-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    writeFileSync(
      plugin,
      [
        "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search total=120ms session=ses_aaa corr=111",
        "[2026-10-19T10:01:00.000Z] WARN [aft-plugin] slow tool_call name=search total=340ms session=ses_bbb corr=222",
        "[2026-10-19T10:02:00.000Z] WARN [aft-plugin] slow tool_call name=search total=2100ms",
        "[2026-10-19T10:03:00.000Z] ERROR [aft-plugin] request failed with code 500",
        "[2026-10-19T10:04:00.000Z] ERROR [aft-plugin] request failed with code 503",
        "[2026-10-19T10:05:00.000Z] ERROR [aft-plugin] request failed with code 504",
        "[2026-10-19T10:06:00.000Z] ERROR [aft-plugin] request failed with code 507",
        "[2026-10-19T10:07:00.000Z] WARN [aft-plugin] connection reset peer=1.2.3.4 session=ses_ccc corr=333",
        "[2026-10-19T10:08:00.000Z] WARN [aft-plugin] connection reset peer=10.20.30.40 channel=main corr=444",
        "[2026-10-19T10:09:00.000Z] WARN [aft-plugin] cache miss for item 123",
      ].join("\n"),
    );
    expect(recentLogLines([plugin], {}, now)).toEqual([
      "6 WARN, 4 ERROR in the last 24 hours.",
      "  4 × ERROR request failed with code N",
      "  3 × WARN slow tool_call name=search total=Nms",
      "  2 × WARN connection reset peer=N.N.N.N",
      "[2026-10-19T10:09:00.000Z] WARN [aft-plugin] cache miss for item 123",
      "[2026-10-19T10:08:00.000Z] WARN [aft-plugin] connection reset peer=10.20.30.40 channel=main corr=444",
      "[2026-10-19T10:07:00.000Z] WARN [aft-plugin] connection reset peer=1.2.3.4 session=ses_ccc corr=333",
      "[2026-10-19T10:06:00.000Z] ERROR [aft-plugin] request failed with code 507",
      "[2026-10-19T10:05:00.000Z] ERROR [aft-plugin] request failed with code 504",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("doctor cuts log kinds at metadata fields and at 80 characters", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-kind-cut-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    const longMessage = "w".repeat(100);
    writeFileSync(
      plugin,
      [
        `[2026-10-19T10:00:00.000Z] WARN [aft-plugin] ${longMessage}`,
        "[2026-10-19T10:01:00.000Z] WARN [aft-plugin] export finished root=/data/share took 12ms",
      ].join("\n"),
    );
    expect(recentLogLines([plugin], {}, now)).toEqual([
      "2 WARN, 0 ERROR in the last 24 hours.",
      "  1 × WARN export finished",
      `  1 × WARN ${"w".repeat(80)}`,
      "[2026-10-19T10:01:00.000Z] WARN [aft-plugin] export finished root=<PROJECT> took 12ms",
      `[2026-10-19T10:00:00.000Z] WARN [aft-plugin] ${longMessage}`,
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("doctor formats large kind counts with thousands separators", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-kind-count-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    const bulk = Array.from(
      { length: 1025 },
      () => "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search",
    );
    writeFileSync(
      plugin,
      [...bulk, "[2026-10-19T11:00:00.000Z] ERROR [aft-plugin] boom 42"].join("\n"),
    );
    expect(recentLogLines([plugin], {}, now)).toEqual([
      "1025 WARN, 1 ERROR in the last 24 hours.",
      "  1,025 × WARN slow tool_call name=search",
      "  1 × ERROR boom N",
      "[2026-10-19T11:00:00.000Z] ERROR [aft-plugin] boom 42",
      "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search",
      "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search",
      "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search",
      "[2026-10-19T10:00:00.000Z] WARN [aft-plugin] slow tool_call name=search",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("doctor shows no kind lines when there are no warnings or errors", () => {
  const dir = mkdtempSync(join(tmpdir(), "aft-doctor-kind-empty-"));
  try {
    const plugin = join(dir, "aft-plugin.log");
    writeFileSync(
      plugin,
      [
        "[2026-10-19T10:00:00.000Z] INFO [aft-plugin] all quiet",
        "[2026-10-19T11:00:00.000Z] INFO [aft-plugin] still quiet",
      ].join("\n"),
    );
    expect(recentLogLines([plugin], {}, now)).toEqual(["0 WARN, 0 ERROR in the last 24 hours."]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
