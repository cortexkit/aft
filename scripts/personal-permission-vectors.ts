import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { delimiter, dirname, join, relative, resolve } from "node:path";
import { BinaryBridge, inlineUserConfigTier } from "../packages/aft-bridge/dist/index.js";
import { isolatedAftEnvironment } from "../packages/aft-bridge/src/test-child-environment.js";
import { FIXTURE_ROOT, withRoot, type App } from "./harness-display-vectors";

export const OUTSIDE = "/harness-outside";
export type Args = Record<string, unknown>;
type OutsideProject = "ask" | "allow" | "refuse";
export type Sample = {
  name: string;
  tool: string;
  args: Args;
  app?: App;
  outsideProject?: OutsideProject;
  reject?: number;
  hashline?: boolean;
  terminalRules?: "exact" | "broad";
  unreadableRules?: "broad" | "restricted";
  setup?: "undo" | "checkpoint" | "purge" | "hashline";
};

const cases: Sample[] = [
  { name: "read", tool: "read", args: { path: "hello.ts" } },
  { name: "windows-path", tool: "read", args: { path: "src\\hello.ts" } },
  { name: "write", tool: "write", args: { path: "hello.ts", content: "export const greeting = 'new';\n" } },
  { name: "edit", tool: "edit", args: { path: "hello.ts", edits: [{ oldString: "hello", newString: "world" }] } },
  { name: "hashline", tool: "edit", args: {}, hashline: true, setup: "hashline" },
  { name: "patch", tool: "apply_patch", app: "opencode", args: { patchText: "*** Begin Patch\n*** Update File: hello.ts\n@@\n-export const greeting = 'hello';\n+export const greeting = 'world';\n*** Add File: new.txt\n+fresh\n*** End Patch" } },
  { name: "delete-two", tool: "aft_delete", args: { files: ["hello.ts", "other.txt"] } },
  { name: "move", tool: "aft_move", args: { path: "hello.ts", destination: "renamed.ts" } },
  { name: "grep", tool: "grep", args: { pattern: "hello", path: ".", include: "*.ts" } },
  { name: "glob", tool: "glob", app: "opencode", args: { pattern: "*.ts", path: "." } },
  { name: "search", tool: "aft_search", args: { pattern: "hello" } },
  { name: "outline", tool: "aft_outline", args: { target: "hello.ts" } },
  { name: "zoom", tool: "aft_zoom", args: { batch: [{ target: "hello.ts", symbols: "greeting" }] } },
  { name: "callgraph", tool: "aft_callgraph", args: { op: "callers", path: "hello.ts", symbol: "greeting" } },
  { name: "inspect", tool: "aft_inspect", args: { scope: "hello.ts", sections: "todos" } },
  { name: "conflicts", tool: "aft_conflicts", args: {} },
  { name: "ast-search", tool: "ast_grep_search", args: { pattern: "const $NAME = $VALUE;", lang: "typescript", paths: ["hello.ts"] } },
  ...[false, true].map((dryRun) => ({ name: dryRun ? "ast-dry-run" : "ast-replace", tool: "ast_grep_replace", args: { pattern: "const $NAME = $VALUE;", rewrite: "const $NAME = 'world';", lang: "typescript", paths: ["hello.ts"], dryRun } })),
  { name: "undo-last", tool: "aft_safety", args: { op: "undo" }, setup: "undo" },
  { name: "undo-one", tool: "aft_safety", args: { op: "undo", path: "hello.ts" }, setup: "undo" },
  { name: "restore", tool: "aft_safety", args: { op: "restore", name: "before" }, setup: "checkpoint" },
  { name: "purge", tool: "aft_safety", args: { op: "purge", path: "src" }, setup: "purge" },
  { name: "safety-history", tool: "aft_safety", args: { op: "history", path: "hello.ts" } },
  { name: "safety-list", tool: "aft_safety", args: { op: "list" } },
  { name: "safety-checkpoint", tool: "aft_safety", args: { op: "checkpoint", name: "before", files: ["hello.ts", "other.txt"] } },
  { name: "bash-several-parts", tool: "bash", args: { command: "printf hello; printf world" } },
  ...(["broad", "restricted"] as const).map((unreadableRules) => ({
    name: `bash-unreadable-${unreadableRules}`, tool: "bash", app: "opencode" as const,
    args: { command: "sed -n 'e :' hello.ts" }, unreadableRules,
  })),
  { name: "powershell", tool: "powershell", app: "pi", args: { command: "Write-Output 'hello'" }, reject: 1 },
  ...["bash_status", "bash_watch", "bash_write", "bash_kill"].map((tool) => ({
    name: tool, tool, args: { taskId: "no-task", task_id: "no-task", ...(tool === "bash_write" ? { input: "test" } : {}) },
  })),
  { name: "terminal-exact", tool: "bash_write", app: "opencode", args: { taskId: "terminal", input: "echo hello" }, terminalRules: "exact" },
  { name: "terminal-broad", tool: "bash_write", app: "opencode", args: { taskId: "terminal", input: "echo hello" }, terminalRules: "broad" },
  { name: "terminal-control-only", tool: "bash_write", app: "opencode", args: { taskId: "terminal", input: [{ key: "ctrl-c" }] }, terminalRules: "broad" },
  ...(["ask", "allow", "refuse"] as const).map((outsideProject) => ({
    name: `outside-${outsideProject}`, tool: "read", args: { path: `${OUTSIDE}/note.txt` }, outsideProject,
  })),
  { name: "outside-no-first", tool: "read", args: { path: `${OUTSIDE}/note.txt` }, outsideProject: "ask", reject: 1 },
  { name: "outside-no-second", tool: "read", app: "opencode", args: { path: `${OUTSIDE}/note.txt` }, outsideProject: "ask", reject: 2 },
  { name: "outside-search", tool: "aft_search", args: { pattern: "hello", path: OUTSIDE }, outsideProject: "ask" },
  { name: "outside-grep", tool: "grep", args: { pattern: "hello", path: OUTSIDE }, outsideProject: "ask" },
  { name: "outside-glob", tool: "glob", app: "opencode", args: { pattern: "*.txt", path: OUTSIDE }, outsideProject: "ask" },
  { name: "closed", tool: "read", args: { path: `${OUTSIDE}/closed/note.txt` }, outsideProject: "ask" },
  { name: "github-publish-no", tool: "write", args: { path: "issue://1", content: "Proposed comment" }, reject: 1 },
  { name: "github-edit-no", tool: "edit", args: { path: "issue://1/comments/1", edits: [{ oldString: "Previous", newString: "Proposed" }] }, reject: 1 },
];

export type VectorRig = { root: string; outside: string; sandbox: string; closed: string };
export type Recorded = { questions: unknown[]; refused?: string };

export const SAMPLE_SESSION = "personal-vector-session";

export async function permissionBridge(app: App, sample: Sample, rig: VectorRig) {
  const { root, sandbox, closed } = rig;
  const binary = process.env.AFT_PERSONAL_VECTOR_BINARY ?? resolve(
    import.meta.dir, "../target/debug", process.platform === "win32" ? "aft.exe" : "aft",
  );
  const settings = {
    disabled_tools: [],
    file_access: { outside_project: sample.outsideProject ?? "ask" },
    bash: { background: true, host_fallback: false },
    github: { read: true, write: true, shim: false },
    sandbox: { read_deny: [closed] },
    edit_mode: sample.hashline ? "hashline" : "default",
  };
  const childEnv = isolatedAftEnvironment(join(sandbox, "env"), process.env);
  if (sample.name.startsWith("github-") || sample.tool === "powershell") {
    const bin = join(sandbox, "bin");
    await mkdir(bin);
    childEnv.PATH = `${bin}${delimiter}${process.env.PATH ?? ""}`;
    if (sample.tool === "powershell") {
      await writeFile(join(bin, "pwsh"), "#!/bin/sh\nexit 91\n", { mode: 0o755 });
    }
  }
  if (sample.name.startsWith("github-")) {
    delete childEnv.GH_TOKEN;
    delete childEnv.GH_ENTERPRISE_TOKEN;
    execFileSync("git", ["-C", root, "remote", "add", "origin", "https://github.com/owner/repo.git"]);
    const view = JSON.stringify({
      number: 1, title: "Fixture issue", state: "OPEN", body: "Fixture body",
      url: "https://github.com/owner/repo/issues/1",
      comments: [{ author: { login: "fixture" }, body: "Previous comment", url: "https://github.com/owner/repo/issues/1#issuecomment-42" }],
    });
    // The preview may fetch the existing body. A denied sample must never send
    // a request to GitHub, even if an adapter accidentally runs the mutation.
    const gh = join(sandbox, "bin", "gh");
    await writeFile(gh, `#!/bin/sh\nif [ "$1 $2" = "issue view" ]; then\n  printf '%s\\n' '${view}'\n  exit 0\nfi\nexit 91\n`, { mode: 0o755 });
  }
  const bridge = new BinaryBridge(binary, root, { childEnv }, {
    harness: app,
    project_root: root,
    storage_dir: join(sandbox, "history"),
    bash_permissions: app === "opencode",
    edit_slot_survives: sample.hashline === true,
    config: inlineUserConfigTier(settings),
  });
  const args = { ...sample.args };
  async function setup(tool: string, input: Args) {
    const reply = await bridge.toolCall(SAMPLE_SESSION, tool, input);
    if (!reply.success) throw new Error(`Setting up ${sample.name}: ${reply.message ?? reply.text}`);
    return reply;
  }
  try {
    if (sample.setup === "undo" || sample.setup === "purge") {
      await setup("write", { path: sample.setup === "purge" ? "src/hello.ts" : "hello.ts", content: "export const greeting = 'previous';\n" });
    }
    if (sample.setup === "checkpoint") {
      await setup("safety", { op: "checkpoint", name: "before", files: ["hello.ts", "other.txt"] });
    }
    if (sample.setup === "hashline") {
      const read = await setup("read", { path: "hello.ts", raw_text: "hashline", with_hashline_tag: true });
      const tag = read.hashline_tag;
      if (typeof tag !== "string") throw new Error("AFT did not return a hashline tag");
      args.patch = `*** Begin Patch\n[hello.ts#${tag}]\nPUT 1:\n+export const greeting = 'world';\n*** End Patch`;
    }
  } catch (error) {
    await bridge.shutdown();
    throw error;
  }
  return { bridge, args, settings };
}

export async function permissionVectors(
  app: App,
  execute: (sample: Sample, rig: VectorRig) => Promise<Recorded>,
) {
  const scratch = resolve(import.meta.dir, "../target/scratch");
  const vectors = process.env.AFT_PERSONAL_PERMISSION_VECTORS_DIR ??
    resolve(import.meta.dir, "../test-vectors/aft-personal-permissions-v1");
  await mkdir(scratch, { recursive: true });
  const results = [];
  const failures: Error[] = [];
  for (const sample of cases) {
    if (sample.app && sample.app !== app) continue;
    const sandbox = await realpath(await mkdtemp(join(scratch, "personal-vectors-")));
    try {
      const root = join(sandbox, "project");
      const outside = join(sandbox, "outside");
      const closed = join(outside, "closed");
      await mkdir(join(root, "src"), { recursive: true });
      await mkdir(closed, { recursive: true });
      for (const dir of [root, outside]) {
        execFileSync("git", ["init", "--quiet", "--template=", dir]);
      }
      const source = "export const greeting = 'hello';\n";
      await writeFile(join(root, "hello.ts"), source);
      await writeFile(join(root, "src", "hello.ts"), source);
      await writeFile(join(root, "other.txt"), "other\n");
      await writeFile(join(outside, "note.txt"), "hello outside\n");
      await writeFile(join(closed, "note.txt"), "closed fixture\n");
      const actual = await execute(withRoot(sample, OUTSIDE, outside), { root, outside, sandbox, closed });
      const result = withRoot(withRoot(actual, root, FIXTURE_ROOT), outside, OUTSIDE);
      const path = resolve(vectors, app, `${sample.name}.json`);
      const bytes = `${JSON.stringify({ ...sample, settings: { outside_project: sample.outsideProject ?? "ask", edit_mode: sample.hashline ? "hashline" : "default" }, root: FIXTURE_ROOT, ...result }, null, 2)}\n`;
      if (process.env.AFT_WRITE_PERSONAL_PERMISSION_VECTORS === "1") {
        await mkdir(dirname(path), { recursive: true });
        await writeFile(path, bytes);
      }
      results.push({ path: relative(process.cwd(), path), bytes, actual: await readFile(path, "utf8") });
    } catch (error) {
      failures.push(new Error(`${app}/${sample.name}: ${String(error)}`, { cause: error }));
    } finally {
      await rm(sandbox, { force: true, recursive: true });
    }
  }
  if (failures.length > 0) {
    throw new AggregateError(failures, failures.map((failure) => failure.message).join("\n"));
  }
  return results;
}
