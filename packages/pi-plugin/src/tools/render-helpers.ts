/**
 * Shared Pi TUI rendering helpers for AFT-backed tools.
 */

import { shortenHomePath as shortenPath } from "@cortexkit/aft-bridge";

export { shortenPath };

import type { AgentToolResult, Theme } from "@earendil-works/pi-coding-agent";
import * as piHost from "@earendil-works/pi-coding-agent";
import { Spacer } from "@earendil-works/pi-tui/dist/components/spacer.js";
import { Text } from "@earendil-works/pi-tui/dist/components/text.js";
import { type Component, Container } from "@earendil-works/pi-tui/dist/tui.js";

export interface RenderContextLike<TArgs = unknown> {
  args?: TArgs;
  lastComponent: Component | undefined;
  isError: boolean;
}

/** The result-view flags Pi supplies to a custom tool renderer. */
export interface RenderResultOptionsLike {
  expanded?: boolean;
  isPartial?: boolean;
}

const NATIVE_COLLAPSED_RESULT_MAX_LINES = 5;

/**
 * Remove carriage returns from strings that are about to be rendered in Pi's
 * terminal. A CRLF line ending is two characters in a string, but the terminal
 * interprets the carriage return as "move to column zero"; if it survives in a
 * rendered line, later text can overprint it while the TUI still reserves the row.
 */
export function normalizeTerminalText(text: string): string {
  return text.replace(/\r/g, "");
}

class TerminalSafeComponent implements Component {
  constructor(private readonly component: Component) {}

  render(width: number): string[] {
    return this.component.render(width).map(normalizeTerminalText);
  }

  invalidate(): void {
    this.component.invalidate?.();
  }

  handleInput(data: string): void {
    this.component.handleInput?.(data);
  }
}

export function reuseText(last: Component | undefined): Text {
  return last instanceof Text ? last : new Text("", 0, 0);
}

export function reuseContainer(last: Component | undefined): Container {
  return last instanceof Container ? last : new Container();
}

export function renderToolCall(
  toolName: string,
  summary: string | undefined,
  theme: Theme,
  context: RenderContextLike,
): Text {
  const text = reuseText(context.lastComponent);
  const suffix = summary ? ` ${summary}` : "";
  text.setText(`${theme.fg("toolTitle", theme.bold(toolName))}${suffix}`);
  return text;
}

export function accentPath(theme: Theme, path: string | undefined): string {
  if (!path) return theme.fg("toolOutput", "...");
  return theme.fg("accent", shortenPath(path));
}

export function collectTextContent(result: AgentToolResult<unknown>): string {
  return result.content
    .filter((part) => part.type === "text")
    .map((part) => (part as { text?: string }).text ?? "")
    .join("\n")
    .trim();
}

export function extractStructuredPayload(result: AgentToolResult<unknown>): unknown {
  if (result.details !== undefined) return result.details;
  const text = collectTextContent(result);
  if (!text) return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

export function renderErrorResult(
  result: AgentToolResult<unknown>,
  fallback: string,
  theme: Theme,
  context: RenderContextLike,
): Text {
  const text = reuseText(context.lastComponent);
  const message = collectTextContent(result) || fallback;
  text.setText(`\n${theme.fg("error", message)}`);
  return text;
}

export function renderCollapsedSummary(summary: string, context: RenderContextLike): Text {
  const text = reuseText(context.lastComponent);
  text.setText(`\n${summary.replace(/[\r\n]+/g, " ").trim()}`);
  return text;
}

/** Prove that a numbered diff will collapse without laying it out. */
export function numberedDiffsExceedCollapseLimit(
  diffs: readonly { diff?: string }[],
  leadingRows: number,
): boolean {
  let rows = leadingRows;
  for (const { diff } of diffs) {
    // Text can omit a wholly blank body. Otherwise diff styling preserves LF
    // separators and wrapping can only add rows. CR does not survive styling.
    if (!diff || !/\S/.test(diff)) continue;
    if (++rows > NATIVE_COLLAPSED_RESULT_MAX_LINES) return true;
    for (let lf = diff.indexOf("\n"); lf !== -1; lf = diff.indexOf("\n", lf + 1)) {
      if (++rows > NATIVE_COLLAPSED_RESULT_MAX_LINES) return true;
    }
  }
  return false;
}

/**
 * Keep custom result views aligned with Pi's native collapse behavior: short
 * results remain readable, while larger bodies become one useful summary line.
 * Pi currently passes a required boolean, but treating an omitted flag as
 * collapsed keeps older hosts and direct renderer calls safe by default.
 */
export function collapsibleResult({
  summary,
  full,
  expanded,
  context,
}: {
  summary: string;
  full: Component;
  expanded?: boolean;
  context: RenderContextLike;
}): Component {
  const renderedAtCollapseWidth = full.render(200);
  const terminalSafeFull = renderedAtCollapseWidth.some((line) => line.includes("\r"))
    ? new TerminalSafeComponent(full)
    : full;

  if (expanded === true || renderedAtCollapseWidth.length <= NATIVE_COLLAPSED_RESULT_MAX_LINES) {
    return terminalSafeFull;
  }

  return renderCollapsedSummary(summary, context);
}

export function renderSections(sections: string[], context: RenderContextLike): Container {
  const container = reuseContainer(context.lastComponent);
  container.clear();
  const visibleSections = sections.filter((section) => section.trim().length > 0);
  if (visibleSections.length === 0) return container;

  container.addChild(new Spacer(1));
  visibleSections.forEach((section, index) => {
    if (index > 0) container.addChild(new Spacer(1));
    container.addChild(new Text(section, 0, 0));
  });
  return container;
}

export function asRecord(value: unknown): Record<string, unknown> | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  return value as Record<string, unknown>;
}

export function asRecordOrEmpty(value: unknown): Record<string, unknown> {
  return asRecord(value) ?? {};
}

export function asRecords(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value)
    ? (value.map(asRecord).filter(Boolean) as Record<string, unknown>[])
    : [];
}

export function asString(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

export function asNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

export function joinNonEmpty(parts: Array<string | undefined>, separator = " · "): string {
  return parts.filter((part): part is string => Boolean(part && part.length > 0)).join(separator);
}

export function formatValue(value: unknown): string {
  if (Array.isArray(value)) return value.map(formatValue).join(", ");
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  if (value === null || value === undefined) return "—";
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

export function groupByFile<T>(
  items: T[],
  getFile: (item: T) => string | undefined,
): Map<string, T[]> {
  const groups = new Map<string, T[]>();
  items.forEach((item) => {
    const file = getFile(item) ?? "(unknown file)";
    const current = groups.get(file) ?? [];
    current.push(item);
    groups.set(file, current);
  });
  return groups;
}

export function severityBadge(theme: Theme, severity: string): string {
  const label = severity === "information" ? "info" : severity;
  switch (severity) {
    case "error":
      return theme.fg("error", `[${label}]`);
    case "warning":
      return theme.fg("warning", `[${label}]`);
    case "information":
      return theme.fg("accent", `[${label}]`);
    case "hint":
      return theme.fg("muted", `[${label}]`);
    default:
      return theme.fg("muted", `[${label}]`);
  }
}

export function formatLineRange(startLine?: number, endLine?: number): string | undefined {
  if (startLine === undefined) return undefined;
  if (endLine === undefined || endLine === startLine) return `${startLine}`;
  return `${startLine}-${endLine}`;
}

export function formatTimestamp(value: unknown): string | undefined {
  if (typeof value === "string" && value.length > 0) return value;
  if (typeof value !== "number" || !Number.isFinite(value)) return undefined;
  const millis = value > 1_000_000_000_000 ? value : value * 1000;
  const date = new Date(millis);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toISOString().replace("T", " ").replace(".000Z", "Z");
}

export function formatUnifiedDiffForPi(unifiedDiff: string): string {
  if (!unifiedDiff.trim()) return "";

  const entries: Array<{ prefix: "+" | "-" | " "; line: number; text: string }> = [];
  const hunkHeader = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;
  let oldLine = 0;
  let newLine = 0;
  let oldEnd = 0;
  let newEnd = 0;

  for (const line of unifiedDiff.split("\n")) {
    const headerMatch = line.match(hunkHeader);
    if (headerMatch) {
      oldLine = Number(headerMatch[1]);
      newLine = Number(headerMatch[3]);
      oldEnd = oldLine + Number(headerMatch[2] ?? 1);
      newEnd = newLine + Number(headerMatch[4] ?? 1);
      continue;
    }

    // The hunk spans distinguish file headers from content that starts with -- or ++.
    if (oldLine >= oldEnd && newLine >= newEnd) continue;
    const prefix = line[0];
    switch (prefix) {
      case "+":
        entries.push({ prefix, line: newLine++, text: line.slice(1) });
        break;
      case "-":
        entries.push({ prefix, line: oldLine++, text: line.slice(1) });
        break;
      case " ":
        entries.push({ prefix, line: oldLine++, text: line.slice(1) });
        newLine++;
        break;
    }
  }

  if (entries.length === 0) return "";

  const width = String(entries.reduce((max, entry) => Math.max(max, entry.line), 1)).length;
  return normalizeTerminalText(
    entries
      .map((entry) => `${entry.prefix}${String(entry.line).padStart(width, " ")} ${entry.text}`)
      .join("\n"),
  );
}

export function renderNumberedDiff(diff: string, theme: Theme): string {
  // oh-my-pi's compatibility module no longer exports renderDiff. A namespace
  // import lets Pi use its native renderer without requiring that export on both hosts.
  if (typeof piHost.renderDiff === "function") {
    try {
      return normalizeTerminalText(piHost.renderDiff(diff));
    } catch {
      // Pi's theme proxy isn't initialized in non-interactive hosts and tests.
      return normalizeTerminalText(diff);
    }
  }

  return normalizeTerminalText(diff)
    .split("\n")
    .map((line) => {
      const tone = line.startsWith("+")
        ? "toolDiffAdded"
        : line.startsWith("-")
          ? "toolDiffRemoved"
          : "toolDiffContext";
      return theme.fg(tone, line);
    })
    .join("\n");
}

export function renderUnifiedDiff(unifiedDiff: string, theme: Theme): string {
  const piDiff = formatUnifiedDiffForPi(unifiedDiff);
  return piDiff ? renderNumberedDiff(piDiff, theme) : "";
}
