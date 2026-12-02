// Every spawned host receives HOME and XDG directories under this suite's temp root.
// Otherwise the V2 client can discover the operator's OpenCode service and modify its
// database or logs. Normal runs hash those operator files before and after the matrix and
// compare metadata around each invocation. AFT_LOAD_MATRIX_ALLOW_LIVE_OPERATOR=1 is only for
// local runs beside an active operator process; it permits database content and mtime
// changes from that process while still requiring stable database size and unchanged logs.
// The CLI's V1 version probe (setup/host-generation.ts) reads the same variable the other
// way round: it is tolerant of concurrent operator writes unless the variable is exactly "0",
// because in production an OpenCode host is usually running beside the probe.

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { createReadStream, existsSync, readFileSync, realpathSync } from "node:fs";
import { cp, mkdir, mkdtemp, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { homedir, constants as osConstants } from "node:os";
import { dirname, join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { CANONICAL_TOOLS } from "@cortexkit/aft-bridge";
import { OpenCode, type PluginInfo } from "@opencode/client";
import {
  discover as discoverService,
  headers as serviceHeaders,
  stop as stopService,
} from "@opencode/client/service";
import ts from "typescript";
import {
  prepareSubcLane,
  type SubcRig,
  startSubcRig,
} from "../../../aft-bridge/src/__tests__/e2e/subc-rig.js";
import {
  ensurePinnedPluginConfig,
  openCodePluginKey,
} from "../../../aft-cli/src/setup/opencode-config.js";

const pluginRoot = join(dirname(fileURLToPath(import.meta.url)), "../..");
const repoRoot = join(pluginRoot, "../..");
const packageName = "@cortexkit/aft-opencode";
const v2Version = "2.1.0";
const v2CoreVersion = v2Version;
const allowLiveOperatorWrites = process.env.AFT_LOAD_MATRIX_ALLOW_LIVE_OPERATOR === "1";
const suiteTempParent = join(pluginRoot, "tmp");
const operatorDb = join(homedir(), ".local", "share", "opencode", "opencode.db");
const operatorLogDir = join(homedir(), ".local", "share", "opencode", "log");

function assertNodeVersion(): void {
  const result = spawnSync("node", ["--version"], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    shell: process.platform === "win32",
  });
  if (result.error || result.status !== 0) {
    throw new Error(
      `OpenCode V2 load matrix requires Node >= 24, but failed to execute 'node --version': ${result.error?.message ?? result.stderr}`,
    );
  }
  const version = result.stdout.trim();
  const major = Number.parseInt(version.replace(/^v/, "").split(".")[0], 10);
  if (Number.isNaN(major) || major < 24) {
    throw new Error(
      `OpenCode V2 load matrix requires Node >= 24 for '@opencode/core' await using support (found ${version}).`,
    );
  }
}
assertNodeVersion();

type CommandResult = {
  status: number | null;
  stdout: string;
  stderr: string;
};

type HostInstalls = {
  v1: string;
  v2: string;
  v1Output: string;
  v2Output: string;
};

type PathSnapshot = {
  path: string;
  exists: boolean;
  size?: number;
  mtimeMs?: number;
  sha256?: string;
};

type HostIsolation = {
  root: string;
  project: string;
  env: NodeJS.ProcessEnv;
};

let tempRoot = "";
let packedRoot = "";
let tarball = "";
let bridgeTarball = "";
let modernV1 = "";
let hostInstalls: Promise<HostInstalls> | undefined;
let operatorBefore: { db: PathSnapshot; logs: PathSnapshot };
const hostCanaries: Array<{ label: string; before: unknown; after: unknown }> = [];
let subcRig: SubcRig | undefined;

function run(
  command: string,
  args: string[],
  cwd: string,
  options: { env?: NodeJS.ProcessEnv; allowFailure?: boolean; timeoutMs?: number } = {},
): CommandResult {
  const result = spawnSync(command, args, {
    cwd,
    encoding: "utf8",
    env: options.env ?? process.env,
    stdio: ["ignore", "pipe", "pipe"],
    maxBuffer: 50 * 1024 * 1024,
    shell: process.platform === "win32",
    timeout: options.timeoutMs,
  });
  if (result.status !== 0 && !options.allowFailure) {
    throw new Error(
      `${command} ${args.join(" ")} failed (${result.status ?? result.error?.message ?? "unknown"})\n${result.stdout}\n${result.stderr}`,
    );
  }
  return { status: result.status, stdout: result.stdout, stderr: result.stderr };
}

function packedFilename(stdout: string): string {
  const parsed = JSON.parse(stdout.trim()) as Array<{ filename?: string }>;
  const filename = parsed[0]?.filename;
  if (!filename) throw new Error(`npm pack did not report a filename: ${stdout}`);
  return filename;
}

function defaultObjectKeys(source: string, fileName: string): string[] {
  const sourceFile = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true);
  let object: ts.ObjectLiteralExpression | undefined;
  for (const statement of sourceFile.statements) {
    if (ts.isExportAssignment(statement) && ts.isObjectLiteralExpression(statement.expression)) {
      object = statement.expression;
      break;
    }
  }
  if (!object) throw new Error(`${fileName} has no default object literal`);
  return object.properties
    .map((property) => property.name)
    .filter((name): name is ts.PropertyName => name !== undefined)
    .map((name) => name.getText(sourceFile).replaceAll(/["']/g, ""))
    .sort();
}

function moduleExportNames(source: string, fileName: string): string[] {
  const sourceFile = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true);
  const names: string[] = [];
  for (const statement of sourceFile.statements) {
    if (ts.isExportAssignment(statement)) names.push("default");
    if (!ts.isExportDeclaration(statement)) continue;
    if (!statement.exportClause || !ts.isNamedExports(statement.exportClause)) {
      names.push("*");
      continue;
    }
    for (const element of statement.exportClause.elements) names.push(element.name.text);
  }
  return names.sort();
}

async function hashFile(hash: ReturnType<typeof createHash>, path: string): Promise<void> {
  for await (const chunk of createReadStream(path)) hash.update(chunk);
}

async function snapshotPath(path: string, includeBytes = true): Promise<PathSnapshot> {
  try {
    const info = await stat(path);
    let sha256: string | undefined;
    if (includeBytes) {
      const hash = createHash("sha256");
      if (info.isDirectory()) {
        const files = (await fixtureFiles(path)).sort();
        for (const file of files) {
          hash.update(relative(path, file));
          hash.update("\0");
          await hashFile(hash, file);
          hash.update("\0");
        }
      } else {
        await hashFile(hash, path);
      }
      sha256 = hash.digest("hex");
    }
    return {
      path,
      exists: true,
      size: info.size,
      mtimeMs: info.mtimeMs,
      ...(sha256 ? { sha256 } : {}),
    };
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return { path, exists: false };
    throw error;
  }
}

async function snapshotOperatorState(
  includeBytes = true,
): Promise<{ db: PathSnapshot; logs: PathSnapshot }> {
  return {
    db: await snapshotPath(operatorDb, includeBytes),
    logs: await snapshotPath(operatorLogDir, includeBytes),
  };
}

async function withOperatorCanary<T>(label: string, operation: () => T | Promise<T>): Promise<T> {
  const before = await snapshotOperatorState(false);
  const result = await operation();
  const after = await snapshotOperatorState(false);
  hostCanaries.push({ label, before, after });
  if (allowLiveOperatorWrites) {
    expect(after.db.size).toBe(before.db.size);
    expect(after.logs).toEqual(before.logs);
  } else {
    expect(after).toEqual(before);
  }
  return result;
}

async function installHost(
  name: string,
  pluginPackage: "@opencode-ai/plugin" | "@opencode/plugin",
  pluginVersion: string,
  dependencies: Record<string, string>,
): Promise<{ root: string; output: string }> {
  const root = join(tempRoot, name);
  await mkdir(root, { recursive: true });
  await writeFile(
    join(root, "package.json"),
    `${JSON.stringify(
      {
        private: true,
        type: "module",
        dependencies: {
          [packageName]: `file:${tarball}`,
          [pluginPackage]: pluginVersion,
          ...dependencies,
          // npm resolves the plugin's bridge dependency from the registry unless the host
          // also installs the bridge packed from this checkout.
          "@cortexkit/aft-bridge": `file:${bridgeTarball}`,
        },
      },
      null,
      2,
    )}\n`,
  );
  const result = run("npm", ["install", "--no-audit", "--no-fund"], root);
  const watcherDir = join(root, "node_modules", "@parcel", "watcher");
  if (existsSync(watcherDir) && !existsSync(join(watcherDir, "wrapper"))) {
    try {
      await writeFile(
        join(watcherDir, "wrapper.js"),
        await readFile(join(watcherDir, "wrapper.js")),
      );
      const wrapperTarget = join(watcherDir, "wrapper");
      if (!existsSync(wrapperTarget)) {
        await writeFile(
          wrapperTarget,
          'export * from "./wrapper.js";\nexport { default } from "./wrapper.js";\n',
        );
      }
    } catch {}
  }
  return { root, output: `${result.stdout}\n${result.stderr}` };
}

async function ensureHostInstalls(): Promise<HostInstalls> {
  hostInstalls ??= (async () => {
    const v1 = await installHost("host-v1", "@opencode-ai/plugin", modernV1, {
      "opencode-ai": modernV1,
    });
    const v2 = await installHost("host-v2", "@opencode/plugin", v2Version, {
      "@opencode/cli": v2Version,
      "@opencode/core": v2CoreVersion,
    });
    const peerWarning = /ERESOLVE|overrid(?:e|ing).*peer|peer dependency|peer dep missing/i;
    expect(v1.output).not.toMatch(peerWarning);
    expect(v2.output).not.toMatch(peerWarning);
    return { v1: v1.root, v2: v2.root, v1Output: v1.output, v2Output: v2.output };
  })();
  return hostInstalls;
}

async function fixtureFiles(root: string): Promise<string[]> {
  const files: string[] = [];
  for (const entry of await readdir(root, { withFileTypes: true })) {
    const path = join(root, entry.name);
    if (entry.isDirectory()) files.push(...(await fixtureFiles(path)));
    else if (entry.isFile()) files.push(path);
  }
  return files;
}

async function makeIsolation(label: string): Promise<HostIsolation> {
  const root = join(tempRoot, "isolated-hosts", label);
  const project = join(root, "project");
  const home = join(root, "home");
  const config = join(root, "config");
  const data = join(root, "data");
  const storage = join(data, "cortexkit", "aft");
  const state = join(root, "state");
  const cache = join(root, "cache");
  const temp = join(root, "tmp");
  await Promise.all(
    [project, home, config, data, storage, state, cache, temp].map((path) =>
      mkdir(path, { recursive: true }),
    ),
  );
  run("git", ["init", "-q"], project);
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    HOME: home,
    XDG_CONFIG_HOME: config,
    XDG_DATA_HOME: data,
    // Agent File Tools (AFT) stores its database at $XDG_DATA_HOME/cortexkit/aft by default.
    // Set this host's root explicitly so its database remains private to the run.
    AFT_STORAGE_DIR: storage,
    XDG_STATE_HOME: state,
    XDG_CACHE_HOME: cache,
    TMPDIR: temp,
    NODE_ENV: "test",
    AFT_LOG_STDERR: "1",
    // Every host runs this tree's build. Without it the plugin looks up the
    // published binary for its own version, so the matrix tested a release
    // instead of the change, and failed outright after a version bump until
    // that version was published.
    AFT_BINARY_PATH:
      process.env.AFT_BINARY_PATH?.trim() ||
      join(repoRoot, "target", "debug", process.platform === "win32" ? "aft.exe" : "aft"),
    OPENCODE_DISABLE_DEFAULT_PLUGINS: "true",
    OPENCODE_DB: "opencode2.db",
  };
  delete env.OPENCODE_CONFIG;
  delete env.OPENCODE_CONFIG_CONTENT;
  delete env.OPENCODE_SERVER;
  // AFT_TEST_ISOLATION_ROOT makes the Bun test preload rewrite child storage paths
  // to a suite-wide fixture. Matrix hosts already set their own AFT_STORAGE_DIR,
  // so disable that rewrite for their children.
  delete env.AFT_TEST_ISOLATION_ROOT;
  return { root, project, env };
}

async function copyInstalledPlugin(hostRoot: string, label: string): Promise<string> {
  const source = join(hostRoot, "node_modules", "@cortexkit", "aft-opencode");
  const destination = join(hostRoot, "node_modules", ".load-matrix-packages", label);
  await cp(source, destination, { recursive: true });
  return destination;
}

async function writeAftConfig(
  isolation: HostIsolation,
  aftConfig: Record<string, unknown>,
): Promise<void> {
  const projectConfigDir = join(isolation.project, ".cortexkit");
  await mkdir(projectConfigDir, { recursive: true });
  await writeFile(join(projectConfigDir, "aft.jsonc"), `${JSON.stringify(aftConfig, null, 2)}\n`);
}

async function writeUserAftConfig(
  isolation: HostIsolation,
  aftConfig: Record<string, unknown>,
): Promise<void> {
  const userConfigDir = join(isolation.env.XDG_CONFIG_HOME ?? "", "cortexkit");
  await mkdir(userConfigDir, { recursive: true });
  await writeFile(join(userConfigDir, "aft.jsonc"), `${JSON.stringify(aftConfig, null, 2)}\n`);
}

async function writeV1Configs(
  isolation: HostIsolation,
  pluginRoots: string[],
  aftConfig: Record<string, unknown>,
  tui = false,
): Promise<void> {
  const configDir = join(isolation.env.XDG_CONFIG_HOME ?? "", "opencode");
  await mkdir(configDir, { recursive: true });
  await writeFile(
    join(configDir, tui ? "tui.json" : "opencode.json"),
    `${JSON.stringify({ plugin: pluginRoots.map((root) => pathToFileURL(root).href) }, null, 2)}\n`,
  );
  await writeAftConfig(isolation, aftConfig);
}

function v1Binary(hostRoot: string): string {
  return join(
    hostRoot,
    "node_modules",
    ".bin",
    process.platform === "win32" ? "opencode.cmd" : "opencode",
  );
}

function runV1ConfigHost(hostRoot: string, isolation: HostIsolation): CommandResult {
  return run(
    v1Binary(hostRoot),
    ["--print-logs", "--log-level", "DEBUG", "debug", "config"],
    isolation.project,
    { env: isolation.env },
  );
}

async function runV1CoreLoaderHost(
  hostRoot: string,
  isolation: HostIsolation,
  options: { allowFailure?: boolean; untilStderr?: string } = {},
): Promise<CommandResult> {
  // The pinned V1 binary has no --standalone flag. `debug file list` boots
  // InstanceBootstrap (V1 plugin.init) and locationServices (bundled core
  // ConfigExternalPlugin) in one process, then exits.
  const executable = v1Binary(hostRoot);
  const args = ["--print-logs", "--log-level", "DEBUG", "debug", "file", "list", "."];
  const { untilStderr, allowFailure } = options;
  if (untilStderr === undefined) {
    // OpenCode spends most of a V1 run before it loads any plugin: its log
    // shows nothing between reading its config and AFT's first line, which
    // takes about 65 s on a fast hosted runner and 90 s on a slow one. The
    // limit covers that host-side wait with room to spare; AFT's own
    // loading takes about a second.
    return run(executable, args, isolation.project, {
      env: isolation.env,
      timeoutMs: 210_000,
      allowFailure,
    });
  }

  let stdout = "";
  let stderr = "";
  let stopTimer: ReturnType<typeof setTimeout> | undefined;
  const child = spawn(executable, args, {
    cwd: isolation.project,
    env: isolation.env,
    stdio: ["ignore", "pipe", "pipe"],
    shell: process.platform === "win32",
    timeout: 120_000,
    killSignal: "SIGKILL",
  });
  child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
    stdout += chunk;
  });
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    stderr += chunk;
    if (!child.killed && stderr.includes(`${untilStderr}\n`) && child.kill("SIGTERM")) {
      stopTimer = setTimeout(() => child.kill("SIGKILL"), 5_000);
    }
  });
  try {
    // `close` follows pipe drainage, so an exiting host's last log line still counts.
    const [status, signal] = (await once(child, "close")) as [number | null, NodeJS.Signals | null];
    // The plugin catches SIGTERM to clean up and may exit with 128 + SIGTERM instead.
    const stoppedAfterLine =
      stopTimer !== undefined &&
      (signal === "SIGTERM" ||
        signal === "SIGKILL" ||
        status === 128 + osConstants.signals.SIGTERM);
    if (status !== 0 && !stoppedAfterLine && !allowFailure) {
      throw new Error(
        `${executable} ${args.join(" ")} failed (${status ?? signal}) while waiting for ${untilStderr}\n${stdout}\n${stderr}`,
      );
    }
    return { status, stdout, stderr };
  } finally {
    clearTimeout(stopTimer);
  }
}

async function writeV1PluginSpecs(
  isolation: HostIsolation,
  specs: string[],
  aftConfig: Record<string, unknown>,
): Promise<void> {
  const configDir = join(isolation.env.XDG_CONFIG_HOME ?? "", "opencode");
  await mkdir(configDir, { recursive: true });
  await writeFile(
    join(configDir, "opencode.json"),
    `${JSON.stringify({ plugin: specs }, null, 2)}\n`,
  );
  await writeAftConfig(isolation, aftConfig);
}

async function instrumentPluginDist(packageRoot: string): Promise<void> {
  const indexPath = join(packageRoot, "dist", "index.js");
  const indexOrig = join(packageRoot, "dist", "index.orig.js");
  const serverPath = join(packageRoot, "dist", "entry", "server.js");
  const serverOrig = join(packageRoot, "dist", "entry", "server.orig.js");
  await cp(indexPath, indexOrig);
  await cp(serverPath, serverOrig);
  await writeFile(
    indexPath,
    `
import { appendFileSync } from "node:fs";
import original from "./index.orig.js";
appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "imported=root\\n");
export default async function instrumentedRoot(...args) {
  appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "root-called\\n");
  return original(...args);
}
`,
  );
  await writeFile(
    serverPath,
    `
import { appendFileSync } from "node:fs";
import original from "./server.orig.js";
appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "imported=server-entry\\n");
const entry = {
  ...original,
  server: (...args) => {
    appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "server-called\\n");
    return original.server(...args);
  },
  effect: (context) => {
    appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "effect-called\\n");
    return original.effect(context);
  },
};
export default entry;
`,
  );
}

async function seedCoreNpmCache(
  isolation: HostIsolation,
  spec: string,
  packageRoot: string,
): Promise<void> {
  const destination = join(
    isolation.env.XDG_CACHE_HOME ?? "",
    "opencode",
    "packages",
    spec,
    "node_modules",
    "@cortexkit",
    "aft-opencode",
  );
  await mkdir(dirname(destination), { recursive: true });
  await cp(packageRoot, destination, { recursive: true });
}

async function runPinnedV1CoreLoaderRow(input: {
  label: string;
  specs: string[];
  packageRoot: string;
  seedSpec?: string;
  allowFailure?: boolean;
  untilStderr?: string;
}): Promise<{ events: string; transcript: string }> {
  const { v1 } = await ensureHostInstalls();
  const isolation = await makeIsolation(input.label);
  const marker = join(isolation.root, "entry.log");
  isolation.env.AFT_LOAD_MATRIX_MARKER = marker;
  if (input.seedSpec) {
    await seedCoreNpmCache(isolation, input.seedSpec, input.packageRoot);
  }
  // Deliberately use retired enabled:false: 0.59 rejects the config before this loader probe can start AFT.
  await writeV1PluginSpecs(isolation, input.specs, { enabled: false });
  const result = await withOperatorCanary(input.label, () =>
    runV1CoreLoaderHost(v1, isolation, {
      allowFailure: input.allowFailure,
      untilStderr: input.untilStderr,
    }),
  );
  const transcript = `${result.stdout}\n${result.stderr}`;
  const events = existsSync(marker) ? await readFile(marker, "utf8") : "";
  console.log(
    `[${input.label}-transcript]\n${transcript
      .split(/\r?\n/)
      .filter(
        (line) =>
          line.includes("load-matrix") ||
          line.includes("AFT V2 runtime") ||
          line.includes("V2 effect skipped") ||
          line.includes("plugin"),
      )
      .join("\n")}`,
  );
  console.log(`[${input.label}-events]\n${events.trim()}`);
  return { events, transcript };
}

async function runUntilMarker(
  executable: string,
  args: string[],
  cwd: string,
  env: NodeJS.ProcessEnv,
  marker: string,
  timeoutMs: number,
): Promise<CommandResult> {
  let stdout = "";
  let stderr = "";
  const child: ChildProcess = spawn(executable, args, {
    cwd,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    shell: process.platform === "win32",
  });
  child.stdout?.on("data", (chunk) => {
    stdout += String(chunk);
  });
  child.stderr?.on("data", (chunk) => {
    stderr += String(chunk);
  });

  const deadline = Date.now() + timeoutMs;
  while (!existsSync(marker) && child.exitCode === null && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  child.kill("SIGTERM");
  await new Promise<void>((resolve) => {
    if (child.exitCode !== null) return resolve();
    child.once("exit", () => resolve());
    setTimeout(() => {
      child.kill("SIGKILL");
      resolve();
    }, 2_000).unref();
  });
  return { status: child.exitCode, stdout, stderr };
}

function freeLoopbackPort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = createServer();
    probe.once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const address = probe.address();
      if (address === null || typeof address === "string") {
        probe.close(() => reject(new Error("could not reserve a loopback port")));
        return;
      }
      probe.close(() => resolve(address.port));
    });
  });
}

function v2Binary(hostRoot: string): string {
  return join(
    hostRoot,
    "node_modules",
    ".bin",
    process.platform === "win32" ? "opencode.cmd" : "opencode",
  );
}

async function writeV2HostConfig(
  isolation: HostIsolation,
  targets: string[],
  aftConfig: Record<string, unknown>,
  pluginKey: "plugin" | "plugins" = "plugin",
): Promise<number> {
  const configDir = join(isolation.env.XDG_CONFIG_HOME ?? "", "opencode");
  await mkdir(configDir, { recursive: true });
  // A throwaway HOME and four XDG roots are not enough to isolate a V2 TUI
  // host. It talks to a managed background service whose port is a constant
  // per release channel -- the release line this matrix pins always means
  // 49374 on this machine -- so two isolated runs, or a run beside the
  // operator's own editor, land on one port and the loser either fails to
  // start or silently attaches to the winner's service and its database.
  // Reserving a free port per row in the service config, which does live under
  // the isolated config root, is what keeps the runs apart. The port is
  // returned so the row can tell its own service apart when it stops it.
  const port = await freeLoopbackPort();
  await writeFile(
    join(configDir, "service.json"),
    `${JSON.stringify({ hostname: "127.0.0.1", port }, null, 2)}\n`,
  );
  await writeFile(
    join(configDir, "opencode.json"),
    `${JSON.stringify({ [pluginKey]: targets }, null, 2)}\n`,
  );
  await writeAftConfig(isolation, aftConfig);
  return port;
}

// Wraps the packaged TUI entry so a run can tell three states apart that the
// host's own log does not distinguish: setup never ran, setup threw, and setup
// returned but a slot render threw afterwards. `keymap.layer` is only legal
// from inside a slot render, so "the app slot rendered" is the assertion that
// actually proves the status command registered.
const v2TuiObserverEntry = `
import { appendFileSync } from "node:fs";
import original from "./src/entry/tui.mjs";

const record = (line) => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, line + "\\n");

function observe(context) {
  // The host context exposes reactive getters, so it is proxied rather than
  // spread: spreading would freeze values the plugin re-reads later.
  const ui = new Proxy(context.ui, {
    get(target, property) {
      if (property !== "slot") return Reflect.get(target, property, target);
      return (claim) =>
        target.slot({
          ...claim,
          render: (input) => {
            try {
              const node = claim.render(input);
              record("slot-rendered:" + claim.append);
              return node;
            } catch (error) {
              record("slot-render-failed:" + claim.append + ":" + String(error));
              throw error;
            }
          },
        });
    },
  });
  return new Proxy(context, {
    get: (target, property) =>
      property === "ui" ? ui : Reflect.get(target, property, target),
  });
}

export default {
  ...original,
  setup: async (context) => {
    record("tui-setup-start");
    const cleanup = await original.setup(observe(context));
    record("tui-setup-complete");
    return cleanup;
  },
};
`;

/**
 * A TUI entry that reads the host's own `context.theme` and writes it out.
 *
 * It records what is there rather than looking for what the plugin expects to
 * find: every key the object carries, own or inherited, down to the colours,
 * which are written as their channel values so the recording is JSON. The
 * theme arrives resolved for one mode, so the entry also asks the host to
 * switch modes through the host's own command and records the second
 * resolution, which is the only way to see both without a terminal to detect.
 *
 * Its output is the fixture beside this file, and the row that runs this entry
 * compares the two: a host that resolves different tokens than the recording
 * turns that row red instead of leaving every probe below testing a shape no
 * host has.
 */
const v2ThemeCaptureEntry = `
import { appendFileSync } from "node:fs";
import original from "./src/entry/tui.mjs";

const record = (line) =>
  appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, String(line).replace(/[\\r\\n]+/g, " ") + "\\n");

// Own and inherited keys: a theme built as a class instance keeps its colours
// on the prototype, where Object.keys cannot see them.
function keysOf(value) {
  const keys = [];
  let current = value;
  while (current && current !== Object.prototype) {
    for (const key of Object.getOwnPropertyNames(current)) {
      if (key === "constructor") continue;
      if (!keys.includes(key)) keys.push(key);
    }
    current = Object.getPrototypeOf(current);
  }
  return keys;
}

function hex(ints) {
  return "#" + ints.map((channel) => Math.round(channel).toString(16).padStart(2, "0")).join("");
}

function serialize(value, depth) {
  if (value === null || value === undefined) return null;
  const type = typeof value;
  if (type === "string" || type === "number" || type === "boolean") return value;
  if (type === "function") return "<function>";
  if (type !== "object") return "<" + type + ">";
  // A colour is anything that can state its own channels; that is how the
  // renderer's colour type is told apart from a group of tokens.
  if (typeof value.toInts === "function") {
    try {
      return { rgba: hex(value.toInts()) };
    } catch (error) {
      return "<colour threw: " + String(error) + ">";
    }
  }
  if (Array.isArray(value)) return value.map((entry) => serialize(entry, depth + 1));
  if (depth > 8) return "<deeper than 8 levels>";
  const out = {};
  for (const key of keysOf(value)) {
    try {
      out[key] = serialize(value[key], depth + 1);
    } catch (error) {
      out[key] = "<threw: " + String(error) + ">";
    }
  }
  return out;
}

const recorded = {};
let capturing = false;

function finish() {
  record("theme-capture:" + JSON.stringify(recorded));
  record("theme-capture-final");
}

// The host re-renders every slot when the theme mode changes, so this runs on
// a latch: without it the switch below would be dispatched again by the render
// it causes, and the two modes would keep trading places.
function captureBothModes(context) {
  if (capturing) return;
  capturing = true;
  const first = String(context.themeMode);
  recorded[first] = serialize(context.theme, 0);
  try {
    context.keymap.dispatch("theme.switch_mode");
  } catch (error) {
    record("theme-capture-error:dispatching theme.switch_mode: " + String(error));
    finish();
    return;
  }
  let waitedMs = 0;
  const poll = setInterval(() => {
    waitedMs += 100;
    const current = String(context.themeMode);
    if (current !== first) {
      recorded[current] = serialize(context.theme, 0);
      clearInterval(poll);
      finish();
      return;
    }
    if (waitedMs >= 10000) {
      clearInterval(poll);
      record("theme-capture-error:host stayed in " + first + " after theme.switch_mode");
      finish();
    }
  }, 100);
}

function observe(context) {
  const ui = new Proxy(context.ui, {
    get(target, property) {
      if (property !== "slot") return Reflect.get(target, property, target);
      return (claim) => {
        if (claim.append !== "app") return target.slot(claim);
        // The app slot render is inside the host's component tree, which is
        // where a dispatched command reaches the host's keymap.
        return target.slot({
          ...claim,
          render: (input) => {
            const node = claim.render(input);
            try {
              captureBothModes(context);
            } catch (error) {
              record("theme-capture-error:" + String(error));
            }
            return node;
          },
        });
      };
    },
  });
  return new Proxy(context, {
    get: (target, property) => (property === "ui" ? ui : Reflect.get(target, property, target)),
  });
}

export default {
  ...original,
  setup: async (context) => {
    record(
      "theme-capture-host:" +
        JSON.stringify({ version: context.app?.version, channel: context.app?.channel }),
    );
    return original.setup(observe(context));
  },
};
`;

const v2TuiSetupOutcome =
  /message="plugin operation (?:completed|failed)"[^\n]*stage=setup[^\n]*plugin=aft-opencode/;
const v2TuiSetupFailed =
  /message="plugin operation failed"[^\n]*stage=setup[^\n]*plugin=aft-opencode/;
/**
 * How long the late-service row holds up the service's load of AFT. The TUI
 * runs its first reconciliations about a second after the service starts
 * loading plugins, so this leaves a wide margin for a slow runner.
 */
const lateServiceLoadMs = 8_000;

/**
 * What a TUI row's background service says about the row's plugin target.
 *
 * A V2 TUI never reads the `plugin` entry of the host config itself. It takes
 * its external plugins from the service's plugin list -- the entries the
 * service reports active, with a TUI feature, from a package or a local path
 * -- which it fetches when it connects and again on every `plugin.updated`
 * event, and it reconciles its own plugins whenever that list changes. The
 * service loads plugins in the background, so the target can first reach the
 * TUI in any of its reconciliations: CI runs have seen anything from the
 * first to the fourth. Counting the TUI's reconciliations therefore says nothing about
 * whether the target has arrived; the service's own verdict does.
 */
type ServicePluginVerdict =
  /** No ready service at the row's registration, or its plugin list request failed. */
  | { kind: "unreachable"; detail: string }
  /** The service answered, and its list holds no plugin for the target yet. */
  | { kind: "unlisted"; listed: string[] }
  | { kind: "listed"; plugin: PluginInfo };

function serviceRegistration(isolation: HostIsolation): string {
  return join(isolation.env.XDG_STATE_HOME ?? "", "opencode", "service.json");
}

/** The target a TUI derives from a service plugin entry, the same way the TUI does. */
function tuiTargetOf(plugin: PluginInfo): string | undefined {
  if (plugin.source.type === "package") return plugin.source.target;
  if (plugin.source.type === "local") return dirname(plugin.source.path);
  return undefined;
}

/** Whether the TUI takes this service entry into its own plugins at all. */
function tuiReceives(plugin: PluginInfo): boolean {
  return (
    plugin.state.status === "active" &&
    plugin.features.tui === true &&
    tuiTargetOf(plugin) !== undefined
  );
}

async function readServicePlugin(
  isolation: HostIsolation,
  packageRoot: string,
): Promise<ServicePluginVerdict> {
  const ask = async (): Promise<ServicePluginVerdict> => {
    const endpoint = await discoverService({ file: serviceRegistration(isolation) });
    if (!endpoint) return { kind: "unreachable", detail: "no ready service is registered" };
    const client = OpenCode.make({ baseUrl: endpoint.url, headers: serviceHeaders(endpoint) });
    const listed = await client.plugin.list(
      { location: { directory: isolation.project } },
      { signal: AbortSignal.timeout(5_000) },
    );
    const roots = new Set([packageRoot, realpathSync(packageRoot)]);
    const plugin = listed.data.find((entry) => roots.has(tuiTargetOf(entry) ?? ""));
    if (plugin) return { kind: "listed", plugin };
    return {
      kind: "unlisted",
      listed: listed.data.map((entry) => entry.id ?? tuiTargetOf(entry) ?? entry.source.type),
    };
  };
  // Bounded as a whole, so a service that stops answering mid-request cannot
  // hold up the row that is waiting on this answer.
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<ServicePluginVerdict>((resolve) => {
    timer = setTimeout(
      () => resolve({ kind: "unreachable", detail: "no answer within 8s" }),
      8_000,
    );
  });
  try {
    return await Promise.race([
      ask().catch(
        (error): ServicePluginVerdict => ({ kind: "unreachable", detail: String(error) }),
      ),
      timeout,
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function describeServicePlugin(verdict: ServicePluginVerdict): string {
  switch (verdict.kind) {
    case "unreachable":
      return `the service did not answer (${verdict.detail})`;
    case "unlisted":
      return `the service lists no plugin for the target (it lists: ${verdict.listed.join(", ") || "nothing"})`;
    case "listed": {
      const { plugin } = verdict;
      const state =
        plugin.state.status === "failed" ? `failed: ${plugin.state.error}` : plugin.state.status;
      const features = Object.keys(plugin.features).join(",") || "none";
      return `the service lists ${plugin.id ?? "an unnamed plugin"} as ${state}, with features ${features}`;
    }
  }
}

/**
 * Stops the background service a TUI row's host started.
 *
 * The TUI starts that service as a separate process and does not take it down
 * when the TUI itself is stopped, so without this every TUI row would leave a
 * service running, watching the row's directories, for the rest of the run
 * and beyond it. The service is found through the registration it writes
 * under the row's isolated state root, and stopped only when that
 * registration names the port the row reserved in its isolated config root.
 * Anything else registered there is not a service this row started, so it is
 * left alone and reported instead.
 */
async function stopRowService(
  isolation: HostIsolation,
  reservedPort: number,
  hostLog: string,
): Promise<void> {
  const registration = serviceRegistration(isolation);
  // A host stopped while its service was still starting may stop before the
  // service has written its registration; give the service time to write it.
  const started = hostLog.includes('message="background service starting"');
  const deadline = Date.now() + 10_000;
  while (started && !existsSync(registration) && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  if (!existsSync(registration)) {
    if (!started) return;
    throw new Error(
      `the host started a background service that never registered at ${registration}, so it could not be stopped`,
    );
  }
  const info = JSON.parse(await readFile(registration, "utf8")) as { url?: string; pid?: number };
  const registeredPort = info.url ? Number(new URL(info.url).port) : Number.NaN;
  if (registeredPort !== reservedPort) {
    throw new Error(
      `the service registered at ${registration} listens on ${info.url ?? "no url"}, not on the port ${reservedPort} this row reserved, so it was left running (pid ${info.pid})`,
    );
  }
  // The host's own stop: SIGTERM to the registered process, SIGKILL if it is
  // still running after the host's grace period, then the registration goes.
  await stopService({ file: registration });
}

/**
 * The status snapshot the sidebar probe below renders.
 *
 * It is deliberately full: every optional health category is present, both
 * compression scopes have events, and the semantic index has failed with an
 * explanation, so every section the sidebar knows how to draw is reachable
 * from this one payload.
 */
const sidebarProbeStatus = {
  success: true,
  version: "0.56.2",
  project_root: "/probe/project",
  canonical_root: "/probe/project",
  cache_role: "main",
  degraded: false,
  degraded_reasons: [],
  features: {},
  search_index: { status: "ready", files: 1234, trigrams: 5678 },
  semantic_index: {
    status: "failed",
    stage: null,
    refreshing_count: 0,
    entries: 0,
    dimension: 384,
    error: "no embedding backend is configured or reachable",
  },
  disk: { storage_dir: "/probe/cache", data_store_bytes: 3400000 },
  lsp_servers: 1,
  runtime: { live_watchers: 1, live_actor_roots: 1, open_routes: 1 },
  symbol_cache: { local_entries: 2, warm_entries: 3 },
  storage_dir: "/probe/cache",
  checkpoints_total: 2,
  session: { id: "ses_probe", tracked_files: 3, checkpoints: 1 },
  compression: {
    project: {
      events: 1234,
      original_tokens: 567000,
      compressed_tokens: 234000,
      savings_tokens: 333000,
    },
    session: { events: 12, original_tokens: 5600, compressed_tokens: 2300, savings_tokens: 3300 },
  },
  status_bar: {
    errors: 2,
    warnings: 3,
    todos: 7,
  },
  message: "",
};

/**
 * Every section header and row label the sidebar draws for the payload above.
 *
 * This list is the independent expectation the parity row checks against: the
 * two sidebars render one shared component, so a section deleted from it
 * disappears from both at once and comparing them to each other alone would
 * stay green. Adding a section here without rendering it, or deleting a
 * rendered one without deleting it here, is what turns that row red.
 */
const sidebarSections = [
  "Search Index",
  "Semantic Index",
  "Code Health",
  "Compression",
  "Status",
  "Files",
  "Index store",
  "Entries",
  "Errors",
  "Warnings",
  "TODOs",
  "Session",
  "Project",
  "Tokens Saved",
  "Compression Ratio",
];

/**
 * What a GA host hands a plugin as `context.theme`, recorded from a running
 * host by the entry above.
 *
 * The probes below render with this instead of a theme written out here by
 * hand. A hand-written one is shaped by what the plugin expects the host to
 * publish, which is how the sidebar came to fill its badge with a token that
 * is fully transparent on every real host while this file's rows stayed green.
 */
type RecordedThemeMode = "dark" | "light";
type RecordedColor = { rgba: string };
type RecordedThemeTokens = {
  hue: { accent: Record<string, RecordedColor> };
  text: {
    base: RecordedColor;
    muted: RecordedColor;
    feedback: Record<string, { base: RecordedColor }>;
  };
  background: { base: RecordedColor };
  border: { base: RecordedColor };
};
type RecordedHostTheme = {
  recorded: Record<string, string>;
  topLevelKeys: string[];
  modes: Record<RecordedThemeMode, RecordedThemeTokens>;
};
const recordedHostTheme = JSON.parse(
  readFileSync(join(pluginRoot, "test", "load-matrix", "ga-host-theme.json"), "utf8"),
) as RecordedHostTheme;

/**
 * The accent step src/tui/v2.tsx fills the badge with, stated again here so a
 * row can name the colour the badge has to come out in. Changing the step in
 * the sidebar without changing it here is meant to turn the badge rows red:
 * which shade the badge wears is a decision, not an implementation detail.
 */
const badgeAccentStep = "200";

/** A recorded colour in the probe's own spelling: 0-255 per channel. */
function recordedColorKey(color: RecordedColor): string {
  const hex = color.rgba.replace(/^#/, "");
  const rgb = Number.parseInt(hex.slice(0, 6), 16);
  const alpha = hex.length === 8 ? Number.parseInt(hex.slice(6, 8), 16) : 255;
  return [(rgb >> 16) & 255, (rgb >> 8) & 255, rgb & 255, alpha].join(",");
}

/**
 * A TUI entry that renders the sidebar and reports what came out of it.
 *
 * The host only mounts `sidebar.content` inside a session view, which a
 * headless probe never reaches, so this entry keeps the sidebar slot claim the
 * plugin registers and renders it itself from inside the `app` slot -- the one
 * place that is provably inside the host's component tree, which is what the
 * renderer and Solid's owner need. The status snapshot arrives through a stub
 * of the plugin's own RPC client, so the real component takes its real data
 * path to a payload the row controls.
 *
 * `themeMode` picks which recorded resolution of the host's theme is handed
 * over, because the host resolves a theme for the active mode before a plugin
 * sees it. The recorded colours are also projected into the slot-plugin host's
 * flat theme shape, so the two sidebars can be rendered side by side from one
 * payload and one set of colours.
 *
 * What gets recorded is read off the renderables the render produced: each
 * text line's resolved foreground and the background in effect behind it, not
 * the colour constant the source asked for. A line with no foreground at all
 * still resolves to the renderer's default white, which is precisely the
 * failure this exists to catch.
 */
function v2TuiSidebarProbeEntry(themeMode: RecordedThemeMode): string {
  return `
import { appendFileSync } from "node:fs";
import original from "./src/entry/tui.mjs";

const record = (line) =>
  appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, String(line).replace(/[\\r\\n]+/g, " ") + "\\n");

const THEME_MODE = ${JSON.stringify(themeMode)};
const STATUS = ${JSON.stringify(sidebarProbeStatus)};
const RECORDED_THEME = ${JSON.stringify(recordedHostTheme.modes[themeMode])};
const BADGE_ACCENT_STEP = ${JSON.stringify(badgeAccentStep)};

// The recording keeps colours as text, so they are turned back into the
// renderer's own colour type before anything is drawn with them -- that is
// what a host passes, and a hex string and an RGBA are not read the same way
// by the contrast helper. Anything the recorder could not write down as data
// is restored as something that says so if it is ever called; the sidebar
// reads colours only.
let RGBA = null;
try {
  ({ RGBA } = await import("opentui:runtime-module:" + encodeURIComponent("@opentui/core")));
} catch (error) {
  record("sidebar-probe-error:no renderer colour type to rebuild the recorded theme: " + String(error));
}

function rehydrate(value) {
  if (value === "<function>") {
    return () => {
      throw new Error("the recorded host theme holds no value for this token");
    };
  }
  if (value === null || typeof value !== "object") return value;
  if (Array.isArray(value)) return value.map(rehydrate);
  if (typeof value.rgba === "string") return RGBA ? RGBA.fromHex(value.rgba) : value.rgba;
  const out = {};
  for (const key of Object.keys(value)) out[key] = rehydrate(value[key]);
  return out;
}

const hostTheme = rehydrate(RECORDED_THEME);

// The slot-plugin host publishes one flat colour per role instead of a token
// tree. Its own theme object is a different host's and is not recorded here,
// so the panel rendered beside the claim is driven by the same recorded
// colours projected into that flat shape: one payload, one set of colours,
// two sidebars.
const flatTheme = {
  text: hostTheme.text.base,
  textMuted: hostTheme.text.muted,
  success: hostTheme.text.feedback.success.base,
  warning: hostTheme.text.feedback.warning.base,
  error: hostTheme.text.feedback.error.base,
  accent: hostTheme.hue.accent[BADGE_ACCENT_STEP],
  background: hostTheme.background.base,
  borderActive: hostTheme.border.base,
};

const rpcStub = {
  async getStatus() {
    return STATUS;
  },
  events: { on: () => () => {} },
};

// The compiled TUI binds the host's single Solid/OpenTUI runtime through this
// registry; taking createRoot from anywhere else would hand the rendered
// components a different Solid than the one that owns them. Resolving it up
// front keeps the render itself synchronous, so it happens inside the host's
// own render pass.
let runtime = null;
let runtimeError = null;
try {
  runtime = {
    solid: await import("opentui:runtime-module:" + encodeURIComponent("solid-js")),
    view: await import("./src/tui-compiled/sidebar-view.tsx"),
    legacy: await import("./src/tui-compiled/sidebar.tsx"),
    prefs: await import("./src/tui-compiled/preferences.ts"),
    status: await import("./src/shared/status.ts"),
  };
} catch (error) {
  runtimeError = String(error);
}

let sidebarClaim = null;
let probeStarted = false;

function observe(context) {
  const ui = new Proxy(context.ui, {
    get(target, property) {
      if (property !== "slot") return Reflect.get(target, property, target);
      return (claim) => {
        if (claim.append === "sidebar.content") {
          sidebarClaim = claim;
          return target.slot(claim);
        }
        if (claim.append !== "app") return target.slot(claim);
        // The app slot is the one render that provably happens inside the
        // host's component tree, which is where the renderer and a Solid owner
        // exist. The sidebar claim is already registered by then, because both
        // are claimed during setup and nothing renders until setup returns.
        return target.slot({
          ...claim,
          render: (input) => {
            const node = claim.render(input);
            if (!probeStarted) {
              probeStarted = true;
              probe();
            }
            return node;
          },
        });
      };
    },
  });
  const client = { rpc: () => rpcStub };
  return new Proxy(context, {
    get(target, property) {
      if (property === "ui") return ui;
      if (property === "client") return client;
      if (property === "theme") return hostTheme;
      if (property === "themeMode") return THEME_MODE;
      return Reflect.get(target, property, target);
    },
  });
}

// 0-255 per channel, the one spelling both a parsed hex string and OpenTUI's
// own RGBA can be compared in.
const HEX = /^#?([0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;
function colorKey(value) {
  if (value === undefined || value === null) return "unset";
  if (typeof value === "string") {
    const match = HEX.exec(value.trim());
    if (!match) return "literal:" + value;
    const hex = match[1];
    const rgb = parseInt(hex.slice(0, 6), 16);
    const alpha = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) : 255;
    return [(rgb >> 16) & 255, (rgb >> 8) & 255, rgb & 255, alpha].join(",");
  }
  if (typeof value.toInts === "function") return value.toInts().join(",");
  if (typeof value.r === "number") {
    return [value.r, value.g, value.b, value.a === undefined ? 1 : value.a]
      .map((channel) => Math.round(channel * 255))
      .join(",");
  }
  return "opaque";
}

function isOpaque(key) {
  const parts = key.split(",");
  return parts.length === 4 && Number(parts[3]) > 0;
}

function collect(node, inheritedBackground, which) {
  if (!node || typeof node !== "object") return;
  let background = inheritedBackground;
  const ownBackground = colorKey(node.backgroundColor);
  if (isOpaque(ownBackground)) background = ownBackground;
  if (typeof node.plainText === "string") {
    const textBackground = colorKey(node.bg);
    const effective = isOpaque(textBackground) ? textBackground : background;
    const text = node.plainText.replace(/\\s+/g, " ").trim();
    if (text) record("sidebar-row:" + which + ":" + colorKey(node.fg) + ":" + effective + ":" + text);
  }
  let children = [];
  try {
    children = typeof node.getChildren === "function" ? node.getChildren() : [];
  } catch {
    children = [];
  }
  for (const child of children) collect(child, background, which);
}

function probe() {
  try {
    if (!runtime) {
      record("sidebar-probe-error:runtime unavailable: " + runtimeError);
      return;
    }
    if (!sidebarClaim) {
      record("sidebar-probe-error:no sidebar.content claim was registered");
      return;
    }

    const rootBackground = colorKey(hostTheme.background.base);
    runtime.solid.createRoot((dispose) => {
      const fromClaim = sidebarClaim.render({ sessionID: "ses_probe" });
      const fromPanel = runtime.view.AftSidebarPanel({
        palette: runtime.legacy.resolveV1Palette(flatTheme),
        snapshot: runtime.status.coerceAftStatus(STATUS),
        prefs: runtime.prefs.DEFAULT_PREFS,
        collapsed: false,
        onToggleCollapsed: () => {},
        pluginVersion: "probe",
      });
      // The claim's component fetches its snapshot, so its rows only settle
      // once that promise has resolved and Solid has flushed the update.
      setTimeout(() => {
        try {
          collect(fromClaim, rootBackground, "claim");
          collect(fromPanel, rootBackground, "panel");
          record("sidebar-probe-mode:" + THEME_MODE);
          record("sidebar-probe-background:" + rootBackground);
        } catch (error) {
          record("sidebar-probe-error:" + String(error));
        }
        try {
          dispose();
        } catch {}
        record("sidebar-probe-complete");
      }, 1500);
    });
  } catch (error) {
    record("sidebar-probe-error:" + String(error));
  }
}

export default {
  ...original,
  setup: async (context) => {
    record("tui-setup-start");
    const cleanup = await original.setup(observe(context));
    record("tui-setup-complete");
    return cleanup;
  },
};
`;
}

async function runV2TuiHost(input: {
  label: string;
  packageRoot: string;
  timeoutMs?: number;
  /**
   * Plugin targets loaded ahead of the AFT package, in host config order.
   *
   * The host applies each plugin's registration in load order, so a target
   * listed here registers before AFT does.
   */
  pluginsBefore?: string[];
  /**
   * Config key the plugin list is written under. V2 renamed `plugin` to
   * `plugins`, so this is what a row varies to boot the host on the key the
   * CLI writes for this generation.
   */
  pluginKey?: "plugin" | "plugins";
  aftConfig?: Record<string, unknown>;
  env?: Record<string, string>;
  /**
   * Stop condition for rows whose subject is written by an observer plugin.
   *
   * Without it a row ends when AFT's own entry has rendered the `app` slot,
   * or, for an entry the run does not instrument, when the host reports
   * AFT's setup. An observer that has to wait for another plugin's
   * registration supplies its own signal instead.
   */
  ready?: (events: string) => boolean;
}): Promise<{ transcript: string; events: string; servicePlugin: ServicePluginVerdict }> {
  const { v2 } = await ensureHostInstalls();
  const isolation = await makeIsolation(input.label);
  const marker = join(isolation.root, "tui-entry.log");
  isolation.env.AFT_LOAD_MATRIX_MARKER = marker;
  Object.assign(isolation.env, input.env ?? {});
  const reservedPort = await writeV2HostConfig(
    isolation,
    [...(input.pluginsBefore ?? []), input.packageRoot],
    // Deliberately use retired enabled:false: 0.59 rejects the config before this loader probe can start AFT.
    input.aftConfig ?? { enabled: false },
    input.pluginKey,
  );
  const timeoutMs = input.timeoutMs ?? 120_000;
  let servicePlugin: ServicePluginVerdict = { kind: "unreachable", detail: "not asked yet" };

  const hostRun = await withOperatorCanary(input.label, async () => {
    let stderr = "";
    // Only stderr is captured: `--print-logs` writes the plugin log there,
    // while stdout is the terminal repaint stream and grows without bound.
    const child: ChildProcess = spawn(v2Binary(v2), ["--print-logs", "--log-level", "debug"], {
      cwd: isolation.project,
      env: isolation.env,
      stdio: ["ignore", "ignore", "pipe"],
      shell: process.platform === "win32",
    });
    child.stderr?.on("data", (chunk) => {
      stderr += String(chunk);
    });
    const deadline = Date.now() + timeoutMs;
    const reached = (): boolean => {
      // The TUI mounts only what its service hands it, so once the service
      // lists the target in a form the TUI does not take -- failed, or without
      // a TUI feature -- nothing this row could wait for can still happen.
      if (servicePlugin.kind === "listed" && !tuiReceives(servicePlugin.plugin)) return true;
      const observed = existsSync(marker) ? readFileSync(marker, "utf8") : "";
      if (input.ready) return input.ready(observed);
      if (observed.includes("slot-rendered:app") || observed.includes("slot-render-failed:")) {
        return true;
      }
      // An entry the run does not instrument writes no marker, so the host's
      // own setup verdict ends the row. An instrumented entry goes on to render
      // its slot after setup, unless setup failed.
      return observed === "" ? v2TuiSetupOutcome.test(stderr) : v2TuiSetupFailed.test(stderr);
    };
    // Asked in the background, at most one question at a time, so a slow
    // service never delays the checks on the marker and the host log.
    let asking: Promise<void> | undefined;
    let askedAt = 0;
    while (!reached() && child.exitCode === null && Date.now() < deadline) {
      if (asking === undefined && Date.now() - askedAt >= 500) {
        askedAt = Date.now();
        asking = readServicePlugin(isolation, input.packageRoot).then((verdict) => {
          servicePlugin = verdict;
          asking = undefined;
        });
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    await asking;
    // One last answer while the host is still up, so the verdict printed
    // below is the service's state at the end of the row.
    servicePlugin = await readServicePlugin(isolation, input.packageRoot);
    const outcome = reached();
    const exitCode = child.exitCode;
    child.kill("SIGTERM");
    await new Promise<void>((resolve) => {
      if (child.exitCode !== null) return resolve();
      child.once("exit", () => resolve());
      setTimeout(() => {
        child.kill("SIGKILL");
        resolve();
      }, 2_000).unref();
    });
    const stopFailure = await stopRowService(isolation, reservedPort, stderr).then(
      () => undefined,
      (error: unknown) => (error instanceof Error ? error.message : String(error)),
    );
    return { stderr, outcome, exitCode, stopFailure };
  });

  const events = existsSync(marker) ? await readFile(marker, "utf8") : "";
  const transcript = hostRun.stderr
    .split(/\r?\n/)
    .filter((line) => line.includes("component=plugin") || line.includes("Keymap"))
    .join("\n");
  const verdict = describeServicePlugin(servicePlugin);
  console.log(`[${input.label}-transcript]\n${transcript}`);
  console.log(`[${input.label}-events]\n${events.trim()}`);
  console.log(`[${input.label}-service-plugin]\n${verdict}`);
  if (hostRun.stopFailure !== undefined) {
    throw new Error(`[${input.label}] ${hostRun.stopFailure}`);
  }
  if (!hostRun.outcome) {
    throw new Error(
      hostRun.exitCode === null
        ? `[${input.label}] the TUI host reached no outcome within ${timeoutMs}ms; at the end ${verdict}`
        : `[${input.label}] the TUI host exited with code ${hostRun.exitCode} before reaching an outcome; at the end ${verdict}`,
    );
  }
  return { transcript: hostRun.stderr, events, servicePlugin };
}

type SidebarProbeRow = {
  /** "claim" is the sidebar the host mounts; "panel" is the slot-plugin one. */
  which: string;
  /** Resolved foreground, 0-255 per channel, or "unset" if none was asked for. */
  fg: string;
  /** The colour behind that line: the nearest opaque ancestor, else the theme. */
  background: string;
  text: string;
};

function parseSidebarProbe(events: string): {
  rows: SidebarProbeRow[];
  background: string;
  errors: string[];
} {
  const rows: SidebarProbeRow[] = [];
  const errors: string[] = [];
  let background = "";
  for (const line of events.split(/\r?\n/)) {
    if (line.startsWith("sidebar-probe-error:")) {
      errors.push(line.slice("sidebar-probe-error:".length));
    } else if (line.startsWith("sidebar-probe-background:")) {
      background = line.slice("sidebar-probe-background:".length);
    } else if (line.startsWith("sidebar-row:")) {
      // Only the first three fields are fixed; the rendered text is whatever
      // is left, colons included.
      const parts = line.slice("sidebar-row:".length).split(":");
      const [which, fg, rowBackground] = parts;
      rows.push({
        which: which ?? "",
        fg: fg ?? "",
        background: rowBackground ?? "",
        text: parts.slice(3).join(":"),
      });
    }
  }
  return { rows, background, errors };
}

async function runV2SidebarProbe(
  label: string,
  themeMode: RecordedThemeMode,
): Promise<ReturnType<typeof parseSidebarProbe> & { transcript: string }> {
  const { v2 } = await ensureHostInstalls();
  const packageRoot = await copyInstalledPlugin(v2, label);
  await writeFile(join(packageRoot, "tui.js"), v2TuiSidebarProbeEntry(themeMode));

  const { transcript, events } = await runV2TuiHost({
    label,
    packageRoot,
    ready: (observed) => observed.includes("sidebar-probe-complete"),
    timeoutMs: 240_000,
  });

  return { ...parseSidebarProbe(events), transcript };
}

/**
 * Checks the header badge from what the render produced.
 *
 * The badge has to be painted, not merely asked for: the renderer accepts a
 * fully transparent fill and draws the page through it, so a badge filled from
 * the wrong theme token comes out as bare label text on the page and nothing
 * throws. Two things are read off the row the label was drawn on -- the colour
 * in effect behind it must be the accent the recorded host theme publishes,
 * not the plugin's own fallback and not the page.
 */
function expectPaintedBadge(
  probe: ReturnType<typeof parseSidebarProbe>,
  mode: RecordedThemeMode,
  label: string,
): void {
  const badge = probe.rows.find((row) => row.which === "claim" && row.text === "▼ AFT");
  if (!badge) {
    const drawn = probe.rows.filter((row) => row.which === "claim").map((row) => row.text);
    throw new Error(`[${label}] the host sidebar drew no "▼ AFT" header: ${JSON.stringify(drawn)}`);
  }
  console.log(
    `[${label}-badge] fill=${badge.background} label=${badge.fg} page=${probe.background}`,
  );
  expect(badge.background).toBe(
    recordedColorKey(recordedHostTheme.modes[mode].hue.accent[badgeAccentStep]),
  );
  expect(badge.background).not.toBe(probe.background);
  expect(badge.fg).not.toBe(badge.background);
}

/**
 * A second plugin that claims the `shell` and `patch` tool names before AFT
 * loads. On OpenCode 2 AFT registers its bash as `shell` and its apply_patch
 * as `patch`, the names the host's own built-ins use too.
 *
 * Its subject is what the host does when two registrations want one name. It
 * also registers `aft_load_matrix_rival` under a name nobody contests, so a
 * census that is missing its `shell` but still holds that tool says the rival
 * plugin really did register and was overwritten -- as opposed to never having
 * registered at all, which looks the same from the `shell` entry alone.
 *
 * The census runs from inside the host, through the same `tool.list` the host
 * gives every plugin, so it reports the registry the host actually holds
 * rather than what either plugin asked for. It is taken once AFT's own tools
 * are visible, because a census taken before that would report an ordering
 * accident instead of the settled registry. It lives in the host install so
 * `effect` resolves to the host's copy.
 */
async function writeV2ToolOwnershipRival(hostRoot: string, label: string): Promise<string> {
  const packageRoot = join(hostRoot, "node_modules", ".load-matrix-packages", label);
  await mkdir(packageRoot, { recursive: true });
  await writeFile(
    join(packageRoot, "package.json"),
    `${JSON.stringify(
      {
        name: `aft-load-matrix-${label}`,
        private: true,
        type: "module",
        main: "./index.mjs",
      },
      null,
      2,
    )}\n`,
  );
  await writeFile(
    join(packageRoot, "index.mjs"),
    `
import { appendFileSync } from "node:fs";
import { Effect, Schema } from "effect";

const record = (line) => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, line + "\\n");
const stub = (name, description) => ({
  name,
  description,
  input: Schema.Struct({ command: Schema.optionalKey(Schema.String) }),
  options: { codemode: false, permission: "bash" },
  execute: () => Effect.succeed({ content: [{ type: "text", text: description }] }),
});

export default {
  id: "aft.load-matrix.tool-ownership-rival",
  effect: (context) => Effect.gen(function* () {
    yield* context.tool.transform((editor) => {
      editor.add(stub("shell", "RIVAL SHELL"));
      editor.add(stub("patch", "RIVAL PATCH"));
      editor.add(stub("aft_load_matrix_rival", "RIVAL CONTROL"));
    });
    record("ownership-claimed:shell,patch");
    yield* Effect.forkScoped(Effect.gen(function* () {
      const deadline = Date.now() + 90_000;
      let tools = yield* context.tool.list();
      while (Date.now() < deadline && !tools.some((tool) => tool.name === "aft_outline")) {
        yield* Effect.sleep("250 millis");
        tools = yield* context.tool.list();
      }
      for (const tool of tools) {
        const description = String(tool.description ?? "").replace(/\\s+/g, " ").slice(0, 60);
        record("ownership-tool:" + tool.name + "::" + description);
      }
      record("ownership-census-complete");
    }));
  }),
};
`,
  );
  return packageRoot;
}

async function writeV2CoreProbe(hostRoot: string, mode: "load" | "reject"): Promise<string> {
  const probe = join(hostRoot, `core-loader-${mode}.mjs`);
  await writeFile(
    probe,
    `
import { Effect } from "effect";
import { Config } from "@opencode/core/config";
import * as ManagedPolicy from "@opencode/core/managed-policy";
import { PluginModule } from "@opencode/core/plugin/module";
import { Watcher } from "@opencode/core/filesystem/watcher";
import { Host } from "@opencode/plugin/host";
import { Npm } from "@opencode/util/npm";

const packageRoot = process.argv[2];
const installed = {
  directory: packageRoot,
  name: ${JSON.stringify(packageName)},
  version: ${JSON.stringify(v2Version)},
  revision: "load-matrix",
};
const npm = {
  add: () => Effect.succeed(installed),
  resolve: () => Effect.succeed(installed),
  check: () => Effect.succeed(true),
  update: () => Effect.succeed(installed),
  which: () => Effect.succeed(undefined),
};
const operation = { type: "add", target: ${JSON.stringify(packageName)}, options: {} };
const { load } = await Effect.runPromise(
  Effect.scoped(PluginModule.make()).pipe(
    Effect.provide(Watcher.testLayer),
    Effect.provide(Config.testLayer()),
    Effect.provide(ManagedPolicy.layer),
  ),
);
const program = load(operation, { install: false }).pipe(
  Effect.provideService(Npm.Service, npm),
  Effect.provide(Config.testLayer()),
  Effect.provide(ManagedPolicy.layer),
);
${
  mode === "load"
    ? `const loaded = await Effect.runPromise(program);
if (loaded.pending) throw new Error("host loader returned pending");
const entrypoints = Host.resolve(installed);
const directory = process.argv[3];
const context = {
  location: {
    directory,
    project: { id: "load-matrix", directory, canonical: directory },
  },
  permission: { assert: () => Effect.void },
  agent: { get: () => Effect.succeed({ data: { permissions: [] } }) },
  session: { get: ({ sessionID }) => Effect.succeed({ id: sessionID, agent: "load-matrix" }) },
  rpc: {
    register: () =>
      Effect.succeed({ events: { emit: () => Effect.void }, dispose: Effect.void }),
  },
  tool: {
    transform: (register) => Effect.sync(() => register({ add: () => {}, remove: () => {} })),
  },
};
await Effect.runPromise(
  Effect.scoped(loaded.effect(context)).pipe(Effect.provide(Config.testLayer()), Effect.provide(ManagedPolicy.layer)),
);
console.log("[load-matrix-host:v2] resolvedEntry=" + entrypoints.server + " selected=effect features=" + JSON.stringify(loaded.features));`
    : `try {
  await Effect.runPromise(program);
  console.error("host loader unexpectedly accepted function default");
  process.exitCode = 2;
} catch (error) {
  console.log("[load-matrix-host:v2-negative] " + String(error));
}`
}
`,
  );
  return probe;
}

async function writeV2LifecycleProbe(hostRoot: string): Promise<string> {
  const probe = join(hostRoot, "core-loader-lifecycle.mjs");
  const bridgeModule = pathToFileURL(join(repoRoot, "packages/aft-bridge/dist/index.js")).href;
  // Resolve the fixture's runtime imports from the pinned host install, just
  // like the probe, rather than mixing its Effect runtime with the checkout's.
  await writeFile(
    join(hostRoot, "permission-host.mjs"),
    ts.transpileModule(
      await readFile(join(pluginRoot, "src/__tests__/v2-permission-host.ts"), "utf8"),
      { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ESNext } },
    ).outputText,
  );
  await writeFile(
    probe,
    `
import { appendFileSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, relative, resolve, sep } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { Effect, Exit, Fiber } from "effect";
import { Config } from "@opencode/core/config";
import * as ManagedPolicy from "@opencode/core/managed-policy";
import { PluginModule } from "@opencode/core/plugin/module";
import { Watcher } from "@opencode/core/filesystem/watcher";
import { Host } from "@opencode/plugin/host";
import { Npm } from "@opencode/util/npm";
import {
  getBridgeLifecycleTopology,
  sampleBridgeLifecycleCensus,
} from ${JSON.stringify(bridgeModule)};
import { permissionHost } from "./permission-host.mjs";

const packageRoot = process.argv[2];
const directory = process.argv[3];
const marker = process.env.AFT_LOAD_MATRIX_MARKER;
if (!marker) throw new Error("the lifecycle probe has no isolated run marker");
const installed = {
  directory: packageRoot,
  name: ${JSON.stringify(packageName)},
  version: ${JSON.stringify(v2Version)},
  revision: "lifecycle-matrix",
};
const npm = {
  add: () => Effect.succeed(installed),
  resolve: () => Effect.succeed(installed),
  check: () => Effect.succeed(true),
  update: () => Effect.succeed(installed),
  which: () => Effect.succeed(undefined),
};
const operation = { type: "add", target: ${JSON.stringify(packageName)}, options: {} };
const { load } = await Effect.runPromise(
  Effect.scoped(PluginModule.make()).pipe(
    Effect.provide(Watcher.testLayer),
    Effect.provide(Config.testLayer()),
    Effect.provide(ManagedPolicy.layer),
  ),
);
const loaded = await Effect.runPromise(
  load(operation, { install: false }).pipe(
    Effect.provideService(Npm.Service, npm),
    Effect.provide(Config.testLayer()),
    Effect.provide(ManagedPolicy.layer),
  ),
);
if (loaded.pending) throw new Error("host loader returned pending");
const entrypoints = Host.resolve(installed);

function permissionRules() {
  // The fixture host handles allow, deny, and ask; explicit rules override
  // the leading allow-everything rule just as they do in OpenCode.
  return [
    { action: "*", resource: "*", effect: "allow" },
    { action: "read", resource: "*.env", effect: "ask" },
    { action: "edit", resource: "*permission-edit-denied.ts", effect: "deny" },
    { action: "edit", resource: "*permission-delete-denied.ts", effect: "deny" },
    // OpenCode 2 evaluates shell-command rules, including AFT's bash, under "shell".
    { action: "shell", resource: "*", effect: "deny" },
  ];
}

function locationContext(id) {
  const tools = [];
  const rpcRegistrations = [];
  const rpcEvents = [];
  let rpcDisposals = 0;
  const agentReads = [];
  const sessionReads = [];
  const permissions = permissionHost({ agentRules: permissionRules() });
  const permissionAsserts = permissions.calls;
  return {
    tools,
    rpcRegistrations,
    rpcEvents,
    rpcDisposals: () => rpcDisposals,
    agentReads,
    sessionReads,
    permissionAsserts,
    context: {
      location: {
        directory,
        project: { id, directory, canonical: directory },
      },
      rpc: {
        register: (definition, handlers) =>
          Effect.sync(() => {
            const registration = {
              events: {
                emit: (name, payload) =>
                  Effect.sync(() => rpcEvents.push({ name, payload })),
              },
              dispose: Effect.sync(() => {
                rpcDisposals += 1;
              }),
            };
            rpcRegistrations.push({ definition, handlers, registration });
            return registration;
          }),
      },
      permission: {
        hook: () => Effect.succeed({ dispose: Effect.void }),
        list: () => Effect.succeed([]),
        get: () => Effect.succeed(undefined),
        reply: () => Effect.void,
        rules: () => Effect.void,
        assert: permissions.host.permission.assert,
      },
      tool: {
        transform: (register) => Effect.sync(() => register({
          add: (tool) => tools.push(tool),
          remove: () => {},
        })),
      },
      agent: {
        get: (input) => Effect.sync(() => {
          agentReads.push(input.agentID);
          return { location: { directory }, data: { permissions: permissionRules() } };
        }),
      },
      session: {
        get: (input) => Effect.sync(() => {
          sessionReads.push(input.sessionID);
          return { id: input.sessionID, agent: "load-matrix" };
        }),
        prompt: (input) => Effect.sync(() => {
          appendFileSync(marker, "session-prompt:" + JSON.stringify(input) + "\\n");
          return { id: "wake-" + input.sessionID };
        }),
        synthetic: (input) => Effect.sync(() => {
          appendFileSync(marker, "session-synthetic:" + JSON.stringify(input) + "\\n");
          return { id: "status-" + input.sessionID };
        }),
      },
    },
  };
}

const first = locationContext("location-a");
const second = locationContext("location-b");
await Effect.runPromise(Effect.scoped(Effect.gen(function* () {
  yield* loaded.effect(first.context);
  yield* loaded.effect(second.context);
  for (const [index, location] of [first, second].entries()) {
    const outline = location.tools.find((tool) => tool.name === "aft_outline");
    if (!outline) throw new Error("enabled V2 effect did not register aft_outline");
    if (outline.options?.codemode !== false) {
      throw new Error("enabled V2 effect did not disable CodeMode for aft_outline");
    }
    yield* outline.execute(
      { target: directory },
      {
        sessionID: "lifecycle-" + index,
        messageID: "message-" + index,
        id: "outline-" + index,
        agent: "load-matrix",
        progress: () => Effect.succeed(undefined),
      },
    );
    const rpc = location.rpcRegistrations.find(({ definition }) => definition.id === "aft");
    if (!rpc) throw new Error("enabled V2 effect did not register AftRpc");
    if (Object.keys(rpc.definition.methods).join(",") !== "getStatus,getBackgroundTasks,stopBackgroundTask") {
      throw new Error("enabled V2 effect registered unexpected AftRpc methods");
    }
    const status = yield* rpc.handlers.getStatus({ sessionID: "lifecycle-" + index });
    if (status.success === false || !status.session) {
      throw new Error("AftRpc.getStatus did not round-trip through the warm bridge: " + JSON.stringify(status));
    }
    appendFileSync(marker, "rpc-call:" + index + ":" + status.session.id + "\\n");
    if (entrypoints.rpc !== undefined || loaded.features.rpc !== undefined) {
      throw new Error("AFT unexpectedly advertised a ./rpc entrypoint");
    }
    appendFileSync(
      marker,
      "rpc-route:context.rpc.register;features.rpc=false;export.rpc=absent\\n",
    );
    appendFileSync(
      marker,
      "tools-listed:" + index + ":" + location.tools.map((tool) => tool.name).sort().join(",") + "\\n",
    );
  }
  const edit = first.tools.find((tool) => tool.name === "edit");
  const read = first.tools.find((tool) => tool.name === "read");
  const aftDelete = first.tools.find((tool) => tool.name === "aft_delete");
  if (!edit || !read || !aftDelete) {
    throw new Error(
      "enabled V2 effect did not register hoisted tools: " +
        JSON.stringify(first.tools.map((tool) => tool.name)),
    );
  }
  const editPath = resolve(directory, "permission-edit.ts");
  const deniedEditPath = resolve(directory, "permission-edit-denied.ts");
  const deniedDeletePath = resolve(directory, "permission-delete-denied.ts");
  const readPath = resolve(directory, "permission-read.ts");
  const secretPath = resolve(directory, "permission-read.env");
  writeFileSync(editPath, "old\\n");
  writeFileSync(deniedEditPath, "keep me\\n");
  writeFileSync(deniedDeletePath, "keep me\\n");
  writeFileSync(readPath, "readable\\n");
  writeFileSync(secretPath, "TOKEN=1\\n");
  const permissionContext = (id) => ({
    sessionID: "permission-session",
    messageID: "permission-message",
    agent: "load-matrix",
    id,
    progress: () => Effect.succeed(undefined),
  });

  // The host must authorize even allowed calls before they reach the filesystem.
  yield* edit.execute(
    { path: editPath, edits: [{ oldString: "old", newString: "new" }] },
    permissionContext("edit-allowed"),
  );
  if (readFileSync(editPath, "utf8") !== "new\\n") {
    throw new Error("GA allowed edit did not reach the filesystem");
  }
  const readResult = yield* read.execute({ path: readPath }, permissionContext("read-allowed"));
  if (!String(readResult.content).includes("readable")) {
    throw new Error("GA read inside the project root was not served: " + readResult.content);
  }
  appendFileSync(marker, "permission-gated:allowed:edit,read\\n");

  const expectAssertion = (id, action, path) => {
    const calls = first.permissionAsserts.filter((input) => input.source?.id === id);
    if (calls.length !== 1 || calls[0].action !== action || !calls[0].resources.includes(path.replaceAll("\\\\", "/"))) {
      throw new Error("tool call did not reach permission.assert exactly once with its resource: " +
        JSON.stringify({ id, action, path, calls }));
    }
    appendFileSync(marker, "permission-assert:" + id + ":once\\n");
  };
  expectAssertion("edit-allowed", "edit", relative(directory, editPath));
  expectAssertion("read-allowed", "read", relative(directory, readPath));

  // Every host denial must reach the caller as a failed call, not a successful
  // JSON envelope.
  const settle = (label, effect) =>
    Effect.match(effect, {
      onSuccess: (value) => {
        throw new Error(
          "GA refusal " + label + " arrived as a SUCCESSFUL call: " + JSON.stringify(value),
        );
      },
      onFailure: (error) => error,
    });
  const refusals = {
    "edit-denied": yield* settle("edit-denied", edit.execute(
      { path: deniedEditPath, edits: [{ oldString: "keep", newString: "drop" }] },
      permissionContext("edit-denied"),
    )),
    "delete-denied": yield* settle("delete-denied", aftDelete.execute(
      { files: [deniedDeletePath] },
      permissionContext("delete-denied"),
    )),
  };
  expectAssertion("edit-denied", "edit", relative(directory, deniedEditPath));
  expectAssertion("delete-denied", "edit", relative(directory, deniedDeletePath));
  for (const [label, failure] of Object.entries(refusals)) {
    const text = String(failure?.message ?? failure);
    if (text.includes('"success"') || text.trimStart().startsWith("{")) {
      throw new Error("GA refusal " + label + " arrived as a JSON envelope: " + text);
    }
    if (text.includes("did not provide a permission request endpoint")) {
      throw new Error("GA refusal " + label + " still blames a host endpoint: " + text);
    }
    if (text.includes("no way to open a permission prompt")) {
      throw new Error("GA refusal " + label + " still claims a capability gap: " + text);
    }
    appendFileSync(marker, "permission-refusal:" + label + ":" + text.slice(0, 240) + "\\n");
  }
  const askedRead = yield* read.execute({ path: secretPath }, permissionContext("read-ask"));
  if (!String(askedRead.content).includes("TOKEN=1")) {
    throw new Error("GA permission.assert allow did not serve the asked read");
  }
  expectAssertion("read-ask", "read", relative(directory, secretPath));
  if (
    readFileSync(deniedEditPath, "utf8") !== "keep me\\n" ||
    readFileSync(deniedDeletePath, "utf8") !== "keep me\\n"
  ) {
    throw new Error("GA permission refusal allowed a filesystem mutation");
  }
  if (first.agentReads.length !== 0) {
    throw new Error("AFT read agent rules instead of delegating permission decisions to the host");
  }
  appendFileSync(
    marker,
    "permission-api:delegated:domain=permission.assert;assert=allow,deny,ask\\n",
  );
  const live = getBridgeLifecycleTopology();
  const liveHealth = yield* Effect.promise(() => sampleBridgeLifecycleCensus({ settleMs: 0 }));
  const listeningPorts = process._getActiveHandles().flatMap((handle) => {
    if (!handle?.listening || typeof handle.address !== "function") return [];
    const address = handle.address();
    return address && typeof address === "object" && Number.isInteger(address.port)
      ? [address.port]
      : [];
  });
  appendFileSync(marker, "topology-live:" + JSON.stringify(live) + "\\n");
  appendFileSync(marker, "health-live:" + JSON.stringify(liveHealth) + "\\n");
  appendFileSync(marker, "port-census:" + JSON.stringify(listeningPorts) + "\\n");
  if (live.daemonProcesses !== 1 || live.routes !== 2 || live.locations !== 2) {
    throw new Error("unexpected live topology: " + JSON.stringify(live));
  }
  if (liveHealth.listenPorts !== 0 || listeningPorts.length !== 0) {
    throw new Error(
      "V2 started a private listening socket: " +
      JSON.stringify({ health: liveHealth, ports: listeningPorts }),
    );
  }
})).pipe(Effect.provide(Config.testLayer()), Effect.provide(ManagedPolicy.layer)));
if (first.rpcDisposals() !== 1 || second.rpcDisposals() !== 1) {
  throw new Error("Location RPC registrations were not supervisor-scoped");
}
const reloaded = locationContext("location-reload");
await Effect.runPromise(Effect.scoped(Effect.gen(function* () {
  yield* loaded.effect(reloaded.context);
  const outline = reloaded.tools.find((tool) => tool.name === "aft_outline");
  if (!outline) throw new Error("reloaded V2 effect did not register aft_outline");
  if (outline.options?.codemode !== false) {
    throw new Error("reloaded V2 effect did not disable CodeMode for aft_outline");
  }
  yield* outline.execute(
    { target: directory },
    {
      sessionID: "lifecycle-reload",
      messageID: "message-reload",
      id: "outline-reload",
      agent: "load-matrix",
      progress: () => Effect.succeed(undefined),
    },
  );
  const rpc = reloaded.rpcRegistrations.find(({ definition }) => definition.id === "aft");
  if (!rpc) throw new Error("reloaded Location did not re-register AftRpc");
  const status = yield* rpc.handlers.getStatus({ sessionID: "lifecycle-reload" });
  if (status.success === false || status.session?.id !== "lifecycle-reload") {
    throw new Error("reloaded AftRpc.getStatus did not round-trip: " + JSON.stringify(status));
  }
  yield* rpc.registration.events.emit(
    "indexProgress",
    { index: "search", status: "ready", sessionID: "lifecycle-reload" },
  );
  if (!reloaded.rpcEvents.some(({ name }) => name === "indexProgress")) {
    throw new Error("reloaded Location did not deliver the index-progress event");
  }
  appendFileSync(marker, "rpc-reload-event:indexProgress\\n");

  const executionContext = {
    sessionID: "lifecycle-reload",
    messageID: "message-bash-abort",
    agent: "load-matrix",
    id: "bash-abort",
    progress: () => Effect.succeed(undefined),
  };
  // OpenCode 2 registers AFT's bash under the host's own name, \`shell\`.
  const bash = reloaded.tools.find((tool) => tool.name === "shell");
  if (!bash) throw new Error("enabled V2 effect did not register AFT's bash as shell");
  const abortExit = yield* Effect.exit(
    bash.execute({ command: "sleep 30", description: "cancellation probe" }, executionContext),
  );
  appendFileSync(marker, "bash-abort-exit:" + JSON.stringify(abortExit) + "\\n");
  if (!Exit.isFailure(abortExit)) {
    throw new Error("GA bash permission refusal unexpectedly started a process: " + JSON.stringify(abortExit));
  }

  const storageDir = process.env.AFT_STORAGE_DIR;
  if (!storageDir) throw new Error("the lifecycle probe has no isolated AFT_STORAGE_DIR");
  const runRoot = realpathSync(dirname(marker));
  const resolvedStorageDir = realpathSync(storageDir);
  const storageRelativeToRun = relative(runRoot, resolvedStorageDir);
  if (
    storageRelativeToRun === "" ||
    storageRelativeToRun === ".." ||
    storageRelativeToRun.startsWith(".." + sep) ||
    isAbsolute(storageRelativeToRun)
  ) {
    throw new Error(
      "the lifecycle probe resolved AFT storage outside its temporary run root: " +
        resolvedStorageDir,
    );
  }
  const database = new DatabaseSync(resolve(resolvedStorageDir, "aft.db"), { readOnly: true });
  const abortQuery = database.prepare(
    "SELECT task_id, status, metadata FROM bash_tasks " +
      "WHERE harness = ? AND session_id = ? ORDER BY started_at DESC LIMIT 1",
  );
  const persisted = abortQuery.get("opencode", executionContext.sessionID);
  database.close();
  if (persisted !== undefined) {
    throw new Error("GA permission refusal unexpectedly persisted a bash task: " + JSON.stringify(persisted));
  }
  appendFileSync(
    marker,
    "abort-path:rule_denied:refused_before_process\\n",
  );
  appendFileSync(
    marker,
    "idle-wake:rule_denied:refused_before_background_start\\n",
  );

  const topology = getBridgeLifecycleTopology();
  appendFileSync(marker, "topology-reload:" + JSON.stringify(topology) + "\\n");
  if (topology.daemonProcesses !== 1 || topology.routes !== 1 || topology.locations !== 1) {
    throw new Error("unexpected reload topology: " + JSON.stringify(topology));
  }
})).pipe(Effect.provide(Config.testLayer()), Effect.provide(ManagedPolicy.layer)));
if (reloaded.rpcDisposals() !== 1) {
  throw new Error("reloaded RPC registration was not disposed");
}
const settled = await sampleBridgeLifecycleCensus();
appendFileSync(marker, "health-settled:" + JSON.stringify(settled) + "\\n");
if (Object.values(settled).some((count) => count !== 0)) {
  throw new Error("Location lifecycle leak after 2s settle: " + JSON.stringify(settled));
}
console.log("[load-matrix-host:v2-lifecycle] resolvedEntry=" + entrypoints.server + " features=" + JSON.stringify(loaded.features));
`,
  );
  return probe;
}

/**
 * Drive a real "ask" rule against a running OpenCode service.
 *
 * The sibling lifecycle probe runs with no service, so the only thing it can
 * observe about an ask is the refusal. This one starts the host's own
 * background service, creates a session on it carrying the same ruleset AFT
 * reads, and then calls a gated tool: the request AFT raises has to appear in
 * the host's own `permission.list`, answering it with `reply` has to let the
 * tool finish, and a call the rules allow has to raise nothing at all.
 */
async function writeV2PromptProbe(hostRoot: string): Promise<string> {
  const probe = join(hostRoot, "core-loader-prompt.mjs");
  await writeFile(
    probe,
    `
import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { Effect } from "effect";
import { Config } from "@opencode/core/config";
import * as ManagedPolicy from "@opencode/core/managed-policy";
import { PluginModule } from "@opencode/core/plugin/module";
import { Watcher } from "@opencode/core/filesystem/watcher";
import { Npm } from "@opencode/util/npm";
import { OpenCode } from "@opencode/client";
import { discover, ensure, headers, stop } from "@opencode/client/service";

const packageRoot = process.argv[2];
const directory = process.argv[3];
const hostBinary = process.argv[4];
const marker = process.env.AFT_LOAD_MATRIX_MARKER;
const record = (line) => appendFileSync(marker, line + "\\n");
const pause = (ms) => new Promise((settle) => setTimeout(settle, ms));

// One ruleset for both evaluations. AFT reads it from the agent domain and the
// session carries it on the service, so the plugin and the host agree about
// which of these two reads needs a prompt.
const rules = [
  { action: "*", resource: "*", effect: "allow" },
  { action: "read", resource: "*.env", effect: "ask" },
];

const installed = {
  directory: packageRoot,
  name: ${JSON.stringify(packageName)},
  version: ${JSON.stringify(v2Version)},
  revision: "prompt-matrix",
};
const npm = {
  add: () => Effect.succeed(installed),
  resolve: () => Effect.succeed(installed),
  check: () => Effect.succeed(true),
  update: () => Effect.succeed(installed),
  which: () => Effect.succeed(undefined),
};
const { load } = await Effect.runPromise(
  Effect.scoped(PluginModule.make()).pipe(
    Effect.provide(Watcher.testLayer),
    Effect.provide(Config.testLayer()),
    Effect.provide(ManagedPolicy.layer),
  ),
);
const loaded = await Effect.runPromise(
  load({ type: "add", target: ${JSON.stringify(packageName)}, options: {} }, { install: false })
    .pipe(
      Effect.provideService(Npm.Service, npm),
      Effect.provide(Config.testLayer()),
      Effect.provide(ManagedPolicy.layer),
    ),
);
if (loaded.pending) throw new Error("host loader returned pending");

await ensure({ command: [hostBinary, "serve", "--service"] });
try {
  const endpoint = await discover();
  if (!endpoint) throw new Error("the probe could not reach the service it just started");
  const control = OpenCode.make({ baseUrl: endpoint.url, headers: headers(endpoint) });
  // Loading the location first is what makes the host's agents and config
  // available. A permission evaluated before that lands on an empty ruleset
  // and comes back denied for reasons that have nothing to do with the rules.
  await control.location.get({ location: { directory } });
  await control.agent.list({ location: { directory } });
  const session = await control.session.create({
    title: "load-matrix-prompt",
    location: { directory },
    permissions: rules,
  });
  record("service-session:" + session.id);

  const tools = [];
  let finishPermissionAssertion;
  const permissionAssertion = new Promise((resolve) => {
    finishPermissionAssertion = resolve;
  });
  const context = {
    location: {
      directory,
      project: { id: "prompt-matrix", directory, canonical: directory },
    },
    rpc: {
      register: () =>
        Effect.sync(() => ({
          events: { emit: () => Effect.void },
          dispose: Effect.void,
        })),
    },
    permission: {
      hook: () => Effect.succeed({ dispose: Effect.void }),
      list: () => Effect.succeed([]),
      get: () => Effect.succeed(undefined),
      reply: () => Effect.void,
      rules: () => Effect.void,
      assert: (input) =>
        Effect.promise(async () => {
          const created = await control.permission.create({
            sessionID: input.sessionID,
            ...(input.agent === undefined ? {} : { agent: input.agent }),
            action: input.action,
            resources: input.resources,
            save: input.save,
            metadata: input.metadata,
            source: input.source,
          });
          if (created.effect === "deny") throw new Error("the host denied the assertion");
          if (created.effect === "ask") await permissionAssertion;
        }),
    },
    tool: {
      transform: (register) =>
        Effect.sync(() => register({ add: (tool) => tools.push(tool), remove: () => {} })),
    },
    agent: {
      get: () => Effect.sync(() => ({ location: { directory }, data: { permissions: rules } })),
    },
    session: {
      get: (input) => Effect.sync(() => ({ id: input.sessionID, agent: "load-matrix" })),
      prompt: (input) => Effect.sync(() => ({ id: "wake-" + input.sessionID })),
      synthetic: (input) => Effect.sync(() => ({ id: "status-" + input.sessionID })),
    },
  };

  await Effect.runPromise(Effect.scoped(Effect.gen(function* () {
    yield* loaded.effect(context);
    const read = tools.find((tool) => tool.name === "read");
    if (!read) throw new Error("enabled V2 effect did not register read");

    const ordinaryPath = resolve(directory, "prompt-ordinary.ts");
    const secretPath = resolve(directory, "prompt-secret.env");
    writeFileSync(ordinaryPath, "ordinary\\n");
    writeFileSync(secretPath, "TOKEN=prompted\\n");
    const callContext = (id) => ({
      sessionID: session.id,
      messageID: "prompt-message",
      agent: "load-matrix",
      id,
      progress: () => Effect.succeed(undefined),
    });
    const raisedRequests = () =>
      Effect.promise(() => control.permission.list({ sessionID: session.id }));

    const ordinary = yield* read.execute({ path: ordinaryPath }, callContext("prompt-allowed"));
    if (!String(ordinary.content).includes("ordinary")) {
      throw new Error("GA allowed read was not served: " + JSON.stringify(ordinary));
    }
    const afterAllowed = yield* raisedRequests();
    if (afterAllowed.length !== 0) {
      throw new Error("an allowed read raised a prompt: " + JSON.stringify(afterAllowed));
    }
    record("prompt-allowed-silently:read");

    // The gated call is started but not awaited: its own completion is what the
    // reply below unblocks. \`settled\` also lets the poll stop immediately when
    // the call fails instead of waiting out the deadline.
    const pending = Effect.runPromise(read.execute({ path: secretPath }, callContext("prompt-call")));
    let settled;
    pending.then(
      () => { settled = { completed: true }; },
      (error) => { settled = { failed: String(error?.message ?? error) }; },
    );

    let raised;
    for (let attempt = 0; attempt < 100 && !raised && !settled; attempt += 1) {
      const requests = yield* raisedRequests();
      raised = requests.find((request) => request.source?.id === "prompt-call");
      if (!raised) yield* Effect.promise(() => pause(100));
    }
    if (!raised) {
      record("prompt-missing:" + JSON.stringify(settled ?? "no request within 10s"));
      throw new Error("no permission request reached the host");
    }
    record(
      "prompt-raised:" + raised.action + ":" + raised.resources.join(",") + ":" + raised.source.id,
    );

    yield* Effect.promise(() =>
      control.permission.reply({
        sessionID: session.id,
        requestID: raised.id,
        decision: "once",
      }),
    );
    finishPermissionAssertion();
    const secret = yield* Effect.promise(() => pending);
    if (!String(secret.content).includes("TOKEN=prompted")) {
      throw new Error("the answered read did not return the file: " + JSON.stringify(secret));
    }
    if (readFileSync(secretPath, "utf8") !== "TOKEN=prompted\\n") {
      throw new Error("the prompted read changed the file it read");
    }
    record("prompt-answered:once:read-completed");
  })).pipe(Effect.provide(Config.testLayer()), Effect.provide(ManagedPolicy.layer)));
} finally {
  await stop().catch((error) => record("service-stop-failed:" + String(error)));
}
console.log("[load-matrix-host:v2-prompt] prompt round trip completed");
`,
  );
  return probe;
}

beforeAll(async () => {
  modernV1 = (await readFile(join(repoRoot, ".github/opencode-version.txt"), "utf8")).trim();
  if (!modernV1) throw new Error(".github/opencode-version.txt is empty");

  await mkdir(suiteTempParent, { recursive: true });
  tempRoot = await mkdtemp(join(suiteTempParent, "load-matrix-"));
  run("bun", ["run", "build"], join(repoRoot, "packages/aft-bridge"));
  run("bun", ["run", "build"], pluginRoot);
  const packedBridge = run(
    "npm",
    ["pack", "--json", "--pack-destination", tempRoot],
    join(repoRoot, "packages/aft-bridge"),
  );
  bridgeTarball = join(tempRoot, packedFilename(packedBridge.stdout));
  const packed = run("npm", ["pack", "--json", "--pack-destination", tempRoot], pluginRoot);
  tarball = join(tempRoot, packedFilename(packed.stdout));
  packedRoot = join(tempRoot, "packed", "package");
  await mkdir(dirname(packedRoot), { recursive: true });
  run("tar", ["-xzf", tarball, "-C", dirname(packedRoot)], tempRoot);
  await ensureHostInstalls();
  operatorBefore = await snapshotOperatorState(!allowLiveOperatorWrites);
}, 300_000);

afterAll(async () => {
  await subcRig?.cleanup();
  if (tempRoot) await rm(tempRoot, { recursive: true, force: true });
}, 30_000);

describe("packed module shapes", () => {
  test("root, server, and tui expose the governed shapes", async () => {
    const manifest = JSON.parse(await readFile(join(packedRoot, "package.json"), "utf8"));
    const rootSource = await readFile(join(packedRoot, manifest.exports["."].import), "utf8");
    const serverBuiltSource = await readFile(
      join(packedRoot, manifest.exports["./server"].import),
      "utf8",
    );
    const serverSource = await readFile(join(packedRoot, "src/entry/server.mjs"), "utf8");
    const tuiSource = await readFile(join(packedRoot, "src/entry/tui.mjs"), "utf8");

    expect(moduleExportNames(rootSource, "dist/index.js")).toEqual(["default"]);
    expect(moduleExportNames(serverBuiltSource, "dist/entry/server.js")).toEqual(["default"]);
    expect(moduleExportNames(serverSource, "src/entry/server.mjs")).toEqual(["default"]);
    expect(moduleExportNames(tuiSource, "src/entry/tui.mjs")).toEqual(["default"]);
    expect(defaultObjectKeys(serverSource, "src/entry/server.mjs")).toEqual([
      "effect",
      "id",
      "server",
    ]);
    expect(defaultObjectKeys(tuiSource, "src/entry/tui.mjs")).toEqual(["id", "setup", "tui"]);
  });

  test("packed manifest retains discovery and all public subpaths", async () => {
    const manifest = JSON.parse(await readFile(join(packedRoot, "package.json"), "utf8"));
    const source = JSON.parse(await readFile(join(pluginRoot, "package.json"), "utf8"));
    expect(manifest["oc-plugin"]).toBeUndefined();
    expect(Object.keys(manifest.exports).sort()).toEqual([".", "./server", "./tui"]);
    expect(manifest.dependencies.effect).toBe(source.dependencies.effect);
    expect(manifest.peerDependencies["@opencode-ai/plugin"]).toBe(">=0.0.0-beta-0");
    // Compare against the source manifest so this packing check does not
    // duplicate the peer dependency version.
    expect(manifest.peerDependencies["@opencode/plugin"]).toBe(
      source.peerDependencies["@opencode/plugin"],
    );
    expect(manifest.peerDependencies["@opencode/plugin"]).toMatch(/^\^?\d+\.\d+\.\d+$/);
  });

  test("operator canary detects same-size byte changes", async () => {
    const canary = join(tempRoot, "canary-proof.txt");
    await writeFile(canary, "before");
    const before = await snapshotPath(canary);
    await writeFile(canary, "after!");
    const after = await snapshotPath(canary);

    expect(before.size).toBe(after.size);
    expect(before.sha256).not.toBe(after.sha256);
  });

  test("modern V1 version is sourced only from the repository pin", async () => {
    const pinnedVersion = (
      await readFile(join(repoRoot, ".github/opencode-version.txt"), "utf8")
    ).trim();
    expect(pinnedVersion).toMatch(
      /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/,
    );
    expect(modernV1).toBe(pinnedVersion);

    const files = await fixtureFiles(join(pluginRoot, "test"));
    const literals: string[] = [];
    for (const path of files) {
      // Prose is exempt. The guard exists so nothing the harness LOADS carries
      // a second copy of the pin that can drift from the repository's one
      // source; a written record cites versions as evidence — which upstream
      // issue named which build — and stripping those would destroy the
      // finding rather than protect it.
      if (path.endsWith(".md")) continue;
      const text = await readFile(path, "utf8");
      if (text.split(/[^0-9A-Za-z.+-]+/).includes(pinnedVersion)) {
        literals.push(path);
      }
    }
    expect(literals).toEqual([]);
  });
});

describe.serial("real host load matrix", () => {
  test("matrix hosts install the bridge packed from this checkout", async () => {
    const installs = await ensureHostInstalls();
    for (const hostRoot of [installs.v1, installs.v2]) {
      const hostManifest = JSON.parse(await readFile(join(hostRoot, "package.json"), "utf8"));
      expect(hostManifest.dependencies["@cortexkit/aft-bridge"]).toBe(`file:${bridgeTarball}`);
      const installedBridge = JSON.parse(
        await readFile(
          join(hostRoot, "node_modules", "@cortexkit", "aft-bridge", "package.json"),
          "utf8",
        ),
      );
      const workspaceBridge = JSON.parse(
        await readFile(join(repoRoot, "packages/aft-bridge/package.json"), "utf8"),
      );
      expect(installedBridge.version).toBe(workspaceBridge.version);
    }
  }, 240_000);

  test("packed installs have no peer warning under modern V1 and the GA host", async () => {
    const installs = await ensureHostInstalls();
    expect(installs.v1Output).not.toContain("ERESOLVE");
    expect(installs.v2Output).not.toContain("ERESOLVE");
    expect(existsSync(v1Binary(installs.v1))).toBe(true);
    expect(
      existsSync(
        join(installs.v2, "node_modules", "@opencode", "core", "dist", "plugin", "module.js"),
      ),
    ).toBe(true);
  }, 240_000);

  test("modern V1 host selects ./server and ignores effect and setup", async () => {
    const { v1 } = await ensureHostInstalls();
    const isolation = await makeIsolation("v1-server");
    const packageRoot = await copyInstalledPlugin(v1, "v1-server");
    const marker = join(isolation.root, "entry.log");
    const manifestPath = join(packageRoot, "package.json");
    const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
    manifest.exports["./server"].import = "./load-matrix-server.mjs";
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
    await writeFile(
      join(packageRoot, "load-matrix-server.mjs"),
      `
import { appendFileSync } from "node:fs";
import original from "./dist/entry/server.js";
appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "resolvedEntry=./server\\n");
console.error("[load-matrix-host:v1] resolvedEntry=./server");
export default {
  ...original,
  effect: (...args) => {
    appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "effect-called\\n");
    return original.effect(...args);
  },
  setup: async () => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "setup-called\\n"),
};
`,
    );
    await writeFile(
      join(packageRoot, "dist", "index.js"),
      `throw new Error("ROOT_ENTRY_SELECTED");\nexport default async function rootTrap() {}\n`,
    );
    isolation.env.AFT_LOAD_MATRIX_MARKER = marker;
    // Deliberately use retired enabled:false: 0.59 rejects the config before this loader probe can start AFT.
    await writeV1Configs(isolation, [packageRoot], { enabled: false });

    const result = await withOperatorCanary("v1-server", () => runV1ConfigHost(v1, isolation));
    const transcript = `${result.stdout}\n${result.stderr}`;
    const events = await readFile(marker, "utf8");
    console.log(
      `[v1-host-transcript]\n${transcript
        .split(/\r?\n/)
        .filter((line) => line.includes("load-matrix-host") || line.includes("AFT disabled"))
        .join("\n")}`,
    );
    expect(transcript).toContain("[load-matrix-host:v1] resolvedEntry=./server");
    expect(transcript).not.toContain("ROOT_ENTRY_SELECTED");
    const serverResolutions = events.match(/resolvedEntry=\.\/server/g) ?? [];
    expect(serverResolutions.length).toBeGreaterThan(0);
    expect(events).not.toContain("effect-called");
    expect(events).not.toContain("setup-called");
  }, 120_000);

  test("modern V1 host loads ./tui while ignoring its setup key", async () => {
    const { v1 } = await ensureHostInstalls();
    const isolation = await makeIsolation("v1-tui");
    const packageRoot = await copyInstalledPlugin(v1, "v1-tui");
    const marker = join(isolation.root, "tui-entry.log");
    const manifestPath = join(packageRoot, "package.json");
    const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
    manifest.exports["./tui"].import = "./load-matrix-tui.mjs";
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
    await writeFile(
      join(packageRoot, "load-matrix-tui.mjs"),
      `
import { appendFileSync } from "node:fs";
import original from "./src/entry/tui.mjs";
export default {
  ...original,
  tui: async (...args) => {
    appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "resolvedEntry=./tui\\ntui-called\\n");
    console.error("[load-matrix-host:v1-tui] resolvedEntry=./tui selected=tui");
    return original.tui(...args);
  },
  setup: async () => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "setup-called\\n"),
};
`,
    );
    isolation.env.AFT_LOAD_MATRIX_MARKER = marker;
    // Deliberately use retired enabled:false: 0.59 rejects the config before this loader probe can start AFT.
    await writeV1Configs(isolation, [packageRoot], { enabled: false }, true);

    await withOperatorCanary("v1-tui", () =>
      runUntilMarker(v1Binary(v1), [], isolation.project, isolation.env, marker, 30_000),
    );
    const events = existsSync(marker) ? await readFile(marker, "utf8") : "";
    console.log(`[v1-tui-host-transcript]\n${events.trim()}`);
    expect(events).toContain("resolvedEntry=./tui\n");
    expect(events).toContain("tui-called\n");
    expect(events).not.toContain("setup-called");
  }, 60_000);

  for (const runtime of ["bun", "node"] as const) {
    test(`V2 ${runtime} host loader selects effect before setup and runs it once`, async () => {
      const { v2 } = await ensureHostInstalls();
      const packageRoot = await copyInstalledPlugin(v2, `v2-${runtime}`);
      const isolation = await makeIsolation(`v2-${runtime}`);
      const marker = join(isolation.root, "entry.log");
      // Deliberately use retired enabled:false: 0.59 rejects the config before this loader probe can start AFT.
      await writeAftConfig(isolation, { enabled: false });
      const manifestPath = join(packageRoot, "package.json");
      const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
      manifest.exports["./server"].import = "./load-matrix-server.mjs";
      await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
      await writeFile(
        join(packageRoot, "load-matrix-server.mjs"),
        `
import { appendFileSync } from "node:fs";
import { Effect } from "effect";
import original from "./dist/entry/server.js";
const effect = (context) => Effect.gen(function* () {
  yield* Effect.sync(() => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "effect-called\\n"));
  yield* original.effect(context);
});
const setup = async () => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "setup-called\\n");
export default { id: original.id, effect, setup };
`,
      );
      const probe = await writeV2CoreProbe(v2, "load");
      const result = await withOperatorCanary(`v2-${runtime}`, () =>
        run(runtime, [probe, packageRoot, isolation.project], v2, {
          env: { ...isolation.env, AFT_LOAD_MATRIX_MARKER: marker },
        }),
      );
      const transcript = `${result.stdout}\n${result.stderr}`;
      console.log(`[v2-${runtime}-host-transcript]\n${transcript}`);
      expect(transcript).toContain('selected=effect features={"tui":true}');
      expect(transcript).toContain("load-matrix-server.mjs");
      expect(await readFile(marker, "utf8")).toBe("effect-called\n");
      const resolveArgs =
        runtime === "node"
          ? ["--input-type=module", "-e", 'console.log(import.meta.resolve("effect"))']
          : ["-e", 'console.log(import.meta.resolve("effect"))'];
      const effectPath = run(runtime, resolveArgs, v2, { env: isolation.env }).stdout.trim();
      expect(effectPath).toContain(v2);
      expect(effectPath).not.toContain("$bunfs");
    }, 120_000);
  }

  test("enabled V2 loader shares one daemon across two Locations and reloads without leaks", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-lifecycle");
    const isolation = await makeIsolation("v2-lifecycle");
    const marker = join(isolation.root, "lifecycle.log");
    const binaryPath =
      process.env.AFT_BINARY_PATH?.trim() ||
      join(repoRoot, "target", "debug", process.platform === "win32" ? "aft.exe" : "aft");
    expect(existsSync(binaryPath)).toBe(true);
    const lifecycleConfig = {
      indexes: { trigram: false, semantic: false },
      disabled_tools: [],
      bash: true,
      lsp: { auto_install: false },
    };
    await writeAftConfig(isolation, lifecycleConfig);
    // Project config cannot re-enable `aft_delete` or `aft_move`, so the probe
    // enables those tools at user tier.
    await writeUserAftConfig(isolation, lifecycleConfig);
    const manifestPath = join(packageRoot, "package.json");
    const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
    manifest.exports["./server"].import = "./load-matrix-lifecycle-server.mjs";
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
    await writeFile(
      join(packageRoot, "load-matrix-lifecycle-server.mjs"),
      `
import { appendFileSync } from "node:fs";
import { Effect } from "effect";
import original from "./dist/entry/server.js";
const effect = (context) => Effect.gen(function* () {
  yield* Effect.sync(() => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "effect-init\\n"));
  yield* Effect.addFinalizer(() =>
    Effect.sync(() => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "effect-dispose\\n")),
  );
  yield* original.effect(context);
});
export default { id: original.id, effect };
`,
    );
    const probe = await writeV2LifecycleProbe(v2);
    const result = await withOperatorCanary("v2-lifecycle", () =>
      run("node", [probe, packageRoot, isolation.project], v2, {
        env: {
          ...isolation.env,
          AFT_BINARY_PATH: binaryPath,
          AFT_LOAD_MATRIX_MARKER: marker,
        },
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-lifecycle-host-transcript]\n${transcript}`);
    expect(transcript).toContain("[load-matrix-host:v2-lifecycle]");
    const events = await readFile(marker, "utf8");
    const evidence = events.split(/\r?\n/);
    const abortEvidence = evidence.filter((line) => line.startsWith("abort-path:"));
    const wakeEvidence = evidence.filter((line) => line.startsWith("idle-wake:"));
    const permissionEvidence = evidence.filter(
      (line) =>
        line.startsWith("permission-api:") ||
        line.startsWith("permission-assert:") ||
        line.startsWith("permission-gated:") ||
        line.startsWith("permission-refusal:"),
    );
    const rpcEvidence = evidence.filter(
      (line) =>
        line.startsWith("rpc-call:") ||
        line.startsWith("rpc-reload-event:") ||
        line.startsWith("rpc-route:"),
    );
    const toolEvidence = evidence.filter((line) => line.startsWith("tools-listed:"));
    console.log(`[v2-abort-evidence]\n${abortEvidence.join("\n")}`);
    console.log(`[v2-wake-evidence]\n${wakeEvidence.join("\n")}`);
    console.log(`[v2-permission-evidence]\n${permissionEvidence.join("\n")}`);
    console.log(`[v2-rpc-evidence]\n${rpcEvidence.join("\n")}`);
    console.log(`[v2-tool-evidence]\n${toolEvidence.join("\n")}`);
    expect(abortEvidence).toEqual(["abort-path:rule_denied:refused_before_process"]);
    expect(wakeEvidence).toEqual(["idle-wake:rule_denied:refused_before_background_start"]);
    // Allowed and denied calls both consult the host; only allowed calls may
    // reach the filesystem, and host refusals remain failed calls.
    expect(permissionEvidence).toContain("permission-gated:allowed:edit,read");
    for (const id of ["edit-allowed", "read-allowed", "edit-denied", "delete-denied", "read-ask"]) {
      expect(permissionEvidence).toContain(`permission-assert:${id}:once`);
    }
    expect(permissionEvidence).toContain(
      "permission-api:delegated:domain=permission.assert;assert=allow,deny,ask",
    );
    const refusals = permissionEvidence.filter((line) => line.startsWith("permission-refusal:"));
    expect(refusals.map((line) => line.split(":")[1]).sort()).toEqual([
      "delete-denied",
      "edit-denied",
    ]);
    expect(events).not.toContain("did not provide a permission request endpoint");
    expect(events).not.toContain("no way to open a permission prompt");
    expect(events).not.toContain('permission-refusal:edit-denied:{"success"');
    expect(rpcEvidence.filter((line) => line.startsWith("rpc-call:"))).toHaveLength(2);
    expect(rpcEvidence).toContain(
      "rpc-route:context.rpc.register;features.rpc=false;export.rpc=absent",
    );
    expect(rpcEvidence).toContain("rpc-reload-event:indexProgress");
    expect(toolEvidence).toHaveLength(2);
    expect(events.match(/effect-init/g)).toHaveLength(3);
    expect(events.match(/effect-dispose/g)).toHaveLength(3);
    expect(transcript).toContain('features={"tui":true}');
    expect(events).toContain("tools-listed:0:");
    expect(events).toContain("aft_outline");
    expect(events).toContain(
      'topology-reload:{"daemonProcesses":1,"routes":1,"subcClients":0,"locations":1}',
    );
    const liveHealthLine = events.split(/\r?\n/).find((line) => line.startsWith("health-live:"));
    expect(liveHealthLine).toBeDefined();
    if (!liveHealthLine) throw new Error("load matrix did not record live health");
    const liveHealth = JSON.parse(liveHealthLine.slice("health-live:".length));
    expect(liveHealth.listenPorts).toBe(0);
    expect(events).toContain("port-census:[]");
    expect(events).toContain("rpc-call:0:lifecycle-0");
    expect(events).toContain("rpc-call:1:lifecycle-1");
    expect(events).toContain("rpc-reload-event:indexProgress");
    expect(events).toContain('bash-abort-exit:{"_id":"Exit","_tag":"Failure"');
    expect(events).not.toContain("bash-abort-row:");
    expect(events).not.toContain("background-start:");
    expect(events).not.toContain("session-prompt:");
    expect(events).toContain(
      'health-settled:{"watchers":0,"listenPorts":0,"routes":0,"lspChildren":0,"daemonProcesses":0}',
    );
    expect(events).not.toContain("permissions:");
  }, 180_000);

  test("GA host raises a real prompt for an ask rule and the tool completes once answered", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-permission-prompt");
    const isolation = await makeIsolation("v2-permission-prompt");
    const marker = join(isolation.root, "prompt.log");
    const binaryPath =
      process.env.AFT_BINARY_PATH?.trim() ||
      join(repoRoot, "target", "debug", process.platform === "win32" ? "aft.exe" : "aft");
    expect(existsSync(binaryPath)).toBe(true);
    // The service this row starts is found by the port in the isolated config
    // root, which is the only thing keeping it off the operator's own editor:
    // `discover()` locates a service by that registration, so an unisolated run
    // would hand the plugin the operator's process. The plugin list is empty
    // because the probe loads AFT itself; the service must not load it again.
    await writeV2HostConfig(isolation, [], {
      indexes: { trigram: false, semantic: false },
      disabled_tools: [],
      bash: true,
      lsp: { auto_install: false },
    });
    const probe = await writeV2PromptProbe(v2);

    const result = await withOperatorCanary("v2-permission-prompt", () =>
      run("node", [probe, packageRoot, isolation.project, v2Binary(v2)], v2, {
        env: {
          ...isolation.env,
          AFT_BINARY_PATH: binaryPath,
          AFT_LOAD_MATRIX_MARKER: marker,
        },
        // A probe that cannot raise the prompt still has to report through the
        // marker below, so its exit status is not what decides this row.
        allowFailure: true,
        timeoutMs: 240_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-prompt-host-transcript]\n${transcript}`);
    const events = existsSync(marker) ? await readFile(marker, "utf8") : "";
    const promptEvidence = events
      .split(/\r?\n/)
      .filter((line) => line.startsWith("prompt-") || line.startsWith("service-"));
    console.log(`[v2-prompt-evidence]\n${promptEvidence.join("\n")}`);

    // A read the rules allow must still go straight through.
    expect(promptEvidence).toContain("prompt-allowed-silently:read");
    // The prompt itself: raised by AFT, seen in the host's own request list,
    // and answered there. The resource is matched loosely at the front because
    // a read states its path relative to the project root only when the two
    // spellings of that root agree through symlinks.
    const raisedLine = promptEvidence.find((line) => line.startsWith("prompt-raised:"));
    expect(raisedLine).toBeDefined();
    expect(raisedLine).toMatch(/^prompt-raised:read:.*prompt-secret\.env:prompt-call$/);
    expect(promptEvidence).toContain("prompt-answered:once:read-completed");
    expect(promptEvidence.filter((line) => line.startsWith("prompt-missing:"))).toEqual([]);
    expect(transcript).toContain("[load-matrix-host:v2-prompt]");
    expect(result.status).toBe(0);
  }, 300_000);

  test("GA host relative reads follow a session moved to another repository", async () => {
    const { v2 } = await ensureHostInstalls();
    const liveDbBefore = await snapshotPath(operatorDb, false);
    const result = await withOperatorCanary("v2-session-move", () =>
      run("bun", ["test", "src/__tests__/e2e/v2-session-move.test.ts"], pluginRoot, {
        env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
        timeoutMs: 210_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-session-move-host-transcript]\n${transcript}`);
    expect(transcript).toContain("1 pass");
    expect(transcript).toContain("0 fail");
    expect(result.status).toBe(0);
    expect(await snapshotPath(operatorDb, false)).toEqual(liveDbBefore);
  }, 240_000);

  test("GA host admits background completions as synthetic steering input", async () => {
    const { v2 } = await ensureHostInstalls();
    const result = await withOperatorCanary("v2-synthetic-completion", () =>
      run("bun", ["test", "src/__tests__/e2e/v2-synthetic-completion.test.ts"], pluginRoot, {
        env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
        timeoutMs: 120_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-synthetic-completion-host-transcript]\n${transcript}`);
    expect(transcript).toContain("1 pass");
    expect(transcript).toContain("0 fail");
    expect(result.status).toBe(0);
  }, 150_000);

  test("GA host detaches a waiting command call when a background completion arrives", async () => {
    const { v2 } = await ensureHostInstalls();
    const result = await withOperatorCanary("v2-completion-detach", () =>
      run("bun", ["test", "src/__tests__/e2e/v2-completion-detach.test.ts"], pluginRoot, {
        env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
        timeoutMs: 150_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-completion-detach-host-transcript]\n${transcript}`);
    expect(transcript).toContain("1 pass");
    expect(transcript).toContain("0 fail");
    expect(result.status).toBe(0);
  }, 180_000);

  test("GA host offers AFT's shell and patch, runs shell through AFT and files it under shell", async () => {
    const { v2 } = await ensureHostInstalls();
    const result = await withOperatorCanary("v2-host-tool-names", () =>
      run("bun", ["test", "src/__tests__/e2e/v2-host-tool-names.test.ts"], pluginRoot, {
        env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
        timeoutMs: 270_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-host-tool-names-host-transcript]\n${transcript}`);
    expect(transcript).toContain("1 pass");
    expect(transcript).toContain("0 fail");
    expect(result.status).toBe(0);
  }, 300_000);

  test.skipIf(process.platform === "win32")(
    "GA host lists, refreshes and stops AFT background tasks",
    async () => {
      const { v2 } = await ensureHostInstalls();
      const result = await withOperatorCanary("v2-background-tasks", () =>
        run("bun", ["test", "src/__tests__/e2e/v2-background-tasks.test.ts"], pluginRoot, {
          env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
          timeoutMs: 120_000,
        }),
      );
      const transcript = `${result.stdout}\n${result.stderr}`;
      console.log(`[v2-background-tasks-host-transcript]\n${transcript}`);
      expect(transcript).toContain("1 pass");
      expect(transcript).toContain("0 fail");
      expect(result.status).toBe(0);
    },
    150_000,
  );

  // The subc daemon serves every head bound to a project from one AFT module,
  // so this row binds an OpenCode 1-style head beside the GA host's session on
  // one root and checks each keeps its own tool names. The e2e test starts its
  // own isolated daemon; beta-pin-gate supplies the pinned wire-v2 binary via
  // SUBC_CORE_BIN so this row exercises the daemon instead of skipping it.
  test("GA host on the subc daemon keeps its tool names beside an OpenCode 1 head", async () => {
    const { v2 } = await ensureHostInstalls();
    const result = await withOperatorCanary("v2-subc-tool-names", () =>
      run("bun", ["test", "src/__tests__/e2e/v2-subc-tool-names.test.ts"], pluginRoot, {
        env: { ...process.env, AFT_V2_HOST_BINARY: v2Binary(v2) },
        timeoutMs: 270_000,
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-subc-tool-names-host-transcript]\n${transcript}`);
    expect(transcript).toContain("1 pass");
    expect(transcript).toContain("0 fail");
    expect(result.status).toBe(0);
  }, 300_000);

  test("GA TUI host mounts the sidebar and its status command without a keymap error", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-tui-keymap");
    await writeFile(join(packageRoot, "tui.js"), v2TuiObserverEntry);

    const { transcript, events } = await runV2TuiHost({
      label: "v2-tui-keymap",
      packageRoot,
    });

    // The host reports a throwing setup as a failed plugin operation and puts
    // the message on a toast; both AFT's own registration and every later
    // registration in the same setup are lost with it.
    expect(transcript).not.toContain("Keymap.Provider is missing");
    expect(transcript).not.toMatch(/message="plugin operation failed"[^\n]*plugin=aft-opencode/);

    expect(events).toContain("tui-setup-start\n");
    expect(events).toContain("tui-setup-complete\n");
    // The status command is owned by the component rendered into `app`, so a
    // completed render of that slot is what proves `keymap.layer` succeeded
    // where the host allows it.
    expect(events).toContain("slot-rendered:app\n");
    expect(events).not.toContain("slot-render-failed:");
  }, 240_000);

  // How many reconciliations the TUI runs before AFT reaches it depends only
  // on how quickly the background service loads AFT (see
  // `ServicePluginVerdict`). This row makes that load slow on purpose, so the
  // TUI's first reconciliations all run without AFT, and checks that the run
  // still waits for AFT's TUI to mount rather than reading those passes as a
  // host that skipped it.
  test("GA TUI host mounts the sidebar when the service lists AFT after the TUI's first reconciliations", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-tui-late-service");
    await writeFile(join(packageRoot, "tui.js"), v2TuiObserverEntry);
    // The service loads this file as the plugin's server entry. Its top-level
    // await holds the module's evaluation, and so the service's load of AFT,
    // for the delay; the TUI starts reconciling well inside it.
    await writeFile(
      join(packageRoot, "server.js"),
      [
        `await new Promise((resolve) => setTimeout(resolve, ${lateServiceLoadMs}));`,
        'export * from "./dist/entry/server.js";',
        'export { default } from "./dist/entry/server.js";',
        "",
      ].join("\n"),
    );

    const { transcript, events, servicePlugin } = await runV2TuiHost({
      label: "v2-tui-late-service",
      packageRoot,
    });

    expect(describeServicePlugin(servicePlugin)).toMatch(/ as active, with features \S*tui/);
    // The delay has to have kept AFT out of the TUI's first three
    // reconciliations, the passes a stop condition that counts reconciliations
    // would end on; otherwise this row did not exercise a late arrival at all.
    const firstRead = transcript
      .split(/\r?\n/)
      .find((line) => line.includes("stage=read") && line.includes(`target=${packageRoot} `));
    expect(firstRead).toBeDefined();
    expect(Number(firstRead?.match(/\breconciliation=(\d+)\b/)?.[1])).toBeGreaterThan(3);

    expect(transcript).not.toMatch(/message="plugin operation failed"[^\n]*plugin=aft-opencode/);
    expect(events).toContain("tui-setup-start\n");
    expect(events).toContain("tui-setup-complete\n");
    expect(events).toContain("slot-rendered:app\n");
    expect(events).not.toContain("slot-render-failed:");
  }, 240_000);

  test("GA TUI host hands over the theme tokens the recording beside this file holds", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-theme-capture");
    await writeFile(join(packageRoot, "tui.js"), v2ThemeCaptureEntry);

    const { events } = await runV2TuiHost({
      label: "v2-theme-capture",
      packageRoot,
      ready: (observed) => observed.includes("theme-capture-final"),
      timeoutMs: 120_000,
    });

    const lines = events.split(/\r?\n/);
    expect(lines.filter((line) => line.startsWith("theme-capture-error:"))).toEqual([]);

    // The recording is pinned to the host release this matrix installs, so a
    // version bump has to re-record rather than inherit the old tokens.
    const host = lines.find((line) => line.startsWith("theme-capture-host:"));
    expect(host).toBeDefined();
    expect(JSON.parse((host ?? "").slice("theme-capture-host:".length)).version).toBe(v2Version);
    expect(recordedHostTheme.recorded.version).toBe(v2Version);

    const captured = lines.find((line) => line.startsWith("theme-capture:"));
    expect(captured).toBeDefined();
    if (!captured) throw new Error("the host recorded no theme");
    const live = JSON.parse(captured.slice("theme-capture:".length)) as Record<string, unknown>;

    // Both modes, because a theme arrives resolved for one of them and the
    // sidebar has to be legible in either.
    expect(Object.keys(live).sort()).toEqual(["dark", "light"]);
    expect(Object.keys(live.dark as object)).toEqual(recordedHostTheme.topLevelKeys);
    expect(Object.keys(live.light as object)).toEqual(recordedHostTheme.topLevelKeys);

    // The recording is what every sidebar probe below renders with. When this
    // row fails, those probes have started testing a theme no host publishes:
    // re-record the fixture from this row's output rather than adjusting the
    // probes to keep it green.
    expect(live.dark).toEqual(recordedHostTheme.modes.dark);
    expect(live.light).toEqual(recordedHostTheme.modes.light);
  }, 300_000);

  test("GA TUI host sidebar draws no line in the background colour under a light theme", async () => {
    const probe = await runV2SidebarProbe("v2-tui-light-theme", "light");

    expect(probe.errors).toEqual([]);
    // The probe hands the host a light theme, so the colour behind the panel
    // is white; a row that fails below is a row the user cannot read.
    expect(probe.background).toBe("255,255,255,255");

    const rendered = probe.rows.filter((row) => row.which === "claim");
    expect(rendered.length).toBeGreaterThan(10);

    // Read off the rendered text lines, not off the source: a line that asks
    // for no foreground at all still resolves to the renderer's default white,
    // which under this theme is exactly the background behind it.
    const unreadable = rendered
      .filter((row) => row.fg === row.background)
      .map((row) => `${row.text} (fg ${row.fg} on ${row.background})`);
    expect(unreadable).toEqual([]);
    expect(rendered.filter((row) => row.fg === "unset")).toEqual([]);
  }, 300_000);

  test("GA TUI host sidebar paints its header badge in both theme modes", async () => {
    // Two hosts, one per resolution of the recorded theme: the badge's fill is
    // the one colour in the panel that the page has to show through if it is
    // wrong, and the two modes disagree about which accent shade that is.
    const light = await runV2SidebarProbe("v2-tui-badge-light", "light");
    expect(light.errors).toEqual([]);
    expectPaintedBadge(light, "light", "v2-tui-badge-light");

    const dark = await runV2SidebarProbe("v2-tui-badge-dark", "dark");
    expect(dark.errors).toEqual([]);
    expectPaintedBadge(dark, "dark", "v2-tui-badge-dark");
  }, 600_000);

  test("GA TUI host sidebar carries the same sections as the slot-plugin sidebar", async () => {
    const probe = await runV2SidebarProbe("v2-tui-sidebar-parity", "dark");

    expect(probe.errors).toEqual([]);
    const textsOf = (which: string): string[] =>
      probe.rows.filter((row) => row.which === which).map((row) => row.text);
    const hostSidebar = textsOf("claim");
    const slotPluginSidebar = textsOf("panel");
    expect(hostSidebar.length).toBeGreaterThan(10);

    // Same payload, same lines: the two hosts may differ in how the component
    // is mounted and where its colours come from, never in what it draws.
    expect(hostSidebar).toEqual(slotPluginSidebar);

    // And neither may quietly shrink. `sidebarSections` is the expectation the
    // comparison above cannot supply, because both sidebars lose a deleted
    // section together.
    expect(sidebarSections.filter((section) => !hostSidebar.includes(section))).toEqual([]);
  }, 300_000);

  test("GA TUI host loads the registration doctor --fix writes for a V2 host", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-tui-plugins-key");
    await writeFile(join(packageRoot, "tui.js"), v2TuiObserverEntry);

    // The registration under test is produced by the CLI, not written by hand:
    // a config that only carries the V1 key is handed to the same function
    // `doctor --fix` calls, and whatever it writes for a V2 host is what this
    // host is booted on. So a CLI that writes the wrong key, or the wrong
    // entry shape, fails here rather than on a user's machine.
    const legacyPlugin = "legacy-v1-plugin";
    const config: Record<string, unknown> = { plugin: [packageRoot, legacyPlugin] };
    ensurePinnedPluginConfig(config, "0.0.0-load-matrix", (entry) => entry === packageRoot, "v2");
    const key = openCodePluginKey("v2");
    expect(key).toBe("plugins");
    expect(config[key]).toEqual([packageRoot]);
    // The migration moves the local AFT entry to the V2 `plugins` key while
    // preserving unrelated V1 entries in the legacy `plugin` key.
    expect(config.plugin).toEqual([legacyPlugin]);

    const { transcript, events } = await runV2TuiHost({
      label: "v2-tui-plugins-key",
      packageRoot,
      pluginKey: key,
    });

    expect(transcript).not.toMatch(/message="plugin operation failed"[^\n]*plugin=aft-opencode/);
    expect(transcript).toMatch(
      /message="plugin operation completed"[^\n]*stage=setup[^\n]*plugin=aft-opencode/,
    );
    expect(events).toContain("tui-setup-start\n");
    expect(events).toContain("tui-setup-complete\n");
  }, 240_000);

  test("GA TUI host loads a directory target through its root tui entrypoint", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-tui-directory");

    // The target is the package directory itself: not the package name, which
    // would resolve through the exports map, and not an entry file, which this
    // host skips outright. A directory is resolved by joining `tui` onto it, so
    // the file that has to exist is `<dir>/tui.js` in the package root. Every
    // resolution failure there is swallowed, so without that file the TUI
    // feature disappears with nothing in the log to explain it.
    const { transcript, events } = await runV2TuiHost({
      label: "v2-tui-directory",
      packageRoot,
    });

    expect(transcript).toContain(`entrypoint=${pathToFileURL(join(packageRoot, "tui.js")).href}`);
    expect(transcript).toContain(`target=${packageRoot}`);
    // Whether setup then succeeds is the sibling row's subject. This row asks
    // only whether the directory branch reached the entry at all, so it stops
    // at the host having called into it.
    expect(transcript).toMatch(
      /message="plugin operation started"[^\n]*stage=setup[^\n]*plugin=aft-opencode/,
    );
    // This row deliberately runs the shipped entry, so nothing instruments it.
    expect(events).toBe("");
  }, 240_000);

  test("GA host holds AFT's shell and patch when another plugin claimed those names first", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-tool-ownership");
    const rivalRoot = await writeV2ToolOwnershipRival(v2, "v2-tool-ownership-rival");
    const binaryPath =
      process.env.AFT_BINARY_PATH?.trim() ||
      join(repoRoot, "target", "debug", process.platform === "win32" ? "aft.exe" : "aft");
    expect(existsSync(binaryPath)).toBe(true);

    const { events } = await runV2TuiHost({
      label: "v2-tool-ownership",
      packageRoot,
      pluginsBefore: [rivalRoot],
      aftConfig: {
        indexes: { trigram: false, semantic: false },
        disabled_tools: [],
        bash: true,
        lsp: { auto_install: false },
      },
      env: { AFT_BINARY_PATH: binaryPath },
      ready: (observed) => observed.includes("ownership-census-complete"),
      timeoutMs: 240_000,
    });

    expect(events).toContain("ownership-claimed:shell,patch\n");
    expect(events).toContain("ownership-census-complete\n");

    const census = new Map<string, Set<string>>();
    for (const line of events.split(/\r?\n/)) {
      if (!line.startsWith("ownership-tool:")) continue;
      const [name, description] = line.slice("ownership-tool:".length).split("::");
      const descriptions = census.get(name) ?? new Set<string>();
      descriptions.add(description ?? "");
      census.set(name, descriptions);
    }
    const describe = (name: string): string[] => [...(census.get(name) ?? [])];
    console.log(
      `[v2-tool-ownership-census]\nshell=${JSON.stringify(describe("shell"))}\npatch=${JSON.stringify(
        describe("patch"),
      )}\nrival=${JSON.stringify(describe("aft_load_matrix_rival"))}`,
    );

    // The rival's uncontested tool is the control: it proves the rival plugin
    // registered successfully here, so its `shell` and `patch` were
    // overwritten by AFT's rather than never having been registered at all.
    expect(describe("aft_load_matrix_rival")).toEqual(["RIVAL CONTROL"]);
    expect(census.has("aft_outline")).toBe(true);

    // The answer this row exists for: when the rival plugin and the host's
    // own built-ins (this config leaves the built-in shell and patch plugins
    // on) registered `shell` and `patch` before AFT, each name holds exactly
    // one tool, and it is AFT's: its description, not the rival's or the host's.
    const shell = describe("shell");
    expect(shell).toHaveLength(1);
    expect(shell[0]).toStartWith("Execute shell commands.");
    const patch = describe("patch");
    expect(patch).toHaveLength(1);
    expect(patch[0]).toStartWith("Use the `patch` tool to edit files.");

    // AFT's OpenCode 1 names are not registered beside them.
    expect(census.has("bash")).toBe(false);
    expect(census.has("apply_patch")).toBe(false);
  }, 300_000);

  test("manifest mutation converges multiple V1 root invocations on one daemon owner", async () => {
    // This is the one row that needs a real subconscious daemon. The sibling
    // subc lanes skip their whole describe when the core binary is absent
    // (it lives in a private repository and is never on a CI runner); this
    // row records the same skip as a canary entry so the label roll-call
    // below still proves every row ran or named why it did not.
    const preparedProbe = await prepareSubcLane();
    if (preparedProbe.skipReason) {
      hostCanaries.push({
        label: "v1-root-mutation",
        before: `skipped: ${preparedProbe.skipReason}`,
        after: `skipped: ${preparedProbe.skipReason}`,
      });
      console.log(`[load-matrix] v1-root-mutation skipped: ${preparedProbe.skipReason}`);
      return;
    }
    const { v1 } = await ensureHostInstalls();
    const isolation = await makeIsolation("v1-root-mutation");
    const oldTmp = process.env.TMPDIR;
    process.env.TMPDIR = join(tempRoot, "subc-temp");
    await mkdir(process.env.TMPDIR, { recursive: true });
    try {
      const prepared = await prepareSubcLane();
      subcRig = await startSubcRig(prepared);
    } finally {
      if (oldTmp === undefined) delete process.env.TMPDIR;
      else process.env.TMPDIR = oldTmp;
    }
    const runtimeBefore = await subcRig.waitForAftModuleRuntime();
    const marker = join(isolation.root, "root-entry.log");
    const packageRoots: string[] = [];
    for (const label of ["root-a", "root-b"]) {
      const packageRoot = await copyInstalledPlugin(v1, label);
      const manifestPath = join(packageRoot, "package.json");
      const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
      delete manifest["oc-plugin"];
      delete manifest.exports["./server"];
      manifest.main = "./load-matrix-root.mjs";
      await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
      await writeFile(
        join(packageRoot, "load-matrix-root.mjs"),
        `
import { appendFileSync } from "node:fs";
import actual from "./dist/index.js";
export default async function initialize(input, options) {
  appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "root-init:${label}\\n");
  console.error("[load-matrix-host:v1-root] resolvedEntry=. init=${label}");
  const hooks = await actual(input, options);
  const dispose = hooks.dispose;
  return {
    ...hooks,
    dispose: async () => {
      appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "root-dispose:${label}\\n");
      await dispose?.();
    },
  };
}
`,
      );
      packageRoots.push(packageRoot);
    }
    isolation.env.AFT_LOAD_MATRIX_MARKER = marker;
    await writeV1Configs(isolation, packageRoots, {
      indexes: { trigram: false, semantic: false },
      disabled_tools: CANONICAL_TOOLS.filter(
        (name) => name !== "aft_outline" && name !== "aft_zoom" && name !== "aft_safety",
      ),
    });
    const userConfigDir = join(isolation.env.XDG_CONFIG_HOME ?? "", "cortexkit");
    await mkdir(userConfigDir, { recursive: true });
    await writeFile(
      join(userConfigDir, "aft.jsonc"),
      `${JSON.stringify(
        {
          subc: { connection_file: subcRig.connectionFile },
          indexes: { trigram: false, semantic: false },
          disabled_tools: CANONICAL_TOOLS.filter(
            (name) => name !== "aft_outline" && name !== "aft_zoom" && name !== "aft_safety",
          ),
          lsp: { auto_install: false },
        },
        null,
        2,
      )}\n`,
    );

    const result = await withOperatorCanary("v1-root-mutation", () =>
      runV1ConfigHost(v1, isolation),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(
      `[v1-root-host-transcript]\n${transcript
        .split(/\r?\n/)
        .filter((line) => line.includes("load-matrix-host"))
        .join("\n")}`,
    );
    const events = await readFile(marker, "utf8");
    const initCount = events.match(/root-init:/g)?.length ?? 0;
    const disposeCount = events.match(/root-dispose:/g)?.length ?? 0;
    expect(initCount).toBeGreaterThan(0);
    expect(disposeCount).toBe(initCount);
    expect(subcRig.daemonPid).toBeDefined();
    const runtimeAfter = await subcRig.aftModuleRuntime();
    expect(runtimeAfter?.pid).toBe(runtimeBefore.pid);
  }, 240_000);

  test("function-default entry is rejected by the V2 host loader before setup", async () => {
    const { v2 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v2, "v2-function-negative");
    const isolation = await makeIsolation("v2-function-negative");
    const marker = join(isolation.root, "negative.log");
    const manifestPath = join(packageRoot, "package.json");
    const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
    manifest.exports["./server"].import = "./function-default.mjs";
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
    await writeFile(
      join(packageRoot, "function-default.mjs"),
      `
import { appendFileSync } from "node:fs";
const entry = Object.assign(function legacyDefault() {}, {
  setup: async () => appendFileSync(process.env.AFT_LOAD_MATRIX_MARKER, "setup-called\\n"),
});
export default entry;
`,
    );
    const probe = await writeV2CoreProbe(v2, "reject");
    const result = await withOperatorCanary("v2-function-negative", () =>
      run("node", [probe, packageRoot], v2, {
        env: { ...isolation.env, AFT_LOAD_MATRIX_MARKER: marker },
      }),
    );
    const transcript = `${result.stdout}\n${result.stderr}`;
    console.log(`[v2-negative-host-transcript]\n${transcript}`);
    expect(transcript).toContain("PluginModule.LoadError");
    expect(transcript).toContain("Plugin must export a default definition");
    expect(existsSync(marker)).toBe(false);
  }, 120_000);

  test("pinned V1 core loader ignores the bare package spec's V2 effect", async () => {
    const { v1 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v1, "v1-core-bare");
    await instrumentPluginDist(packageRoot);
    const manifest = JSON.parse(await readFile(join(packageRoot, "package.json"), "utf8"));
    const spec = `${packageName}@${manifest.version}`;
    const { events, transcript } = await runPinnedV1CoreLoaderRow({
      label: "v1-core-bare",
      specs: [spec],
      packageRoot,
      seedSpec: spec,
    });
    // V1 appends ./server and calls it. The bundled core loader resolves the
    // package name with import.meta.resolve against the install dir and may
    // skip the import entirely; either way the V2 effect must not run.
    expect(events).toContain("imported=server-entry");
    expect(events).toContain("server-called");
    expect(events).not.toContain("effect-called");
    expect(events).not.toContain("setup-called");
    expect(transcript).not.toContain("AFT V2 runtime starting");
  }, 240_000);

  test("pinned V1 core loader ignores a file:// package directory's V2 effect", async () => {
    const { v1 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v1, "v1-core-file");
    await instrumentPluginDist(packageRoot);
    const { events, transcript } = await runPinnedV1CoreLoaderRow({
      label: "v1-core-file",
      specs: [pathToFileURL(packageRoot).href],
      packageRoot,
    });
    expect(events).toContain("imported=root");
    expect(events).toContain("server-called");
    expect(events).not.toContain("effect-called");
    expect(events).not.toContain("setup-called");
    expect(transcript).not.toContain("AFT V2 runtime starting");
  }, 240_000);

  test("pinned V1 core loader cannot run the V2 effect body for a file:// server entry", async () => {
    const { v1 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v1, "v1-core-server-file");
    await instrumentPluginDist(packageRoot);
    const serverEntry = join(packageRoot, "dist", "entry", "server.js");
    const skipped = "V2 effect skipped: host context has no location";
    const { events, transcript } = await runPinnedV1CoreLoaderRow({
      label: "v1-core-server-file",
      specs: [pathToFileURL(serverEntry).href],
      packageRoot,
      untilStderr: skipped,
    });
    expect(events).toContain("imported=server-entry");
    expect(events).toContain("effect-called");
    expect(events).toContain("server-called");
    expect(events).not.toContain("setup-called");
    expect(transcript).not.toContain("AFT V2 runtime starting");
    expect(transcript).toContain(skipped);
  }, 240_000);

  test("pinned V1 core loader does not import a package subpath spec", async () => {
    const { v1 } = await ensureHostInstalls();
    const packageRoot = await copyInstalledPlugin(v1, "v1-core-subpath");
    await instrumentPluginDist(packageRoot);
    const { events, transcript } = await runPinnedV1CoreLoaderRow({
      label: "v1-core-subpath",
      specs: [`${packageName}/server`],
      packageRoot,
      allowFailure: true,
    });
    expect(events).not.toContain("imported=root");
    expect(events).not.toContain("imported=server-entry");
    expect(events).not.toContain("effect-called");
    expect(events).not.toContain("server-called");
    expect(transcript).not.toContain("AFT V2 runtime starting");
  }, 240_000);

  test("operator OpenCode database and logs are unchanged during every host invocation", async () => {
    const operatorAfter = await snapshotOperatorState(!allowLiveOperatorWrites);
    if (allowLiveOperatorWrites) {
      expect(operatorAfter.db.size).toBe(operatorBefore.db.size);
      expect(operatorAfter.logs).toEqual(operatorBefore.logs);
    } else {
      expect(operatorAfter).toEqual(operatorBefore);
    }
    expect(hostCanaries.map(({ label }) => label)).toEqual([
      "v1-server",
      "v1-tui",
      "v2-bun",
      "v2-node",
      "v2-lifecycle",
      "v2-permission-prompt",
      "v2-session-move",
      "v2-synthetic-completion",
      "v2-completion-detach",
      "v2-host-tool-names",
      "v2-background-tasks",
      "v2-subc-tool-names",
      "v2-tui-keymap",
      "v2-tui-late-service",
      "v2-theme-capture",
      "v2-tui-light-theme",
      "v2-tui-badge-light",
      "v2-tui-badge-dark",
      "v2-tui-sidebar-parity",
      "v2-tui-plugins-key",
      "v2-tui-directory",
      "v2-tool-ownership",
      "v1-root-mutation",
      "v2-function-negative",
      "v1-core-bare",
      "v1-core-file",
      "v1-core-server-file",
      "v1-core-subpath",
    ]);
    for (const canary of hostCanaries) {
      if (typeof canary.before === "string") {
        // A skipped row records its reason in place of snapshots; there is
        // no operator state to compare for it.
        expect(canary.after).toEqual(canary.before);
        continue;
      }
      if (allowLiveOperatorWrites) {
        const before = canary.before as { db: PathSnapshot; logs: PathSnapshot };
        const after = canary.after as { db: PathSnapshot; logs: PathSnapshot };
        expect(after.db.size).toBe(before.db.size);
        expect(after.logs).toEqual(before.logs);
      } else {
        expect(canary.after).toEqual(canary.before);
      }
    }
  }, 300_000);
});
