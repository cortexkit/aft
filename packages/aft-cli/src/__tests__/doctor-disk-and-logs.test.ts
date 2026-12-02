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
        "2026-10-19T10:40:00.000Z [aft] WARN engine warning",
        "2026-10-19T11:30:00.000Z [aft-lsp] WARN read /home/alice/cache",
        "2026-10-19T11:59:00.000Z [aft] ERROR Authorization: Bearer sk-longsecret123",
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
      "2026-10-19T11:59:00.000Z [aft] ERROR Authorization: Bearer <REDACTED_SECRET>",
      "2026-10-19T11:30:00.000Z [aft-lsp] WARN read ~/cache",
      "[2026-10-19T11:00:00.000Z] ERROR [aft-plugin] request failed in <PROJECT>/src",
      "2026-10-19T10:40:00.000Z [aft] WARN engine warning",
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
      recent,
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
