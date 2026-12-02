import type { HarnessDiagnostic } from "../lib/diagnostics.js";
import type { NativeRunner } from "../lib/feature-plan.js";
import { formatBytes } from "../lib/fs-util.js";

interface Disk {
  roots: string[];
  space: { free_bytes: number; total_bytes: number; low: boolean } | null;
}

function isDisk(value: unknown): value is Disk {
  if (!value || typeof value !== "object" || !("roots" in value) || !("space" in value)) {
    return false;
  }
  const { roots, space } = value;
  return (
    Array.isArray(roots) &&
    roots.length > 0 &&
    roots.every((root) => typeof root === "string") &&
    (space === null ||
      (typeof space === "object" &&
        "free_bytes" in space &&
        typeof space.free_bytes === "number" &&
        "total_bytes" in space &&
        typeof space.total_bytes === "number" &&
        "low" in space &&
        typeof space.low === "boolean"))
  );
}

export function diskSpaceLines(
  harnesses: Pick<HarnessDiagnostic, "storageDir">[],
  run: NativeRunner,
): { text: string; low: boolean }[] {
  const roots = new Set(
    harnesses.flatMap(({ storageDir }) =>
      storageDir.cacheRoot ? [storageDir.path, storageDir.cacheRoot] : [storageDir.path],
    ),
  );
  if (roots.size > 0) {
    const result = run(["doctor-disk-space", ...roots]);
    if (result.ok) {
      try {
        const disks: unknown = JSON.parse(result.stdout);
        if (Array.isArray(disks) && disks.length > 0 && disks.every(isDisk)) {
          return disks.map(({ roots: diskRoots, space }) => ({
            text: `${
              space
                ? `${formatBytes(space.free_bytes)} free of ${formatBytes(space.total_bytes)}${space.low ? " (low)" : ""}`
                : "Free space unavailable"
            } — ${diskRoots.join(", ")}`,
            low: space?.low ?? false,
          }));
        }
      } catch {
        // An older native binary may not know this command.
      }
    }
  }
  return [{ text: "Could not check free disk space.", low: false }];
}
