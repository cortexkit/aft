/// <reference path="../bun-test.d.ts" />

import { afterEach, describe, expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  watch,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  aftLiveConfigKeys,
  aftLiveSecurityKeys,
  applyLiveConfigKeys,
  CONFIG_LIVE_KEEP_NOTE,
  type LiveConfigLoad,
  liveConfigReloadLogLine,
  type ResolvedBashForLiveReload,
  startLiveConfigReload,
  watchAftConfigFiles,
} from "../config-watch.js";
import {
  ConfigRejectedError,
  removedConfigKeyErrors,
  translateConfigDocument,
} from "../feature-config.js";
import {
  DEFAULT_PROJECT_FILTERS,
  type OutsideProject,
  resolveSandboxEscape,
  type SandboxEscape,
} from "../settings-shape.js";

type TestConfig = {
  remote_exec?: { enabled?: boolean; project_off?: boolean; default_demand?: string };
  durability?: { macos_full_sync?: boolean };
  backup?: { enabled?: boolean; max_depth?: number };
  lsp?: { idle_minutes?: number | "never"; max_servers?: number; worker_rust_analyzers?: number };
  file_access?: { outside_project?: OutsideProject };
  sandbox?: { escape?: SandboxEscape; profile?: { head: "strict" | "standard" } };
  disabled_tools?: string[];
  bash?: boolean | Record<string, unknown>;
  inspect?: Record<string, unknown>;
};

/** A small stand-in for a host's `resolveBashConfig`. */
function resolveBash(config: TestConfig): ResolvedBashForLiveReload & Record<string, unknown> {
  const top = config.bash;
  const object = typeof top === "object" && top !== null ? top : {};
  return {
    enabled: top !== false,
    compress: top === true || (object.compress ?? true) === true,
    project_filters: object.project_filters === "always" ? "always" : DEFAULT_PROJECT_FILTERS,
    background: top === true || (object.background ?? true) === true,
    host_fallback: object.host_fallback === true,
    subagent_background: object.subagent_background !== false,
    foreground_wait_window_ms: (object.foreground_wait_window_ms as number) ?? 15_000,
    watch_sync_max_ms: (object.watch_sync_max_ms as number) ?? 120_000,
    worker_wait_max_ms: (object.worker_wait_max_ms as number) ?? 1_800_000,
    env: (object.env as Record<string, string>) ?? {},
  };
}

const KEYS = aftLiveConfigKeys<TestConfig>(resolveBash);
const tempDirs: string[] = [];

afterEach(() => {
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "aft-config-watch-"));
  tempDirs.push(dir);
  return dir;
}

describe("applyLiveConfigKeys", () => {
  test("remote switch and project refusal apply live while demand waits for reconnect", () => {
    const current: TestConfig = { remote_exec: { enabled: true, default_demand: "linux" } };
    const next: TestConfig = {
      remote_exec: { enabled: false, project_off: true, default_demand: "windows" },
    };
    const off = applyLiveConfigKeys(current, next, KEYS);
    expect(off.applied).toEqual(["remote_exec.enabled", "remote_exec.project_off"]);
    expect(off.deferred).toEqual(["remote_exec.default_demand"]);
    expect(off.config.remote_exec).toEqual({
      enabled: false,
      project_off: true,
      default_demand: "linux",
    });
    const on = applyLiveConfigKeys(off.config, current, KEYS);
    expect(on.config.remote_exec).toEqual(current.remote_exec);
    expect(on.deferred).toEqual([]);
  });
  test("macos_full_sync applies live and returns to the default when removed", () => {
    const current: TestConfig = {};
    const next: TestConfig = { durability: { macos_full_sync: true } };
    const enabled = applyLiveConfigKeys(current, next, KEYS);
    expect(enabled.applied).toEqual(["durability.macos_full_sync"]);
    expect(enabled.deferred).toEqual([]);
    expect(enabled.config).toEqual(next);
    expect(current).toEqual({});
    const removed = applyLiveConfigKeys(enabled.config, {}, KEYS);
    expect(removed.applied).toEqual(["durability.macos_full_sync"]);
    expect(removed.deferred).toEqual([]);
    expect(removed.config.durability?.macos_full_sync).toBeUndefined();
  });
  test("local history applies live but changing the undo depth requires a restart", () => {
    const current: TestConfig = { backup: { enabled: true, max_depth: 20 } };
    const off = applyLiveConfigKeys(current, { backup: { enabled: false, max_depth: 7 } }, KEYS);
    expect(off.config.backup).toEqual({ enabled: false, max_depth: 20 });
    expect(off.applied).toEqual(["backup.enabled"]);
    expect(off.deferred).toEqual(["backup.max_depth"]);

    const omitted = applyLiveConfigKeys(off.config, { backup: { max_depth: 20 } }, KEYS);
    expect(omitted.config.backup).toEqual({ max_depth: 20 });
    expect(omitted.applied).toEqual(["backup.enabled"]);
    expect(omitted.deferred).toEqual([]);
  });
  test("inspect categories and LSP idle minutes apply live without deferral", () => {
    const current: TestConfig = {
      lsp: { idle_minutes: 60, max_servers: 8 },
      inspect: { categories: { dead_code: true } },
    };
    const next: TestConfig = {
      lsp: { idle_shutdown: false, max_servers: 3 },
      inspect: { categories: { dead_code: false } },
    };
    const result = applyLiveConfigKeys(current, next, KEYS);
    expect(result.applied).toContain("lsp.idle_shutdown");
    expect(result.applied).toContain("lsp.max_servers");
    expect(result.applied).toContain("inspect.categories.dead_code");
    expect(result.deferred).toEqual([]);
    expect(result.config).toEqual(next);
    expect(current.lsp?.idle_minutes).toBe(60);
  });
  test("worker rust-analyzer limit applies live and project reload can only tighten", () => {
    const current: TestConfig = { lsp: { worker_rust_analyzers: 2 } };
    const next: TestConfig = { lsp: { worker_rust_analyzers: 0 } };
    const result = applyLiveConfigKeys(current, next, KEYS);
    expect(result.applied).toEqual(["lsp.worker_rust_analyzers"]);
    expect(result.config.lsp?.worker_rust_analyzers).toBe(0);

    const rule = aftLiveSecurityKeys(KEYS).find(
      (entry) => entry.key.name === "lsp.worker_rust_analyzers",
    );
    expect(rule?.loosens(0, undefined)).toBe(true);
    expect(rule?.loosens(undefined, 3)).toBe(true);
    expect(rule?.loosens(undefined, 0)).toBe(false);
  });
  test("applies a live key and defers the rest", () => {
    const current: TestConfig = { file_access: { outside_project: "ask" }, disabled_tools: [] };
    const next: TestConfig = {
      file_access: { outside_project: "refuse" },
      disabled_tools: ["aft_zoom"],
    };

    const result = applyLiveConfigKeys(current, next, KEYS);

    expect(result.applied).toEqual(["file_access.outside_project"]);
    expect(result.deferred).toEqual(["disabled_tools"]);
    expect(result.config.file_access?.outside_project).toBe("refuse");
    expect(result.config.disabled_tools).toEqual([]);
    // The caller's old snapshot is not mutated.
    expect(current.file_access?.outside_project).toBe("ask");
  });
  test("bash.env changes apply to future commands without a reconnect", () => {
    const current: TestConfig = { bash: { env: { TZ: "UTC" } } };
    const next: TestConfig = { bash: { env: { TZ: "Etc/GMT", LANG: "C.UTF-8" } } };
    const result = applyLiveConfigKeys(current, next, KEYS);
    expect(result.applied).toContain("bash.env");
    expect(result.deferred).toEqual([]);
    expect(result.config).toMatchObject(next);
  });

  test("bash.project_filters applies live without changing boolean compression", () => {
    const current: TestConfig = { bash: { compress: false, runon_env: ["TZ"] } };
    const next: TestConfig = { bash: { compress: true, project_filters: "always" } };

    const enabled = applyLiveConfigKeys(current, next, KEYS);
    expect(enabled.applied).toEqual(["bash.project_filters"]);
    expect(enabled.deferred).toContain("bash.compress");
    expect(enabled.config.bash).toMatchObject({
      compress: false,
      project_filters: "always",
      runon_env: ["TZ"],
    });
    const reset = applyLiveConfigKeys(enabled.config, current, KEYS);
    expect(reset.applied).toEqual(["bash.project_filters"]);
    expect(reset.config.bash).toMatchObject({ compress: false, project_filters: "trusted_only" });
  });

  test("sandbox.escape applies live without changing the sandbox profile", () => {
    const current: TestConfig = { sandbox: { profile: { head: "strict" } } };
    const next: TestConfig = { sandbox: { escape: "allow", profile: { head: "standard" } } };

    const updated = applyLiveConfigKeys(current, next, KEYS);
    expect(updated.applied).toEqual(["sandbox.escape"]);
    expect(updated.deferred).toEqual(["sandbox.profile.head"]);
    expect(updated.config.sandbox).toEqual({ escape: "allow", profile: { head: "strict" } });
    expect(current.sandbox?.escape).toBeUndefined();

    const reset = applyLiveConfigKeys(updated.config, current, KEYS);
    expect(reset.applied).toEqual(["sandbox.escape"]);
    expect(reset.config.sandbox).toEqual({ profile: { head: "strict" } });
    expect(resolveSandboxEscape(reset.config.sandbox)).toBe("ask");
  });

  test("a live bash key keeps every other bash setting as loaded", () => {
    const current: TestConfig = { bash: true };
    const next: TestConfig = { bash: { watch_sync_max_ms: 5_000, compress: false } };

    const result = applyLiveConfigKeys(current, next, KEYS);

    expect(result.applied).toEqual(["bash.watch_sync_max_ms"]);
    const bash = resolveBash(result.config);
    expect(bash.watch_sync_max_ms).toBe(5_000);
    expect(bash.compress).toBe(true);
    expect(bash.background).toBe(true);
  });

  test("the log line names applied and deferred keys", () => {
    expect(liveConfigReloadLogLine(["file_access.outside_project"], ["disabled_tools"])).toBe(
      "config reload applied=[file_access.outside_project] deferred=[disabled_tools] (deferred keys apply on next connect/restart)",
    );
  });
});

describe("startLiveConfigReload", () => {
  function harness(
    initial: TestConfig,
    initialSources: string[] = [],
    projectPath = "/cfg/project/aft.jsonc",
    initialProjectText?: string,
  ) {
    let config = initial;
    let nextLoad: LiveConfigLoad<TestConfig> = {
      ok: true,
      config: initial,
      sources: initialSources,
    };
    const errors: string[] = [];
    const logs: string[] = [];
    const reload = startLiveConfigReload<TestConfig>({
      paths: [],
      projectPath,
      load: () => nextLoad,
      initialSources,
      initialProjectText,
      keys: KEYS,
      securityKeys: aftLiveSecurityKeys(KEYS),
      getConfig: () => config,
      setConfig: (next) => {
        config = next;
      },
      log: (line) => logs.push(line),
      reportError: (message) => errors.push(message),
      watch: false,
    });
    return {
      reload,
      errors,
      logs,
      config: () => config,
      loads: (load: LiveConfigLoad<TestConfig>) => {
        nextLoad = load;
      },
    };
  }

  test("an invalid file keeps the last valid config and is reported once", () => {
    const h = harness({ file_access: { outside_project: "refuse" } });
    h.loads({ ok: false, message: "AFT config at /x failed to parse: bad" });

    h.reload.reload();
    h.reload.reload();

    expect(h.config().file_access?.outside_project).toBe("refuse");
    expect(h.errors).toEqual([`AFT config at /x failed to parse: bad. ${CONFIG_LIVE_KEEP_NOTE}`]);
  });

  test("a retired key beside scalar file_access keeps the published allow", () => {
    const h = harness({ file_access: { outside_project: "allow" } });
    const candidate = { restrict_to_project_root: true, file_access: false };
    // Both plugin loaders leave the rewrite to the binary and validate the clean copy.
    expect(removedConfigKeyErrors(candidate, undefined, false)).toEqual([]);
    try {
      translateConfigDocument(candidate, "user");
      throw new Error("expected to reject the untranslatable retired key");
    } catch (error) {
      if (!(error instanceof ConfigRejectedError)) throw error;
      h.loads({ ok: false, message: error.message });
    }
    expect(h.reload.reload()).toBeNull();
    expect(h.config().file_access?.outside_project).toBe("allow");
    expect(h.errors[0]).toContain("use `file_access.outside_project` instead");
    expect(h.errors[0]).toEndWith(CONFIG_LIVE_KEEP_NOTE);
  });

  test("a load that no longer read a file it relied on keeps the last valid config", () => {
    // The file vanished before the loader looked, so the loader resolved it as
    // absent without any error; only its record of what it read tells.
    const h = harness({ file_access: { outside_project: "refuse" } }, ["/cfg/user/aft.jsonc"]);
    h.loads({ ok: true, config: {}, sources: [] });

    h.reload.reload();

    expect(h.config().file_access?.outside_project).toBe("refuse");
    expect(h.errors[0]).toContain("/cfg/user/aft.jsonc was deleted");
  });

  test("a missing project file removes its live settings", () => {
    const projectPath = "/cfg/project/aft.jsonc";
    const h = harness({ bash: { watch_sync_max_ms: 5000 } }, [projectPath], projectPath, "{}");
    h.loads({
      ok: true,
      config: { bash: { watch_sync_max_ms: 120_000 } },
      sources: [],
      projectText: null,
    });

    h.reload.reload();

    expect(h.config().bash).toMatchObject({ watch_sync_max_ms: 120_000 });
    expect(h.errors).toEqual([]);
  });

  test("a tier that reads its config from another path has not lost it", () => {
    const user = "/cfg/user/aft.jsonc";
    const oldUser = "/cfg/old-user/aft.jsonc";
    const current = "/project/.cortexkit/aft.jsonc";
    const legacy = "/project/.pi/aft.jsonc";
    let config: TestConfig = { bash: { watch_sync_max_ms: 1_000 } };
    let sources = [oldUser, legacy];
    const errors: string[] = [];
    const reload = startLiveConfigReload<TestConfig>({
      paths: [user, current],
      projectPath: current,
      projectReadPaths: [current, legacy],
      load: () => ({
        ok: true,
        config: { bash: { watch_sync_max_ms: 2_000 } },
        sources,
        projectText: sources.some((path) => path !== user && path !== oldUser) ? "{}" : null,
      }),
      initialSources: sources,
      initialProjectText: "{}",
      keys: KEYS,
      getConfig: () => config,
      setConfig: (next) => {
        config = next;
      },
      log: () => {},
      reportError: (message) => errors.push(message),
      watch: false,
    });

    sources = [user, current];
    expect(reload.reload()?.applied).toEqual(["bash.watch_sync_max_ms"]);
    expect(errors).toEqual([]);

    // The project config never stands in for a deleted user config.
    sources = [current];
    expect(reload.reload()).toBeNull();
    expect(errors).toEqual([`AFT config at ${user} was deleted. ${CONFIG_LIVE_KEEP_NOTE}`]);
    sources = [user];
    expect(reload.reload()).not.toBeNull();
  });

  test("a file absent at startup may appear later", () => {
    const h = harness({}, []);
    h.loads({
      ok: true,
      config: { file_access: { outside_project: "refuse" } },
      sources: ["/cfg/user/aft.jsonc"],
    });
    h.reload.reload();
    expect(h.config().file_access?.outside_project).toBe("refuse");
  });

  test("a valid edit swaps in a new config object", () => {
    const initial: TestConfig = { file_access: { outside_project: "ask" } };
    const h = harness(initial);
    h.loads({ ok: true, config: { file_access: { outside_project: "refuse" } }, sources: [] });

    h.reload.reload();

    expect(h.config()).not.toBe(initial);
    expect(h.config().file_access?.outside_project).toBe("refuse");
    expect(h.logs).toEqual(["config reload applied=[file_access.outside_project]"]);
  });

  for (const [before, after] of [
    ["ask", "allow"],
    ["refuse", "ask"],
    ["refuse", "allow"],
    [undefined, "allow"],
    ["refuse", undefined],
  ] as const)
    test(`holds ${before} to ${after} only while project text differs`, () => {
      const user = "/cfg/user/aft.jsonc";
      const project = "/cfg/project/aft.jsonc";
      const original = "{}";
      for (const projectText of ['{"format_on_edit":true}', null]) {
        const current: TestConfig = { file_access: { outside_project: before } };
        const next: TestConfig = { file_access: { outside_project: after } };
        const h = harness(current, [user, project], project, original);
        h.loads({
          ok: true,
          config: next,
          sources: projectText === null ? [user] : [user, project],
          projectText,
        });
        expect(h.reload.reload()?.held).toEqual(["file_access.outside_project"]);
        expect(h.config().file_access?.outside_project).toBe(before);

        const userOnly = harness(current, [user, project], project, original);
        userOnly.loads({ ok: true, config: next, sources: [user, project], projectText: original });
        expect(userOnly.reload.reload()?.applied).toEqual(["file_access.outside_project"]);
        expect(userOnly.config().file_access?.outside_project).toBe(after);
      }
    });
});

describe("watchAftConfigFiles", () => {
  test("an edit made while a new watch is still starting is noticed without an event", async () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    writeFileSync(file, "{}");
    let changes = 0;
    // The watch is armed but reports nothing, like an event stream that
    // starts only after the edit below has happened.
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      watchImpl: ((path: string, options: { persistent: boolean }) =>
        watch(path, options, () => {})) as unknown as typeof watch,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitUntil(() => changes >= 1, "edit during watch start reloaded");
      expect(changes).toBe(1);
    } finally {
      stop();
    }
  });

  test("a symlink target edit reloads without an event in the link folder", async () => {
    const dir = tempDir();
    const configDir = join(dir, "cortexkit");
    const dotfiles = join(dir, "dotfiles");
    mkdirSync(configDir);
    mkdirSync(dotfiles);
    const file = join(configDir, "aft.jsonc");
    const target = join(dotfiles, "settings.jsonc");
    writeFileSync(target, "{}");
    symlinkSync(target, file, "file");
    let changes = 0;
    const watched: string[] = [];
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      watchImpl: ((
        path: string,
        options: { persistent: boolean },
        listener: (event: string, filename: string | null) => void,
      ) => {
        watched.push(String(path));
        return watch(path, options, listener);
      }) as unknown as typeof watch,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      expect(watched.map((path) => realpathSync(path))).toContain(realpathSync(dotfiles));
      expect(watched).toHaveLength(2);
      writeFileSync(target, '{ "bash": { "env": { "TEST": "edited" } } }');
      await waitUntil(() => changes >= 1, "symlink target edit reloaded");

      const replacement = join(dotfiles, "save.jsonc");
      writeFileSync(replacement, '{ "bash": { "env": { "TEST": "atomic" } } }');
      renameSync(replacement, target);
      await waitUntil(() => changes >= 2, "rename-over target reloaded");
      rmSync(target);
      await waitUntil(() => changes >= 3, "missing target noticed");
      writeFileSync(target, "{}");
      await waitUntil(() => changes >= 4, "missing target recovered");

      const other = join(dir, "other-dotfiles");
      mkdirSync(other);
      const alternate = join(other, "alternate.jsonc");
      writeFileSync(alternate, '{ "bash": { "env": { "TEST": "retargeted" } } }');
      rmSync(file);
      symlinkSync(alternate, file, "file");
      await waitUntil(() => changes >= 5, "retargeted link reloaded");
      expect(watched.map((path) => realpathSync(path))).toContain(realpathSync(other));
      writeFileSync(alternate, '{ "bash": { "env": { "TEST": "edited again" } } }');
      await waitUntil(() => changes >= 6, "new target edit reloaded");
    } finally {
      stop();
    }
  });

  test("a symlinked config directory watches its resolved target", async () => {
    const dir = tempDir();
    const dotfiles = join(dir, "dotfiles");
    mkdirSync(dotfiles);
    const target = join(dotfiles, "aft.jsonc");
    writeFileSync(target, "{}");
    const configDir = join(dir, "cortexkit");
    symlinkSync(dotfiles, configDir, "dir");
    let changes = 0;
    const watched: string[] = [];
    const stop = watchAftConfigFiles({
      paths: [join(configDir, "aft.jsonc")],
      debounceMs: 20,
      watchImpl: ((
        path: string,
        options: { persistent: boolean },
        listener: (event: string, filename: string | null) => void,
      ) => {
        watched.push(path);
        return watch(path, options, listener);
      }) as unknown as typeof watch,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      expect(watched).toEqual([configDir]);
      writeFileSync(target, '{ "bash": { "enabled": false } }');
      await waitUntil(() => changes >= 1, "target under a directory symlink reloaded");
    } finally {
      stop();
    }
  });

  test("an unwatchable symlink target is polled even when size and mtime match", async () => {
    const dir = tempDir();
    const dotfiles = join(dir, "dotfiles");
    const configDir = join(dir, "cortexkit");
    mkdirSync(dotfiles);
    mkdirSync(configDir);
    const file = join(configDir, "aft.jsonc");
    const target = join(dotfiles, "settings.jsonc");
    writeFileSync(target, '{ "value": "before" }');
    const metadata = statSync(target);
    symlinkSync(target, file, "file");
    let changes = 0;
    let attempted = false;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      watchImpl: ((
        path: string,
        options: { persistent: boolean },
        listener: (event: string, filename: string | null) => void,
      ) => {
        if (realpathSync(String(path)) === realpathSync(dotfiles)) {
          attempted = true;
          throw new Error("target watch unavailable");
        }
        return watch(path, options, listener);
      }) as unknown as typeof watch,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      expect(attempted).toBe(true);
      writeFileSync(target, '{ "value": "after!" }');
      utimesSync(target, metadata.atime, metadata.mtime);
      await waitUntil(() => changes >= 1, "unwatchable target edit reloaded");
    } finally {
      stop();
    }
  });

  test("a same-folder file symlink shares the directory watch and notices its actual name", async () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    const target = join(dir, "settings.jsonc");
    writeFileSync(target, "{}");
    symlinkSync(target, file, "file");
    const watched: string[] = [];
    let changes = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      watchImpl: ((
        path: string,
        options: { persistent: boolean },
        listener: (event: string, filename: string | null) => void,
      ) => {
        watched.push(path);
        return watch(path, options, listener);
      }) as unknown as typeof watch,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      expect(watched).toEqual([dir]);
      writeFileSync(target, '{ "bash": { "enabled": false } }');
      await waitUntil(() => changes >= 1, "same-folder target's actual name reloaded");
      expect(watched).toEqual([dir]);
    } finally {
      stop();
    }
  });

  test("the revalidation poll backs off while nothing changes and speeds up on an event", () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    writeFileSync(file, "{}");
    let listener: ((event: string, filename: string | null) => void) | undefined;
    // A watch that never reports on its own; the test sends its one event.
    const fakeWatch = ((
      _path: string,
      _options: unknown,
      onEvent: (event: string, filename: string | null) => void,
    ) => {
      listener = onEvent;
      return Object.assign(new EventEmitter(), { close: () => {} });
    }) as unknown as typeof watch;
    // Capture timers instead of running them, so each poll is driven by hand
    // and its delay can be read.
    const pending: Array<{ delay: number; run: () => void; cleared: boolean }> = [];
    const realSetTimeout = globalThis.setTimeout;
    const realClearTimeout = globalThis.clearTimeout;
    const realSetInterval = globalThis.setInterval;
    const fakeTimer = (run: () => void, delay: number) => {
      const timer = { delay, run, cleared: false, unref: () => timer };
      pending.push(timer);
      return timer;
    };
    globalThis.setTimeout = fakeTimer as unknown as typeof setTimeout;
    // An interval fires again at the same delay after each run.
    globalThis.setInterval = ((run: () => void, delay: number) => {
      const rearm = () => {
        run();
        pending.push(Object.assign(timer, { run: rearm }));
      };
      const timer = fakeTimer(rearm, delay);
      return timer;
    }) as unknown as typeof setInterval;
    globalThis.clearTimeout = ((timer: { cleared: boolean } | undefined) => {
      if (timer) timer.cleared = true;
    }) as unknown as typeof clearTimeout;
    // Polls are the timers of 2 s or more; the change check waits at most 1 s.
    const nextPoll = () => {
      const poll = pending.find((timer) => !timer.cleared && timer.delay >= 2_000);
      if (!poll) throw new Error("no revalidation poll armed");
      pending.splice(pending.indexOf(poll), 1);
      return poll;
    };
    let stop = () => {};
    try {
      stop = watchAftConfigFiles({ paths: [file], watchImpl: fakeWatch, onChange: () => {} });
      const delays: number[] = [];
      for (let tick = 0; tick < 6; tick++) {
        const poll = nextPoll();
        delays.push(poll.delay);
        poll.run();
      }
      expect(delays).toEqual([2_000, 4_000, 8_000, 16_000, 30_000, 30_000]);

      listener?.("change", "aft.jsonc");
      expect(nextPoll().delay).toBe(2_000);
    } finally {
      stop();
      globalThis.setTimeout = realSetTimeout;
      globalThis.clearTimeout = realClearTimeout;
      globalThis.setInterval = realSetInterval;
    }
  });

  test("an edit, and a config directory created later, call onChange", async () => {
    const dir = tempDir();
    const file = join(dir, ".cortexkit", "aft.jsonc");
    let changes = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      onChange: () => {
        changes += 1;
      },
    });
    const waitFor = async (count: number) => {
      const deadline = Date.now() + 5_000;
      while (changes < count && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      expect(changes).toBeGreaterThanOrEqual(count);
    };
    try {
      mkdirSync(join(dir, ".cortexkit"));
      writeFileSync(file, "{}");
      await waitFor(1);
      await new Promise((resolve) => setTimeout(resolve, 100));
      const seen = changes;
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitFor(seen + 1);
    } finally {
      stop();
    }
  });
});

async function waitUntil(
  predicate: () => boolean,
  label: string,
  timeoutMs = 5_000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error(`timed out: ${label}`);
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

describe("watchAftConfigFiles recovery", () => {
  test("a replaced config directory is watched again", async () => {
    const dir = tempDir();
    const configDir = join(dir, ".cortexkit");
    const file = join(configDir, "aft.jsonc");
    mkdirSync(configDir);
    writeFileSync(file, "{}");
    let changes = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      onChange: () => {
        changes += 1;
      },
    });
    try {
      rmSync(configDir, { recursive: true, force: true });
      await waitUntil(() => changes >= 1, "deletion noticed");
      mkdirSync(configDir);
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitUntil(() => changes >= 2, "recreated file noticed");
      await new Promise((resolve) => setTimeout(resolve, 300));
      const seen = changes;
      writeFileSync(file, '{ "restrict_to_project_root": false }');
      await waitUntil(() => changes > seen, "edit in the recreated directory noticed");
    } finally {
      stop();
    }
  });

  test("steady unrelated activity in the directory does not starve a config edit", async () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    writeFileSync(file, "{}");
    let changes = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 150,
      onChange: () => {
        changes += 1;
      },
    });
    let n = 0;
    const noise = setInterval(() => writeFileSync(join(dir, "status"), String(n++)), 40);
    try {
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitUntil(() => changes >= 1, "config edit applied under noise", 3_000);
    } finally {
      clearInterval(noise);
      stop();
    }
  });
});

describe("startLiveConfigReload start-up", () => {
  test("an edit made before the watch started is applied at once", () => {
    let config: TestConfig = {};
    const reload = startLiveConfigReload<TestConfig>({
      paths: [join(tempDir(), "aft.jsonc")],
      // The host loaded its config before this edit; the file now says true.
      load: () => ({
        ok: true,
        config: { file_access: { outside_project: "refuse" } },
        sources: [],
      }),
      initialSources: [],
      keys: KEYS,
      getConfig: () => config,
      setConfig: (next) => {
        config = next;
      },
      log: () => {},
      reportError: () => {},
    });
    try {
      expect(config.file_access?.outside_project).toBe("refuse");
    } finally {
      reload.stop();
    }
  });
});

describe("startLiveConfigReload accepted texts", () => {
  test("a transient rejection at start-up is retried", async () => {
    const file = join(tempDir(), "aft.jsonc");
    writeFileSync(file, '{ "restrict_to_project_root": true }');
    let config: TestConfig = {};
    let loads = 0;
    const reload = startLiveConfigReload<TestConfig>({
      paths: [file],
      // The first load catches the file mid-save; the next one succeeds.
      load: () =>
        loads++ === 0
          ? { ok: false, message: "AFT config at x failed to parse: truncated" }
          : { ok: true, config: { file_access: { outside_project: "refuse" } }, sources: [file] },
      initialSources: [],
      keys: KEYS,
      getConfig: () => config,
      setConfig: (next) => {
        config = next;
      },
      log: () => {},
      reportError: () => {},
    });
    try {
      await waitUntil(
        () => config.file_access?.outside_project === "refuse",
        "start-up retry",
        4_000,
      );
    } finally {
      reload.stop();
    }
  });

  test("the watch records the text the load accepted, not the text it read", async () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    writeFileSync(file, "{}");
    let calls = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      initialTexts: { [file]: "{}" },
      // The load read an older text than the check did.
      onChange: () => {
        calls += 1;
        return new Map([[file, "{}"]]);
      },
    });
    try {
      await new Promise((resolve) => setTimeout(resolve, 300));
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitUntil(() => calls >= 1, "first check", 4_000);
      // An unrelated event wakes the check again: the file still differs
      // from what was accepted, so it is loaded again.
      writeFileSync(join(dir, "status"), "1");
      await waitUntil(() => calls >= 2, "the unaccepted text was checked again", 4_000);
    } finally {
      stop();
    }
  });

  test("a watched file that the load did not read is not loaded for again", async () => {
    const dir = tempDir();
    const read = join(dir, "read.jsonc");
    const unread = join(dir, "unread.jsonc");
    writeFileSync(read, "{}");
    writeFileSync(unread, "{}");
    let emit!: () => void;
    let calls = 0;
    const stop = watchAftConfigFiles({
      paths: [read, unread],
      debounceMs: 1,
      checkAtStart: true,
      initialTexts: { [read]: "{}" },
      watchImpl: ((_path: string, _options: unknown, callback: () => void) => {
        emit = callback;
        return { close() {}, on() {} };
      }) as unknown as typeof import("node:fs").watch,
      onChange: () => {
        calls += 1;
        return new Map([[read, "{}"]]);
      },
    });
    try {
      expect(calls).toBe(1);
      emit();
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(calls).toBe(1);
      writeFileSync(unread, '{ "format_on_edit": true }');
      emit();
      await waitUntil(() => calls === 2, "the edit of the unread file");
    } finally {
      stop();
    }
  });
});

describe("startLiveConfigReload with a project file at an older place", () => {
  test("a file that disappears there and comes back is followed", async () => {
    const project = tempDir();
    const shared = join(project, ".cortexkit", "aft.jsonc");
    const folder = join(project, ".opencode");
    const old = join(folder, "aft.jsonc");
    const write = (watchMs: number) => {
      mkdirSync(folder, { recursive: true });
      writeFileSync(old, JSON.stringify({ bash: { watch_sync_max_ms: watchMs } }));
    };
    const load = () => {
      const path = [shared, old].find((path) => existsSync(path));
      const text = path === undefined ? null : readFileSync(path, "utf8");
      const texts: Record<string, string> = {};
      if (path !== undefined && text !== null) texts[path] = text;
      return {
        ok: true as const,
        config: JSON.parse(text ?? "{}") as TestConfig,
        sources: path === undefined ? [] : [path],
        projectText: text,
        texts,
      };
    };
    write(5_000);
    const initial = load();
    let config: TestConfig = initial.config;
    const reload = startLiveConfigReload<TestConfig>({
      paths: [shared],
      projectPath: shared,
      projectReadPaths: [shared, old],
      load,
      initialSources: initial.sources,
      initialProjectText: initial.projectText,
      initialTexts: initial.texts,
      keys: KEYS,
      getConfig: () => config,
      setConfig: (next) => {
        config = next;
      },
      log: () => {},
      reportError: () => {},
      debounceMs: 20,
    });
    const watchMs = () => resolveBash(config).watch_sync_max_ms;
    try {
      // As when switching to a branch without the file, and back.
      rmSync(folder, { recursive: true });
      await waitUntil(() => watchMs() === 120_000, "the removal was applied");
      write(7_000);
      await waitUntil(() => watchMs() === 7_000, "the returned file was applied");
    } finally {
      reload.stop();
    }
  }, 15_000);
});

describe("watchAftConfigFiles registration and retries", () => {
  test("a directory replaced while its watch is being set up is watched again", async () => {
    const dir = tempDir();
    const configDir = join(dir, ".cortexkit");
    const file = join(configDir, "aft.jsonc");
    mkdirSync(configDir);
    writeFileSync(file, "{}");
    const watched: string[] = [];
    let replaced = false;
    const fakeWatch = ((path: string) => {
      watched.push(path);
      return { close: () => {}, on: () => {} };
    }) as unknown as typeof import("node:fs").watch;
    const stop = watchAftConfigFiles({
      paths: [file],
      onChange: () => undefined,
      watchImpl: fakeWatch,
      beforeWatchForTest: (target) => {
        if (replaced || target !== configDir) return;
        replaced = true;
        // Replace the directory between the identity read and the watch.
        rmSync(configDir, { recursive: true, force: true });
        mkdirSync(configDir);
        writeFileSync(file, "{}");
      },
    });
    try {
      await waitUntil(
        () => watched.filter((path) => path === configDir).length >= 2,
        "the replaced directory was watched again",
        4_000,
      );
    } finally {
      stop();
    }
  });

  test("a delete event for the watched directory re-arms its watch", async () => {
    // ext4 reuses a freed inode number at once, so after a delete-and-recreate
    // only the delete event tells that inotify's watch is on a dead directory.
    // The fake watch reports that event while the directory's identity stays
    // the same, which is what such a platform shows.
    const dir = tempDir();
    const configDir = join(dir, ".cortexkit");
    const file = join(configDir, "aft.jsonc");
    mkdirSync(configDir);
    writeFileSync(file, "{}");
    const listeners: Array<(event: string, filename: string | null) => void> = [];
    const watched: string[] = [];
    const fakeWatch = ((
      path: string,
      _options: unknown,
      listener: (event: string, filename: string | null) => void,
    ) => {
      watched.push(path);
      listeners.push(listener);
      return { close: () => {}, on: () => {} };
    }) as unknown as typeof import("node:fs").watch;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      onChange: () => undefined,
      watchImpl: fakeWatch,
    });
    try {
      expect(watched).toEqual([configDir]);
      listeners[0]?.("rename", ".cortexkit");
      await waitUntil(() => watched.length >= 2, "the watch was re-armed", 4_000);
      expect(watched).toEqual([configDir, configDir]);
    } finally {
      stop();
    }
  });

  test("a rejected text is checked again without another event", async () => {
    const dir = tempDir();
    const file = join(dir, "aft.jsonc");
    writeFileSync(file, "{}");
    const results = [false, true];
    let calls = 0;
    const stop = watchAftConfigFiles({
      paths: [file],
      debounceMs: 20,
      onChange: () => results[calls++] ?? true,
    });
    try {
      // Let the watch settle; an event right after it starts can be missed.
      await new Promise((resolve) => setTimeout(resolve, 300));
      writeFileSync(file, '{ "restrict_to_project_root": true }');
      await waitUntil(() => calls >= 2, "the rejected text was retried", 4_000);
    } finally {
      stop();
    }
  });
});

test("fresh filesystem events supersede rejected config retry timers", () => {
  const file = join(tempDir(), "aft.jsonc");
  writeFileSync(file, "{}");
  // The revalidation poll (2 s or more) is a timer too; this test counts only
  // the change-check and retry timers, which wait at most 1 s.
  const pending = new Map<object, { callback: () => void; delay: number }>();
  const checks = () => [...pending].filter(([, entry]) => entry.delay < 2_000);
  const originalSet = globalThis.setTimeout;
  const originalClear = globalThis.clearTimeout;
  let emit!: () => void;
  let stop: (() => void) | undefined;
  globalThis.setTimeout = ((callback: () => void, delay: number) => {
    const timer = { unref() {} };
    pending.set(timer, { callback, delay });
    return timer;
  }) as unknown as typeof setTimeout;
  globalThis.clearTimeout = ((timer: object) => {
    pending.delete(timer);
  }) as unknown as typeof clearTimeout;
  try {
    stop = watchAftConfigFiles({
      paths: [file],
      checkAtStart: true,
      initialTexts: { [file]: null },
      onChange: () => false,
      watchImpl: ((_path: string, _options: unknown, callback: () => void) => {
        emit = callback;
        return { close() {}, on() {} };
      }) as unknown as typeof import("node:fs").watch,
    });
    expect(checks()).toHaveLength(1);
    emit();
    expect(checks()).toHaveLength(1);
    const [timer, entry] = checks()[0]!;
    pending.delete(timer);
    entry.callback();
    expect(checks()).toHaveLength(1);
    stop();
    expect(pending.size).toBe(0);
  } finally {
    stop?.();
    globalThis.setTimeout = originalSet;
    globalThis.clearTimeout = originalClear;
  }
});
