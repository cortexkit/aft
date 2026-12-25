import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import {
  isLiveBackgroundTaskReply,
  isTerminalStatus,
  TERMINAL_BG_TASK_STATUSES,
} from "../bash-format.js";
import {
  abortableSleep,
  bashToolDescription,
  commandInvokesCodeSearch,
  formatWaitDuration,
  formatWatchWaited,
  maybeAppendConflictsHint,
  maybeAppendGrepSearchHint,
  readShellToken,
  resolveBashTaskId,
  resolveWatchTimeoutMs,
  taskKillDeadlineText,
  taskKillDeadlineWithinHandoffMargin,
  type WatchCallerRole,
  watchPollDelayMs,
  watchTimeoutSteer,
  withWokenWorkerNote,
  workerBackgroundTaskNote,
  workerWatchStillRunning,
} from "../bash-hints.js";

describe("bash tool description", () => {
  test("worker guidance waits before reporting without a wake-up promise", () => {
    const text = bashToolDescription({
      role: "worker",
      compress: false,
      background: true,
      watch: true,
      status: true,
      write: true,
    });
    expect(text.split("\n\n")[1]).toBe(
      "Commands run in the foreground and return inline. One that runs long moves to the background as a task that never wakes you. Use wait: true when you need the result before doing anything else. Use background: true only when you have other work to do meanwhile, then wait on it with bash_watch before you report; never poll bash_status in a loop. Don't change or delete files a background command uses until it finishes. A `nohup … &` launch still holds the call unless you redirect its output. pty: true runs interactive programs; drive them with bash_status and bash_write. A timeout stops the command and the processes it can track (exit 124).",
    );
  });

  test("PowerShell keeps its approval guidance, not the bash-only rules", () => {
    const options = { powershell: true, compress: false, background: false };
    expect(bashToolDescription(options)).toBe(
      "Execute PowerShell commands through AFT.\n\nCommands run in the foreground and return inline.\n\nPowerShell syntax is not analyzed as POSIX shell. Each command requires explicit approval so syntax AFT cannot safely interpret is never auto-allowed.",
    );
  });
});

describe("resolveBashTaskId", () => {
  const job = "01234567-89ab-cdef-0123-456789abcdef";
  const task = "bash-0123456789abcdef";

  test("resolves a job ID once and leaves task IDs on the existing path", async () => {
    const calls: string[] = [];
    const status = async (reference: string) => {
      calls.push(reference);
      return { success: true, task_id: task };
    };
    expect(await resolveBashTaskId(task, status)).toBe(task);
    expect(calls).toEqual([]);
    expect(await resolveBashTaskId(job, status)).toBe(task);
    expect(calls).toEqual([job]);
  });

  test("refuses failed or malformed status replies instead of registering an alias", async () => {
    await expect(
      resolveBashTaskId(job, async () => ({ success: false, message: "not found" })),
    ).rejects.toThrow("not found");
    await expect(
      resolveBashTaskId(job, async () => ({ success: true, task_id: job })),
    ).rejects.toThrow("did not return a background task ID");
  });
});

const AFT_SEARCH_HINT =
  "DO NOT search code by running grep/rg in bash — it is unindexed, unranked, and serial. Use the `aft_search` tool instead (it auto-routes concepts, identifiers, regex, and literals).";
const GREP_TOOL_HINT =
  "DO NOT search code by running grep/rg in bash — it is unindexed, unranked, and serial. Use the `grep` tool instead (indexed and ranked).";

test("terminal background task statuses match Rust BgTaskStatus wire names", () => {
  expect([...TERMINAL_BG_TASK_STATUSES]).toEqual([
    "completed",
    "failed",
    "killed",
    "timed_out",
    "fate_unknown",
  ]);
  for (const status of TERMINAL_BG_TASK_STATUSES) {
    expect(isTerminalStatus(status)).toBe(true);
    expect(isLiveBackgroundTaskReply({ task_id: "bash-terminal", status })).toBe(false);
  }
  for (const status of ["starting", "running", "killing"]) {
    expect(isTerminalStatus(status)).toBe(false);
    expect(isLiveBackgroundTaskReply({ task_id: "bash-live", status })).toBe(true);
  }
});

describe("formatWatchWaited", () => {
  test("prints the real elapsed time next to a limit below the cap", () => {
    expect(formatWatchWaited(2003.6, 2_000, 120_000)).toBe("Waited 2004ms (limit 2000ms)");
  });

  test("prints the elapsed time and session wait limit when the wait reaches the cap", () => {
    expect(formatWatchWaited(118_000, 120_000, 120_000)).toBe(
      "Waited 118000ms (session wait limit: 120000 ms)",
    );
  });

  test("says a wait without a deadline has no wait limit", () => {
    expect(formatWatchWaited(150_000, undefined, undefined)).toBe(
      "Waited 150000ms (no wait limit)",
    );
  });

  test("never names the cap for a caller the cap does not bound", () => {
    expect(formatWatchWaited(600_000, 600_000, undefined)).toBe("Waited 600000ms (limit 600000ms)");
  });
});

describe("resolveWatchTimeoutMs", () => {
  // A worker's watch without a timeout is bounded by the worker wait limit
  // (it used to have no deadline, and a stuck command held a worker for
  // fifteen hours); its own timeout is not capped by the primary cap.
  test("a worker without a timeout waits up to the worker wait limit", () => {
    expect(resolveWatchTimeoutMs(undefined, "worker", 120_000, 1_800_000)).toBe(1_800_000);
    expect(resolveWatchTimeoutMs(undefined, "worker", 120_000, 300_000)).toBe(300_000);
    expect(resolveWatchTimeoutMs(600_000, "worker", 120_000, 1_800_000)).toBe(600_000);
  });

  test("a primary keeps the 30 s default and the cap", () => {
    expect(resolveWatchTimeoutMs(undefined, "primary", 120_000, 1_800_000)).toBe(30_000);
    expect(resolveWatchTimeoutMs(600_000, "primary", 120_000, 1_800_000)).toBe(120_000);
    expect(resolveWatchTimeoutMs(undefined, "primary", 10_000, 1_800_000)).toBe(10_000);
  });

  test("a worker explicit timeout never exceeds its configured wait cap", () => {
    expect(resolveWatchTimeoutMs(600_000, "worker", 120_000, 300_000)).toBe(300_000);
    expect(resolveWatchTimeoutMs(5_000, "worker", 120_000, 300_000)).toBe(5_000);
  });
});

describe("taskKillDeadlineText", () => {
  const startedAtMs = 1_700_000_000_000;
  const defaultNowMs = startedAtMs + 18 * 60_000;
  const running = (hardKill?: Record<string, unknown>) => ({
    status: "running",
    started_at: startedAtMs,
    ...(hardKill ? { hard_kill: hardKill } : {}),
  });

  test("names the default background limit, and for a worker that its waits move it", () => {
    const def = { limit_ms: 1_800_000, source: "default" };
    expect(taskKillDeadlineText(running(def), "primary", defaultNowMs)).toBe(
      "AFT kills this task at 2023-11-14 22:43:20Z, when it has run 30 minutes (its default background limit) unless you pass a longer `timeout`; about 12 minutes remain.",
    );
    const worker = taskKillDeadlineText(running(def), "worker", defaultNowMs);
    expect(worker).toBe(
      "AFT kills this task at 2023-11-14 22:43:20Z, when it has run 30 minutes (its current deadline). Keep watching to extend it, or set a longer `timeout` when launching a future command. About 12 minutes remain.",
    );
  });

  test("names an explicit timeout as the caller's, and a missing deadline as none", () => {
    expect(
      taskKillDeadlineText(
        running({ limit_ms: 45_000, source: "timeout" }),
        "worker",
        startedAtMs + 10_000,
      ),
    ).toBe(
      "AFT kills this task at 2023-11-14 22:14:05Z, when it has run 45s (the `timeout` you passed); about 35s remain.",
    );
    expect(taskKillDeadlineText(running(), "worker", defaultNowMs)).toBe(
      "This task has no kill deadline.",
    );
  });

  test("scope deadlines cannot be extended by worker waits", () => {
    for (const source of ["scope", "scoped_default"]) {
      const text = taskKillDeadlineText(running({ limit_ms: 1000, source }), "worker", startedAtMs);
      expect(text).toContain("fixed Linux task scope limit");
      expect(text).not.toContain("so it is not killed while you keep waiting");
    }
  });

  test("a remote task names its build-server phase instead of a missing deadline", () => {
    const queued = { ...running(), remote_phase_note: "queued on the runner (12 s)" };
    expect(taskKillDeadlineText(queued, "worker", defaultNowMs)).toBe(
      "Queued on the runner (12 s).",
    );
    const started = {
      ...running(),
      remote_phase_note: "the runner stops it 600 s after it started",
    };
    expect(taskKillDeadlineText(started, "primary", defaultNowMs)).toBe(
      "The runner stops it 600 s after it started.",
    );
  });

  test("remote progress keeps its approved punctuation in wait reminders", () => {
    for (const note of [
      "The remote job is uploading its files (14s so far).",
      "The remote job is waiting for a free build host (2m 10s so far): room available.",
      "The remote job is connecting to its build host (3s so far).",
    ]) {
      expect(taskKillDeadlineText({ ...running(), remote_phase_note: note }, "worker")).toBe(note);
    }
  });

  test("matches the Rust renderer's shared deadline wording fixture", () => {
    const fixture = JSON.parse(
      fs.readFileSync(
        new URL("../../../../spec/fixtures/bash-kill-deadline-parity.json", import.meta.url),
        "utf8",
      ),
    ) as {
      cases: Array<{
        name: string;
        started_at_ms: number;
        now_ms: number;
        limit_ms: number;
        source: string;
        role: WatchCallerRole;
        expected: string;
      }>;
    };
    for (const entry of fixture.cases) {
      expect(
        taskKillDeadlineText(
          {
            status: "running",
            started_at: entry.started_at_ms,
            hard_kill: { limit_ms: entry.limit_ms, source: entry.source },
          },
          entry.role,
          entry.now_ms,
        ),
      ).toBe(entry.expected);
    }
  });

  test("names the limit that killed a timed-out task, and says nothing for other ends", () => {
    expect(
      taskKillDeadlineText(
        {
          status: "timed_out",
          status_reason: "killed by AFT's default background limit of 30 minutes (exit 124)",
        },
        "worker",
      ),
    ).toBe("The task was killed by AFT's default background limit of 30 minutes (exit 124).");
    expect(taskKillDeadlineText({ status: "completed" }, "worker")).toBe("");
    expect(taskKillDeadlineText({ status: "unknown" }, "worker")).toBe("");
  });
});

describe("taskKillDeadlineWithinHandoffMargin", () => {
  test("keeps a worker waiting at or within five seconds of the task kill", () => {
    expect(
      taskKillDeadlineWithinHandoffMargin({
        status: "running",
        hard_kill: { limit_ms: 1_800_000 },
        elapsed_ms: 1_795_000,
      }),
    ).toBe(true);
    expect(
      taskKillDeadlineWithinHandoffMargin({
        status: "running",
        hard_kill: { limit_ms: 1_800_000 },
        elapsed_ms: 1_794_999,
      }),
    ).toBe(false);
    expect(
      taskKillDeadlineWithinHandoffMargin({
        status: "timed_out",
        hard_kill: { limit_ms: 1_800_000 },
        elapsed_ms: 1_800_000,
      }),
    ).toBe(false);
  });
});

describe("worker still-running texts", () => {
  test("a worker watch that ran out says the command still runs, for how long, and its tail", () => {
    const output = Array.from({ length: 30 }, (_, index) => `line ${index + 1}`).join("\n");
    const text = workerWatchStillRunning({
      taskId: "bash-1",
      waitedMs: 1_800_000,
      ranMs: 1_830_000,
      output: `${output}\n`,
    });
    expect(text).toContain("still running after 30 minutes of watching");
    expect(text).toContain("It has run for 1830s.");
    expect(text).toContain('Call bash_watch({ taskId: "bash-1" }) again to keep waiting');
    expect(text).toContain('bash_kill({ taskId: "bash-1" }) if it should have finished');
    expect(text).toContain("without timeoutMs a watch waits up to the worker wait limit");
    // Only the last 20 lines are shown.
    expect(text).toContain("Recent output:\nline 11\n");
    expect(text).not.toContain("line 10\n");
    expect(text.endsWith("line 30")).toBe(true);
  });

  test("a job that has not started is never called running, and the rest stays", () => {
    const watch = {
      taskId: "bash-1",
      waitedMs: 600_000,
      ranMs: 660_000,
      output: "",
    };
    const running = workerWatchStillRunning(watch);
    const waiting = workerWatchStillRunning({ ...watch, notStarted: true });
    expect(waiting).toStartWith("The command hasn't started yet, after 10 minutes of watching;");
    expect(waiting).toBe(
      running
        .replace("The command is still running after", "The command hasn't started yet, after")
        .replace(" It has run for 11 minutes.", ""),
    );
    expect(workerWatchStillRunning({ ...watch, completionOnly: true, notStarted: true })).toBe(
      workerWatchStillRunning({ ...watch, completionOnly: true }).replace(
        " It has run for 11 minutes.",
        "",
      ),
    );
    expect(watchTimeoutSteer()).toStartWith("The command is still running; this is not a failure.");
    expect(watchTimeoutSteer(true)).toBe(
      watchTimeoutSteer().replace("is still running", "hasn't started yet"),
    );
    expect(formatWatchWaited(8_451, 8_400, undefined, true, true)).toBe(
      "Not started yet after 8451ms of waiting (limit 8400ms)",
    );
    expect(formatWatchWaited(8_451, 8_400, undefined, false, true)).toBe(
      "Waited 8451ms (limit 8400ms)",
    );
  });

  test("Pi spellings and an empty output are honoured", () => {
    const text = workerWatchStillRunning({
      taskId: "bash-2",
      waitedMs: 90_000,
      ranMs: undefined,
      output: "",
      taskIdArg: "task_id",
      timeoutParam: "timeout_ms",
    });
    expect(text).toContain("after 90s of watching");
    expect(text).toContain('bash_watch({ task_id: "bash-2" })');
    expect(text).toContain("without timeout_ms");
    expect(text).not.toContain("It has run for");
    expect(text.endsWith("No output yet.")).toBe(true);
  });

  test("durations read as minutes when whole, else seconds", () => {
    expect(formatWaitDuration(60_000)).toBe("1 minute");
    expect(formatWaitDuration(2_700_000)).toBe("45 minutes");
    expect(formatWaitDuration(1_500)).toBe("1.5s");
  });

  test("the background note tells the worker how to continue a bounded watch", () => {
    const note = workerBackgroundTaskNote("bash-3");
    expect(note).toContain('bash_watch({ taskId: "bash-3" })');
    expect(note).toContain(
      "Omit the wait duration. If the task is still running when the watch returns, watch again or stop it with bash_kill.",
    );
    expect(note).not.toContain("waits until the command finishes");
  });

  test("a subagent that is woken later reads so", () => {
    const note =
      '\n\nNOTE (subagent session): Continue with other work if you have it. If your answer needs this result, call bash_watch({ taskId: "bash-3" }) before you return to the parent. If you end your turn first, the result wakes you when the command finishes, and your parent gets that later answer too.';
    // AFT's own replies, without the part that says the opposite.
    for (const [reply, kept] of [
      [
        'Background task started: bash-3. It won\'t wake you when it finishes, so wait for it before you report a result; use bash_status({ taskId: "bash-3" }) to inspect output.',
        'Background task started: bash-3. Use bash_status({ taskId: "bash-3" }) to inspect output.',
      ],
      [
        "bash-3 is still running. It won't wake you when it finishes. Wait for it again.",
        "bash-3 is still running. Wait for it again.",
      ],
      ["Command output", "Command output"],
    ]) {
      expect(withWokenWorkerNote(reply, "bash-3")).toBe(kept + note);
    }
  });
});

describe("watch polling", () => {
  test("the poll interval backs off as the wait grows", () => {
    expect(watchPollDelayMs(0)).toBe(100);
    expect(watchPollDelayMs(10_000)).toBe(250);
    expect(watchPollDelayMs(60_000)).toBe(500);
    expect(watchPollDelayMs(600_000)).toBe(1_000);
  });

  test("an abort ends a pending sleep at once", async () => {
    const controller = new AbortController();
    const started = performance.now();
    const sleeping = abortableSleep(60_000, controller.signal);
    controller.abort();
    await sleeping;
    expect(performance.now() - started).toBeLessThan(1_000);
  });
});

describe("maybeAppendConflictsHint", () => {
  test("appends hint on real git-merge conflict output", () => {
    const output = [
      "Auto-merging packages/opencode-plugin/src/index.ts",
      "CONFLICT (content): Merge conflict in packages/opencode-plugin/src/index.ts",
      "Automatic merge failed; fix conflicts and then commit the result.",
    ].join("\n");
    expect(maybeAppendConflictsHint(output)).toContain("[Hint] Use aft_conflicts");
  });

  test("appends hint on rebase conflict output", () => {
    const output = [
      "error: could not apply 0e3f4a2... feat: add foo",
      "Automatic merge failed; fix conflicts and then commit the result.",
    ].join("\n");
    expect(maybeAppendConflictsHint(output)).toContain("[Hint] Use aft_conflicts");
  });

  // The trigger string appears verbatim in many docs/READMEs. The hint must NOT
  // fire just because someone cat'd a README in a non-git directory.
  test("does NOT append hint when marker appears alone (e.g. README excerpt)", () => {
    const output =
      "When git can't merge automatically, you'll see:\n\n" +
      "  Automatic merge failed; fix conflicts and then commit the result.\n\n" +
      "This means you need to resolve the conflict manually.";
    expect(maybeAppendConflictsHint(output)).toBe(output);
  });

  test("does NOT fire on mid-line CONFLICT substring", () => {
    const output = "we documented: Automatic merge failed; fix conflicts. (see CONFLICT (3) below)";
    expect(maybeAppendConflictsHint(output)).toBe(output);
  });

  test("does NOT append hint when output is unrelated to git", () => {
    const output = "hello world\n+0/-0\nlinting passed.";
    expect(maybeAppendConflictsHint(output)).toBe(output);
  });

  test("does NOT append hint when output is empty", () => {
    expect(maybeAppendConflictsHint("")).toBe("");
  });
});

describe("commandInvokesCodeSearch", () => {
  const positives = [
    'grep -nE "x" src/',
    "grep foo file.ts | head",
    "rg -n pat",
    "cd packages/x && grep -rn foo .",
    "cd \"my dir\" && rg 'p' .",
    '"grep" -n pat file',
    "grep pat file || true",
    'grep "a|b" file | head',
    // grep leading a non-first statement must still nudge (the reported bug):
    "cd x; grep foo",
    "false || grep pat",
    "cd ~/proj && echo '=== marker ===' && grep -rn foo src/ | head -20",
    "cd ~/proj\necho '=== marker ==='\ngrep -rn foo src/ | head -20",
  ];

  const negatives = [
    "bun test | grep fail",
    "cargo build 2>&1 | rg error",
    "echo hi | grep h",
    "make test | grep -i pass",
    "ls -la",
    "FOO=1 grep pat file",
    "2>&1 grep pat",
    'cd "unclosed && grep foo',
    // grep only as a downstream filter across statements must not nudge:
    "cd x && bun test | grep fail",
    "echo 'grep is mentioned here' && ls",
  ];

  for (const command of positives) {
    test(`positive: ${command}`, () => {
      expect(commandInvokesCodeSearch(command)).toBe(true);
    });
  }

  for (const command of negatives) {
    test(`negative: ${command}`, () => {
      expect(commandInvokesCodeSearch(command)).toBe(false);
    });
  }
});

describe("maybeAppendGrepSearchHint", () => {
  let projectRoot: string;

  beforeAll(() => {
    projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    const src = path.join(projectRoot, "src");
    fs.mkdirSync(src);
    const old = new Date(Date.now() - 61_000);
    fs.utimesSync(src, old, old);
  });

  afterAll(() => fs.rmSync(projectRoot, { recursive: true, force: true }));

  test("appends aft_search hint for a leading grep when aft_search is registered", () => {
    const result = maybeAppendGrepSearchHint("matches", "grep foo file.ts", true);
    expect(result).toBe(`matches\n\n${AFT_SEARCH_HINT}`);
  });

  test("appends grep-tool hint for a leading grep when aft_search is not registered", () => {
    const result = maybeAppendGrepSearchHint("matches", "grep foo file.ts", false);
    expect(result).toBe(`matches\n\n${GREP_TOOL_HINT}`);
  });

  test("does NOT append for a piped filtering grep", () => {
    const output = "failure details";
    expect(maybeAppendGrepSearchHint(output, "bun test | grep fail", true)).toBe(output);
    expect(maybeAppendGrepSearchHint(output, "bun test | grep fail", false)).toBe(output);
  });

  test("does NOT append when output is empty", () => {
    expect(maybeAppendGrepSearchHint("", "grep foo file.ts", true)).toBe("");
  });

  test("does NOT double-append an existing grep search hint", () => {
    const output = `matches\n\n${AFT_SEARCH_HINT}`;
    expect(maybeAppendGrepSearchHint(output, "grep foo file.ts", true)).toBe(output);
  });

  test("does NOT append when grep targets only paths outside projectRoot", () => {
    const output = "config line";
    expect(
      maybeAppendGrepSearchHint(
        output,
        "grep -A6 '\"semantic\"' ~/.pi/agent/aft.jsonc",
        true,
        projectRoot,
      ),
    ).toBe(output);
    expect(
      maybeAppendGrepSearchHint(output, "grep x ~/.config/opencode/aft.jsonc", true, projectRoot),
    ).toBe(output);
    expect(maybeAppendGrepSearchHint(output, "grep foo /etc/hosts", true, projectRoot)).toBe(
      output,
    );
  });

  test("appends when grep has no explicit path operand (searches project cwd)", () => {
    const result = maybeAppendGrepSearchHint("hits", "grep -rn foo", true, projectRoot);
    expect(result).toBe(`hits\n\n${AFT_SEARCH_HINT}`);
  });

  // A `$VAR` target carries no slash, so the operand collector used to see a
  // path-less grep and nudge toward aft_search for a target it could not
  // resolve (a log file under the storage dir, in the field). An unknowable
  // target must suppress; a dynamic PATTERN with a real in-project path must
  // not (the control keeps the nudge honest).
  test("does NOT append when the grep target is a shell variable", () => {
    const output = "log lines";
    expect(
      maybeAppendGrepSearchHint(
        output,
        'L=~/.local/share/x/logs/a.log; grep -n "abc123" $L | tail -8 | cut -c1-230',
        true,
        projectRoot,
      ),
    ).toBe(output);
    expect(maybeAppendGrepSearchHint(output, "grep -rn foo $DIR", true, projectRoot)).toBe(output);
    expect(maybeAppendGrepSearchHint("hits", "grep $PAT ./src", true, projectRoot)).toBe(
      `hits\n\n${AFT_SEARCH_HINT}`,
    );
  });

  test("appends when grep includes an in-project relative path", () => {
    const result = maybeAppendGrepSearchHint("hits", "grep foo ./src", true, projectRoot);
    expect(result).toBe(`hits\n\n${AFT_SEARCH_HINT}`);
  });

  test("does NOT append when grep is buried after other statements and paths are outside", () => {
    const output = "ok";
    expect(
      maybeAppendGrepSearchHint(output, "cd x && echo y && grep z ~/outside/f", true, projectRoot),
    ).toBe(output);
  });

  test("does NOT append when a cd into another repo precedes a relative-path grep (#issue)", () => {
    // The bug: `cd <other-repo> && grep foo tools/bash.ts` resolved the relative
    // operand against the SESSION root, looked in-project, and fired — even though
    // the grep runs in a different repo aft_search can't search.
    const output = "match in another repo";
    expect(
      maybeAppendGrepSearchHint(
        output,
        "cd /other/repo/src && grep -n foo tools/bash.ts",
        true,
        projectRoot,
      ),
    ).toBe(output);
    // Multi-line cd;…;grep form (as a host may send it).
    expect(
      maybeAppendGrepSearchHint(
        output,
        "cd /other/repo\necho scanning\ngrep -n foo tools/bash.ts",
        true,
        projectRoot,
      ),
    ).toBe(output);
  });

  test("still appends when a cd stays inside the project, then greps a relative path", () => {
    const result = maybeAppendGrepSearchHint("hits", "cd src && grep -n foo .", true, projectRoot);
    expect(result).toBe(`hits\n\n${AFT_SEARCH_HINT}`);
  });

  test("does NOT append when cd target is dynamic (cwd unknown → cannot confirm in-project)", () => {
    const output = "match";
    expect(
      maybeAppendGrepSearchHint(output, "cd $DIR && grep -n foo file.ts", true, projectRoot),
    ).toBe(output);
  });

  test("resolves explicit workdirs separately from the indexed project boundary", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-cwd-"));
    const outside = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-outside-"));
    try {
      const workdir = path.join(root, "nested");
      const target = path.join(workdir, "target");
      fs.mkdirSync(target, { recursive: true });
      fs.mkdirSync(path.join(outside, "target"));
      fs.writeFileSync(path.join(root, "target"), "foo\n");
      const old = new Date(Date.now() - 61_000);
      fs.utimesSync(target, old, old);
      fs.utimesSync(path.join(outside, "target"), old, old);
      for (const cwd of ["nested", workdir]) {
        expect(maybeAppendGrepSearchHint("hit", "rg foo target", true, root, undefined, cwd)).toBe(
          `hit\n\n${AFT_SEARCH_HINT}`,
        );
      }
      expect(
        maybeAppendGrepSearchHint("hit", "rg foo target", true, root, undefined, outside),
      ).toBe("hit");
      expect(
        maybeAppendGrepSearchHint("hit", "cd .. && rg foo target", true, root, undefined, workdir),
      ).toBe("hit");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
      fs.rmSync(outside, { recursive: true, force: true });
    }
  });

  test("does NOT append when grep path operand is dynamic", () => {
    const output = "match";
    expect(maybeAppendGrepSearchHint(output, 'grep x "$HOME/foo"', true, projectRoot)).toBe(output);
    expect(maybeAppendGrepSearchHint(output, 'grep x "$HOME/foo"', true)).toBe(output);
    expect(maybeAppendGrepSearchHint(output, "grep x '$PROJECT/foo'", true, projectRoot)).toBe(
      output,
    );
  });

  test("appends when mixed operands include an in-project path", () => {
    const result = maybeAppendGrepSearchHint(
      "hits",
      "grep -f ~/pat.txt foo src/",
      true,
      projectRoot,
    );
    expect(result).toBe(`hits\n\n${AFT_SEARCH_HINT}`);
  });

  test("preserves always-nudge behavior when projectRoot is empty or undefined", () => {
    const output = "hits";
    expect(maybeAppendGrepSearchHint(output, "grep x src/file.ts", true)).toBe(
      `${output}\n\n${AFT_SEARCH_HINT}`,
    );
    expect(maybeAppendGrepSearchHint(output, "grep x src/file.ts", true, "")).toBe(
      `${output}\n\n${AFT_SEARCH_HINT}`,
    );
    expect(maybeAppendGrepSearchHint(output, "grep x src/file.ts", true, "   ")).toBe(
      `${output}\n\n${AFT_SEARCH_HINT}`,
    );
  });

  test("suppresses a piped grep targeting an in-project file", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    try {
      fs.mkdirSync(path.join(root, "src"));
      const file = path.join(root, "src/app.ts");
      fs.writeFileSync(file, "foo\n");
      const old = new Date(Date.now() - 61_000);
      fs.utimesSync(file, old, old);
      expect(maybeAppendGrepSearchHint("hit", "grep -n foo src/app.ts | head -5", true, root)).toBe(
        "hit",
      );
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("keeps the lecture for a piped old in-project directory search", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    try {
      const src = path.join(root, "src");
      fs.mkdirSync(src);
      fs.writeFileSync(path.join(src, "app.ts"), "foo\n");
      const old = new Date(Date.now() - 61_000);
      fs.utimesSync(src, old, old);
      expect(maybeAppendGrepSearchHint("hit", "grep -n foo src | head -5", true, root)).toContain(
        AFT_SEARCH_HINT,
      );
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("suppresses a piped grep targeting a fresh in-project file", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    try {
      fs.mkdirSync(path.join(root, "src"));
      fs.writeFileSync(path.join(root, "src/app.ts"), "foo\n");
      expect(maybeAppendGrepSearchHint("hit", "grep -n foo src/app.ts | head -5", true, root)).toBe(
        "hit",
      );
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("suppresses a piped grep targeting only a nonexistent in-project path", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    try {
      expect(maybeAppendGrepSearchHint("hit", "rg -n foo missing.ts", true, root)).toBe("hit");
      expect(
        maybeAppendGrepSearchHint("hit", "grep -n foo src/missing.ts | head -5", true, root),
      ).toBe("hit");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("suppresses a multi-operand grep when any operand is an existing file", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    try {
      const src = path.join(root, "src");
      fs.mkdirSync(src);
      fs.writeFileSync(path.join(src, "app.ts"), "foo\n");
      const old = new Date(Date.now() - 61_000);
      fs.utimesSync(src, old, old);
      expect(
        maybeAppendGrepSearchHint("hit", "grep -n foo src/app.ts src/ | head -5", true, root),
      ).toBe("hit");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});

describe("shell token backslashes", () => {
  for (const platform of ["linux", "win32"] as const) {
    describe(platform, () => {
      test.each([
        [String.raw`"a\b"`, String.raw`a\b`],
        [String.raw`"a\"b"`, 'a"b'],
        [String.raw`"a\$b"`, "a$b"],
        ['"a\\`b"', "a`b"],
        [String.raw`"a\\b"`, String.raw`a\b`],
        ['"a\\\nb"', "ab"],
      ])("decodes %s as %s inside double quotes", (command, expected) => {
        expect(readShellToken(command, 0, platform)).toEqual({
          token: expected,
          end: command.length,
        });
      });
    });
  }

  test("POSIX backslashes escape spaces outside quotes", () => {
    expect(readShellToken(String.raw`a\ b`, 0, "linux")).toEqual({ token: "a b", end: 4 });
    expect(commandInvokesCodeSearch(String.raw`r\g foo .`, "linux")).toBe(true);
  });

  test("Windows backslashes stay literal outside quotes, including a trailing separator", () => {
    const command = "C:\\a\\b\\";
    expect(readShellToken(command, 0, "win32")).toEqual({
      token: command,
      end: command.length,
    });
    expect(commandInvokesCodeSearch(String.raw`r\g foo .`, "win32")).toBe(false);
  });
});

describe("maybeAppendGrepSearchHint — Windows path operands", () => {
  test("matches the Windows path table with existing files and old directory controls", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-win32-"));
    const projectRoot = String.raw`C:\Users\dev\proj`;
    const src = path.join(root, "src");
    const crateSrc = path.join(root, "crates/as-run/src");
    const statSync = fs.statSync;
    try {
      fs.mkdirSync(src);
      fs.mkdirSync(crateSrc, { recursive: true });
      fs.mkdirSync(path.join(root, "app"));
      fs.writeFileSync(path.join(root, "app/Cargo.toml"), "foo\n");
      fs.writeFileSync(path.join(crateSrc, "zone.rs"), "foo\n");
      const old = new Date(Date.now() - 61_000);
      for (const dir of [src, crateSrc, root]) fs.utimesSync(dir, old, old);
      expect(statSync(src).isDirectory()).toBe(true);
      expect(statSync(crateSrc).isDirectory()).toBe(true);

      // Map Windows paths to real host fixtures so directory existence and age
      // are checked even when the test runs on macOS or Linux.
      const stats = spyOn(fs, "statSync").mockImplementation((resolved) => {
        const relative = path.win32.relative(projectRoot, String(resolved));
        return statSync(path.join(root, ...relative.split("\\")));
      });
      try {
        const cases = [
          ["rg -n foo crates/as-run/src", true],
          ["rg -n foo crates/as-run/src/zone.rs", false],
          [String.raw`rg -n foo "C:\Users\dev\elsewhere\CHANGELOG.md"`, false],
          [String.raw`rg -n foo C:\Users\dev\elsewhere\CHANGELOG.md`, false],
          ["rg -n foo C:/Users/dev/elsewhere/CHANGELOG.md", false],
          [String.raw`rg -n foo C:\Users\dev\proj\app\Cargo.toml`, false],
          [String.raw`rg -n foo "C:\Users\dev\proj\app\Cargo.toml"`, false],
          ["rg -n foo C:/Users/dev/proj/app/Cargo.toml", false],
          ["cd C:/Users/dev/elsewhere && rg -n foo .", false],
          [String.raw`cd C:\Users\dev\elsewhere && rg -n foo .`, false],
          [String.raw`rg -n foo D:\elsewhere\f.md`, false],
          [String.raw`rg -n foo C:\Users\dev\proj\missing.ts`, false],
          [String.raw`rg -n foo C:\Users\dev\proj\src`, true],
          [String.raw`rg -n foo "C:\Users\dev\proj\src"`, true],
          [String.raw`rg -n foo C:\Users\dev\proj\src\| head -5`, true],
          [String.raw`rg -n foo C:\Users\dev\proj\src\; echo done`, true],
          [String.raw`rg -n foo C:\Users\dev\proj\src\&& echo done`, true],
          ["rg -n foo missing.ts src\\", true],
          ["cd src && rg -n foo .", true],
          ["rg -n foo .", true],
        ] as const;
        for (const [command, nudges] of cases) {
          expect(
            maybeAppendGrepSearchHint("hit", command, false, projectRoot, "win32"),
            command,
          ).toBe(nudges ? `hit\n\n${GREP_TOOL_HINT}` : "hit");
        }
        for (const cwd of ["app", path.win32.join(projectRoot, "app")]) {
          expect(
            maybeAppendGrepSearchHint("hit", "rg foo .", false, projectRoot, "win32", cwd),
          ).toBe("hit");
        }
        expect(
          maybeAppendGrepSearchHint(
            "hit",
            "rg foo .",
            false,
            projectRoot,
            "win32",
            String.raw`C:\Users\dev\elsewhere`,
          ),
        ).toBe("hit");
        expect(stats).toHaveBeenCalledWith(path.win32.join(projectRoot, "src"));
        expect(stats).toHaveBeenCalledWith(path.win32.join(projectRoot, "app"));
        expect(stats).toHaveBeenCalledWith(path.win32.join(projectRoot, "app/Cargo.toml"));
      } finally {
        stats.mockRestore();
      }
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});

describe("maybeAppendGrepSearchHint — redirection operand scan terminates", () => {
  // Regression: collectPathOperands looped forever when a grep statement
  // contained a redirection (`2>/dev/null`). readShellToken parks on `>` and
  // returns an empty token without advancing, so the operand `while` spun
  // without progress and blocked the event loop (hung the host). A reaching
  // value (not a timeout) here proves the scan now terminates.
  let PROJECT_ROOT: string;

  beforeAll(() => {
    PROJECT_ROOT = fs.mkdtempSync(path.join(os.tmpdir(), "aft-bash-hints-"));
    const src = path.join(PROJECT_ROOT, "src");
    fs.mkdirSync(src);
    const old = new Date(Date.now() - 61_000);
    fs.utimesSync(src, old, old);
  });

  afterAll(() => fs.rmSync(PROJECT_ROOT, { recursive: true, force: true }));

  test("the reported hang command returns instead of looping", () => {
    const command = [
      "cd ~/proj/packages/plugin",
      'echo "=== does it PREPEND or APPEND? synthetic? ==="',
      'grep -rnE "synthetic|unshift|push\\(|role:\\s*\\"user\\"|parts\\.push|\\.text \\+=|ctx-search-hint|messages\\.splice" src/hooks/auto-search-hint.ts 2>/dev/null | head -25',
      'echo ""',
      "ls src/hooks/auto-search*.ts 2>/dev/null",
    ].join("\n");
    // Must return (terminate); value itself is not the point.
    const out = maybeAppendGrepSearchHint("matches found", command, true, PROJECT_ROOT);
    expect(typeof out).toBe("string");
  });

  test("grep with redirection still collects the in-project path operand (hint fires)", () => {
    const command = "grep -rn foo src 2>/dev/null";
    const out = maybeAppendGrepSearchHint("hit", command, true, PROJECT_ROOT);
    expect(out).toContain(AFT_SEARCH_HINT);
  });

  test("grep with redirection to an out-of-project path is suppressed", () => {
    const command = "grep -rn foo /etc/hosts 2>/dev/null";
    const out = maybeAppendGrepSearchHint("hit", command, true, PROJECT_ROOT);
    expect(out).toBe("hit");
  });

  test("grep redirection with no path operand (recursive cwd) still fires", () => {
    const command = "grep -rn foo 2>/dev/null";
    const out = maybeAppendGrepSearchHint("hit", command, true, PROJECT_ROOT);
    expect(out).toContain(AFT_SEARCH_HINT);
  });
});

describe("maybeAppendGrepSearchHint — directory changed this millisecond", () => {
  test("a sub-millisecond-newer mtime counts as fresh, a later one does not", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "aft-hint-mtime-"));
    const dir = path.join(root, "app");
    fs.mkdirSync(dir);
    const now = 1_800_000_000_000;
    const clock = spyOn(Date, "now").mockReturnValue(now);
    try {
      // The filesystem keeps sub-millisecond mtimes; Date.now() is whole ms.
      fs.utimesSync(dir, new Date(now), (now + 0.6) / 1000);
      expect(maybeAppendGrepSearchHint("hit", "rg foo app", false, root)).toBe("hit");
      fs.utimesSync(dir, new Date(now), (now + 5_000) / 1000);
      expect(maybeAppendGrepSearchHint("hit", "rg foo app", false, root)).not.toBe("hit");
    } finally {
      clock.mockRestore();
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
