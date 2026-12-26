import { describe, expect, test } from "bun:test";
import { BinaryBridge } from "../bridge.js";

type PendingForTest = {
  resolve: (value: Record<string, unknown>) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
  command: string;
};

function internals(bridge: BinaryBridge): {
  pending: Map<string, PendingForTest>;
  processStdoutLine(line: string): void;
  onStdoutData(data: string): void;
} {
  return bridge as unknown as {
    pending: Map<string, PendingForTest>;
    processStdoutLine(line: string): void;
    onStdoutData(data: string): void;
  };
}

let nextId = 1;

function enqueuePending(bridge: BinaryBridge, command: string, id = `bg-test-${nextId++}`): string {
  const timer = setTimeout(() => {}, 10_000);
  timer.unref();
  internals(bridge).pending.set(id, {
    command,
    timer,
    resolve: () => {},
    reject: (error) => {
      throw error;
    },
  });
  return id;
}

function deliverResponse(
  bridge: BinaryBridge,
  command: string,
  payload: Record<string, unknown>,
): void {
  const id = enqueuePending(bridge, command);
  internals(bridge).processStdoutLine(JSON.stringify({ id, ...payload }));
}

function completionFrame(
  taskId: string,
  status: "completed" | "failed" | "killed" | "timed_out" | "fate_unknown" = "completed",
): string {
  return JSON.stringify({
    type: "bash_completed",
    task_id: taskId,
    session_id: "session-1",
    status,
    exit_code: status === "completed" ? 0 : null,
    command: "echo done",
  });
}

describe("BinaryBridge background task accounting", () => {
  test("tracks running bash task_id responses and removes them on completion frames", () => {
    const bridge = new BinaryBridge("/tmp/aft-does-not-need-to-exist", process.cwd());

    deliverResponse(bridge, "bash", { success: true, task_id: "bash-running", status: "running" });

    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);

    internals(bridge).processStdoutLine(completionFrame("bash-running"));

    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });

  test("removes tracked tasks on terminal status and kill responses", () => {
    const bridge = new BinaryBridge("/tmp/aft-does-not-need-to-exist", process.cwd());

    deliverResponse(bridge, "bash", { success: true, task_id: "bash-status", status: "running" });
    deliverResponse(bridge, "bash_status", {
      success: true,
      task_id: "bash-status",
      status: "failed",
    });
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);

    deliverResponse(bridge, "bash", { success: true, task_id: "bash-kill", status: "running" });
    deliverResponse(bridge, "bash_kill", {
      success: true,
      task_id: "bash-kill",
      status: "killed",
    });
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);

    deliverResponse(bridge, "bash", { success: true, task_id: "bash-timeout", status: "running" });
    internals(bridge).processStdoutLine(completionFrame("bash-timeout", "timed_out"));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);

    deliverResponse(bridge, "bash", { success: true, task_id: "bash-orphan", status: "running" });
    internals(bridge).processStdoutLine(completionFrame("bash-orphan", "fate_unknown"));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });

  test("accounts for spawn before resolving when completion arrives in the same stdout chunk", () => {
    const bridge = new BinaryBridge("/tmp/aft-does-not-need-to-exist", process.cwd());
    const id = enqueuePending(bridge, "bash", "spawn-race");

    internals(bridge).onStdoutData(
      `${JSON.stringify({ id, success: true, task_id: "bash-race", status: "running" })}\n${completionFrame("bash-race")}\n`,
    );

    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });

  test("accepts camelCase taskId on defensive bash response parsing", () => {
    const bridge = new BinaryBridge("/tmp/aft-does-not-need-to-exist", process.cwd());

    deliverResponse(bridge, "bash", { success: true, taskId: "bash-camel", status: "running" });
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);

    internals(bridge).processStdoutLine(completionFrame("bash-camel", "completed"));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });
});

describe("BinaryBridge background task accounting for watched tasks", () => {
  function watchFrame(taskId: string, extra: Record<string, unknown> = {}): string {
    return JSON.stringify({
      type: "bash_pattern_match",
      task_id: taskId,
      session_id: "session-1",
      watch_id: "watch-1",
      match_text: "READY",
      match_offset: 0,
      context: "READY",
      once: true,
      reason: "pattern_match",
      ...extra,
    });
  }

  function watchedBridge(taskId: string): BinaryBridge {
    const bridge = new BinaryBridge("/tmp/aft-does-not-need-to-exist", process.cwd());
    deliverResponse(bridge, "bash", { success: true, task_id: taskId, status: "running" });
    return bridge;
  }

  test("a watch that reports the task's exit ends the task and releases the event loop", () => {
    const bridge = watchedBridge("bash-watched");
    const child = { held: true, ref() {}, unref() {} };
    child.ref = () => {
      child.held = true;
    };
    child.unref = () => {
      child.held = false;
    };
    (bridge as unknown as { process: unknown }).process = child;

    internals(bridge).processStdoutLine(
      watchFrame("bash-watched", { watch_id: "exit", reason: "task_exit" }),
    );

    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
    expect(child.held).toBe(false);
  });

  test("the last batch of a line watch ends the task, an earlier batch does not", () => {
    const bridge = watchedBridge("bash-lines");
    const batch = {
      lines: [],
      dropped_lines: 1,
      first_dropped_offset: 0,
      first_dropped_stream: "stdout",
      skipped_long_lines: 0,
    };
    internals(bridge).processStdoutLine(watchFrame("bash-lines", { once: false, batch }));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);
    internals(bridge).processStdoutLine(
      watchFrame("bash-lines", { once: false, batch: { ...batch, terminal_summary: true } }),
    );
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });

  test("a match keeps a running task, and its confirmation ends a task that has exited", () => {
    const bridge = watchedBridge("bash-matched");
    internals(bridge).processStdoutLine(watchFrame("bash-matched"));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);

    const ack = (task_settled: boolean) =>
      deliverResponse(bridge, "bash_ack_completions", {
        success: true,
        acked_task_ids: [],
        acked_matches: [
          { task_id: "bash-matched", watch_id: "watch-1", watch_removed: true, task_settled },
        ],
      });
    ack(false);
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);
    ack(true);
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });
});

describe("BinaryBridge background task accounting on bridge death", () => {
  function deathInternals(bridge: BinaryBridge): {
    killHungChild(attribution: string, sessionId: string | undefined): void;
    handleCrash(cause?: Error): void;
    rejectAllPending(error: Error): void;
  } {
    return bridge as unknown as {
      killHungChild(attribution: string, sessionId: string | undefined): void;
      handleCrash(cause?: Error): void;
      rejectAllPending(error: Error): void;
    };
  }

  test("crash clears outstanding task ids so the bridge does not stay pinned forever", () => {
    // A crash abandons every removal hook (foreground polls rejected, no
    // completion frame from a dead child). Without clearing, the phantom ids
    // pin the bridge against idle eviction permanently — defeating the
    // idle-eviction feature.
    const bridge = new BinaryBridge("/bin/false", { autoRestart: false });
    deliverResponse(bridge, "bash", {
      success: true,
      task_id: "bash-crash1",
      status: "running",
    });
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);

    deathInternals(bridge).handleCrash(new Error("boom"));
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });

  test("hang watchdog kill clears outstanding task ids", () => {
    const bridge = new BinaryBridge("/bin/false", { autoRestart: false });
    deliverResponse(bridge, "bash", {
      success: true,
      task_id: "bash-timeout1",
      status: "running",
    });
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(true);

    deathInternals(bridge).killHungChild("test attribution", undefined);
    expect(bridge.hasOutstandingBackgroundTasks()).toBe(false);
  });
});
