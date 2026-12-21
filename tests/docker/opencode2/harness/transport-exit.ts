import { watch } from "node:fs";
import { readFile } from "node:fs/promises";
import { basename, dirname } from "node:path";
import { fail, HarnessError } from "./errors.js";
import { runCommand } from "./util.js";

async function bridgeKillRecords(pluginLog: string): Promise<number> {
  const log = await readFile(pluginLog, "utf8").catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return ""; // The log can be between files during rotation.
    throw error;
  });
  return log.match(/ \[aft-plugin\] Process exited: code=null, signal=SIGKILL$/gm)?.length ?? 0;
}

function waitForBridgeKillRecords(
  pluginLog: string,
  expected: number,
  pids: readonly number[],
  signal: AbortSignal,
): Promise<void> {
  let observed = 0;
  return new Promise((resolve, reject) => {
    // Install the watcher before reading so a record written during the first
    // read is not lost. Watching the directory also follows log replacement.
    const watcher = watch(dirname(pluginLog), (_event, file) => {
      if (file === null || file === basename(pluginLog)) check();
    });
    function finish(error?: unknown) {
      watcher.close();
      signal.removeEventListener("abort", abort);
      if (error === undefined) resolve();
      else reject(error);
    }
    function abort() {
      finish(
        new HarnessError("host_failed", "the host ended before reporting its killed AFT bridges", {
          plugin_log: pluginLog,
          killed_pids: pids,
          exit_records_expected: expected,
          exit_records_observed: observed,
        }),
      );
    }
    function check() {
      void bridgeKillRecords(pluginLog).then(
        (count) => {
          observed = count;
          if (count >= expected) finish();
        },
        finish,
      );
    }
    watcher.on("error", finish);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
    else check();
  });
}

export async function retireTransportForDeadWindow(options: {
  serverPid: number | undefined;
  configuredExecutables: readonly string[];
  cwd: string;
  pluginLog: string;
  signal: AbortSignal;
}): Promise<void> {
  const { serverPid, configuredExecutables, cwd, pluginLog, signal } = options;
  if (!serverPid) return;
  const previouslyObserved = await bridgeKillRecords(pluginLog);
  const processList = await runCommand("ps", ["-eo", "pid=,ppid=,command="], {
    cwd,
    timeoutMs: 5_000,
  });
  if (processList.exit_code !== 0) {
    fail("host_failed", "could not inspect the shared-server process tree", {
      output: processList,
    });
  }
  const rows = processList.stdout
    .split("\n")
    .map((line) => line.match(/^\s*(\d+)\s+(\d+)\s+(.+)$/))
    .filter((match): match is RegExpMatchArray => match !== null)
    .map((match) => ({ pid: Number(match[1]), parent: Number(match[2]), command: match[3] }));
  const descendants = new Set([serverPid]);
  let added = true;
  while (added) {
    added = false;
    for (const row of rows) {
      if (!descendants.has(row.parent) || descendants.has(row.pid)) continue;
      descendants.add(row.pid);
      added = true;
    }
  }
  signal.throwIfAborted();
  const killed: number[] = [];
  for (const row of rows) {
    if (
      row.pid === serverPid ||
      !descendants.has(row.pid) ||
      !configuredExecutables.some((candidate) => row.command.includes(candidate))
    ) {
      continue;
    }
    try {
      process.kill(row.pid, "SIGKILL");
      killed.push(row.pid);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
    }
  }
  if (killed.length === 0) return;

  // SIGKILL does not tell us when the bridge's exit callback ran. Until it
  // runs, bash can still become pending on the old transport and be rejected
  // without reaching the stand-in. The host logs the exit in that callback.
  await waitForBridgeKillRecords(pluginLog, previouslyObserved + killed.length, killed, signal);
}
