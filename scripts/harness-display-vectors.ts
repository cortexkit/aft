import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join, sep } from "node:path";

export const FIXTURE_ROOT = "/harness-fixture";
export type App = "opencode" | "pi";
type Fields = Record<string, unknown>;
type Case = {
  tool: string;
  name: string;
  args: Fields;
  reply: Fields;
  hashline?: boolean;
};

const cases: Case[] = [];
function add(tool: string, name: string, args: Fields, data: Fields, hashline = false) {
  cases.push({ tool, name, args, reply: { id: "fixture", success: true, text: "Fixture reply", ...data }, hashline });
}

const bash = { status: "completed", output: "Grüße 🌱\n", exit_code: 0, duration_ms: 3 };
add("bash", "description", { command: "  printf   hello  ", description: "Print hello" }, {
  ...bash, task_id: "bash-fixture", truncated: false, _bash_changed_files: { files: ["note.txt"], text: "note.txt" },
});
add("bash", "command-title", { command: `printf   Grüße\t${"abcdef🌱".repeat(15)}` }, bash);
add("bash", "failed-command", { command: "exit 7" }, { ...bash, status: "failed", exit_code: 7 });
add("bash", "truncated-output", { command: "printf hello" }, { ...bash, output: "… remaining [REDACTED]", truncated: true, output_path: "/harness-fixture/output.log" });
add("bash", "background", { command: "sleep 3", background: true }, { status: "running", task_id: "bash-fixture", output: "Started." });
add("bash_status", "background-status", { task_id: "bash-fixture" }, { task_id: "bash-fixture", status: "running", mode: "pipes", duration_ms: 3000, output_preview: "" });

add("read", "text", { path: "note.txt" }, { text: "1: Grüße 🌱", raw_text: "Grüße 🌱", hashline_raw_text: "1#OD:Grüße 🌱" });
for (const [kind, mime] of [["image", "image/png"], ["pdf", "application/pdf"]]) {
  add("read", kind, { path: kind === "image" ? "paint.png" : "note.pdf" }, { attachments: [{ kind, mime, data: "AQID", bytes: 3, width: 1, height: 1 }] });
}

const mutation = (before: string, after: string, created = false) => ({
  created, diff: { before, after, additions: 1, deletions: created ? 0 : 1 }, formatted: false,
});
const before = "erste\r\nältere 🌱\r\nEnde ohne Newline";
const after = "erste\r\nneuere 🪴\r\nEnde ohne Newline";
const edit = { path: "note.txt", oldString: "ältere", newString: "neuere" };
add("edit", "crlf-emoji", edit, { ...mutation(before, after), replacements: 1, edits_applied: 1 });
add("edit", "repeated-lines", edit, mutation("a\nb\na\na\nb\n", "b\na\nb\na\n"));
add("edit", "failed", edit, { success: false, code: "no_match", message: "No match" });
add("edit", "preview-diff", edit, {
  diff: { additions: 1, deletions: 1, truncated: true },
  preview_diff: "Index: note.txt\n--- note.txt\n+++ note.txt\n@@ -1 +1 @@\n-old\n+new\n",
});
add("edit", "diff-preview-omitted", edit, {
  diff: { additions: 16000, deletions: 16000, truncated: true },
  diff_preview_omitted: true,
});
const contextLines = Array.from({ length: 28 }, (_, i) => `Line ${i + 1} 🌱\n`);
const changedContext = contextLines.map((line, i) => i === 6 || i === 20 ? `Changed ${i + 1}\n` : line);
add("edit", "distant-hunks", edit, mutation(contextLines.join(""), changedContext.join("")));
add("write", "created-empty", { path: "empty.txt", content: "" }, {
  created: true, diff: { before: "", after: "", additions: 0, deletions: 0 },
});
add("write", "created", { path: "fresh.txt", content: "🌱" }, mutation("", "🌱", true));
add("write", "overwritten", { path: "note.txt", content: after }, mutation(before, after));

const firstPatch = "--- old.txt\n+++ new.txt\n@@ -1,2 +1,2 @@\n shared\n-older\n+newer\n";
const deletePatch = "--- gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n";
const files = [
  { relativePath: "new.txt", sourcePath: "old.txt", type: "update", patch: firstPatch, additions: 1, deletions: 1 },
  { filePath: "/harness-fixture/gone.txt", relativePath: "gone.txt", type: "delete", patch: deletePatch, additions: 0, deletions: 1 },
  { file: "/harness-fixture/added.txt", relativePath: "added.txt", type: "add", patch: "@@ -0,0 +1 @@\n+new\n", additions: 1, deletions: 0 },
];
add("apply_patch", "rename-delete-add", { patchText: "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-older\n+newer\n*** Delete File: gone.txt\n*** Add File: added.txt\n+new\n*** End Patch" }, {
  title: "Patch applied", metadata: { diff: `${firstPatch}\n${deletePatch}`, files },
});
const hashline = { patch: "*** Begin Patch\n[old.txt#ABCD]\nPUT 1:\n+hello\n*** End Patch" };
add("edit", "hashline", hashline, { filePath: "old.txt", complete: true, metadata: { diff: firstPatch, files: [files[0]] } }, true);
add("edit", "partly-applied", hashline, {
  filePath: "old.txt", complete: false, partial: true, stop_reason: "stale",
  output: "One edit applied.\nOne file was stale.",
  metadata: { diff: firstPatch, files: [files[0], files[2], { ...files[1], mutation_state: "not_applied" }] },
  classifications: [{ path: "gone.txt", mutation_state: "not_applied" }],
}, true);

for (const found of [true, false]) {
  add("grep", found ? "matches" : "none", { pattern: "Grüße" }, { matches: found ? [{ file: "note.txt", line: 1, content: "Grüße" }] : [], total_matches: Number(found), rendered_matches: Number(found), complete: true, truncated: false });
  add("glob", found ? "matches" : "none", { pattern: "*.txt" }, { files: found ? ["note.txt"] : [], total: Number(found), complete: true, truncated: false });
}

const zoom = { content_files: [], complete: true, symbols: [{ name: "hello", success: true, content: "fn hello() {}" }] };
add("zoom", "one-windows-target", { batch: [{ target: "src\\mod.rs", symbols: ["hello", "world"] }], contextLines: 5, callgraph: true }, zoom);
add("zoom", "several", { batch: [{ target: "src.rs", symbols: "hello" }, { target: "other.rs", symbols: "world" }] }, zoom);
add("search", "semantic", { query: "say hello" }, { results: [{ file: "note.txt", start_line: 1 }], semantic_status: "ready" });
add("outline", "file", { target: "note.rs" }, { content_files: [], outline: [{ name: "hello" }] });
add("inspect", "diagnostic", {}, { diagnostics: [{ severity: "warn", message: "Fixture warning" }] });

export function withRoot<T>(value: T, from: string, to: string): T {
  return JSON.parse(JSON.stringify(value), (_key, item) => typeof item === "string" ? item.replaceAll(`${from}${sep}`, `${to}/`).replaceAll(from, to) : item) as T;
}

export async function vectors(app: App, execute: (fixture: Case) => Promise<unknown>) {
  const output = [];
  for (const fixture of cases) {
    const expected = await execute(fixture);
    const path = join(import.meta.dir, "../test-vectors/harness-display-v1", app, fixture.tool, `${fixture.name}.json`);
    const bytes = `${JSON.stringify({ ...fixture, root: FIXTURE_ROOT, expected }, null, 2)}\n`;
    if (process.env.AFT_WRITE_HARNESS_DISPLAY_VECTORS === "1") {
      await mkdir(dirname(path), { recursive: true });
      await writeFile(path, bytes);
    }
    output.push({ path, bytes, actual: await readFile(path, "utf8") });
  }
  return output;
}
