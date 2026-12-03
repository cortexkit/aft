import { stripVTControlCharacters } from "node:util";
import type { NativeRunner } from "../lib/feature-plan.js";

interface PauseReport {
  paused: boolean;
  lines: string[];
}

function pausedProjects(families: unknown): PauseReport | null {
  if (!Array.isArray(families)) return null;
  if (families.length === 0) return { paused: false, lines: ["No index writes are paused."] };

  const lines: string[] = [];
  for (const family of families) {
    if (
      !Array.isArray(family?.roots) ||
      !family.roots.length ||
      !Array.isArray(family.writes) ||
      !family.writes.length
    ) {
      return null;
    }
    const writes: string[] = [];
    for (const write of family.writes) {
      const description = describeWrite(write);
      if (!description) return null;
      writes.push(...description.map((line) => `  ${line}`));
    }
    for (const root of family.roots) {
      if (typeof root !== "string") return null;
      lines.push(stripVTControlCharacters(root).replace(/[\r\n]/g, " "), ...writes);
    }
  }
  return { paused: true, lines };
}

function describeWrite(write: unknown): string[] | null {
  if (
    !write ||
    typeof write !== "object" ||
    !("class" in write) ||
    !("since_ms" in write) ||
    !("retry" in write)
  )
    return null;
  const { class: writeClass, since_ms, retry } = write;
  const since = utcTime(since_ms);
  if (
    !(writeClass === "large" || writeClass === "small") ||
    !since ||
    !retry ||
    typeof retry !== "object" ||
    !("kind" in retry)
  ) {
    return null;
  }
  const heading = `${writeClass === "large" ? "Large" : "Small"} writes paused since ${since}.`;
  if (retry.kind === "backoff" && "after_ms" in retry) {
    const after = utcTime(retry.after_ms);
    return after ? [heading, `Eligible to retry from ${after}.`] : null;
  }
  if (
    retry.kind === "free_space_growth" &&
    "no_growth_after_ms" in retry &&
    "no_sample_after_ms" in retry &&
    "max_growth_bytes" in retry
  ) {
    const after = utcTime(retry.no_growth_after_ms);
    const noSample = utcTime(retry.no_sample_after_ms);
    const cap = retry.max_growth_bytes;
    if (after && noSample && typeof cap === "number" && Number.isFinite(cap) && cap > 0) {
      return [
        heading,
        `Retry when free space grows by 1% of the disk (up to ${cap / 2 ** 30} GiB), or from ${after}.`,
        `If free space can't be measured: eligible from ${noSample}.`,
      ];
    }
  }
  return null;
}

function utcTime(value: unknown): string | null {
  if (typeof value !== "number") return null;
  const date = new Date(value);
  return Number.isNaN(date.getTime())
    ? null
    : date
        .toISOString()
        .replace("T", " ")
        .replace(/\.\d{3}Z$/, " UTC");
}

function oneLine(text: string): string {
  return stripVTControlCharacters(text).replace(/\s+/g, " ").trim();
}

function unavailable(detail: string): PauseReport {
  return { paused: false, lines: [`Could not check index pauses: ${detail}`] };
}

export function indexPauseLines(run: NativeRunner): PauseReport {
  const result = run(["doctor-index-pauses"]);
  if (!result.ok) {
    return unavailable(
      result.missingBinary
        ? "no AFT binary is installed."
        : oneLine(result.stderr) || "the AFT binary did not return a pause report.",
    );
  }
  try {
    const reply = JSON.parse(result.stdout);
    switch (reply?.status) {
      case "not_configured":
        return unavailable("no CortexKit daemon connection is configured.");
      case "not_running":
        return {
          paused: false,
          lines: ["No running AFT module found. Pauses do not survive restart."],
        };
      case "unavailable":
        if (typeof reply.error === "string" && oneLine(reply.error))
          return unavailable(oneLine(reply.error));
        break;
      case "checked": {
        const report = pausedProjects(reply.families);
        if (report) return report;
        break;
      }
    }
  } catch {
    // Older native binaries may not know the pause command.
  }
  return unavailable("the AFT binary returned an invalid pause report.");
}
