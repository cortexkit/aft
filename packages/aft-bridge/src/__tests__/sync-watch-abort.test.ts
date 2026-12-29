/// <reference path="../bun-test.d.ts" />
import { describe, expect, test } from "bun:test";
import { createSyncWatchAbortStore } from "../sync-watch-abort.js";

describe("sync-watch-abort", () => {
  test("signalSyncWatchAbort sets the abort flag for a session", () => {
    const { isSyncWatchAborted, signalSyncWatchAbort } = createSyncWatchAbortStore();
    expect(isSyncWatchAborted("session-1")).toBe(false);
    signalSyncWatchAbort("session-1");
    expect(isSyncWatchAborted("session-1")).toBe(true);
  });

  test("clearSyncWatchAbort clears the abort flag", () => {
    const { clearSyncWatchAbort, isSyncWatchAborted, signalSyncWatchAbort } =
      createSyncWatchAbortStore();
    signalSyncWatchAbort("session-1");
    expect(isSyncWatchAborted("session-1")).toBe(true);
    clearSyncWatchAbort("session-1");
    expect(isSyncWatchAborted("session-1")).toBe(false);
  });

  test("abort flags are per-session", () => {
    const { isSyncWatchAborted, signalSyncWatchAbort } = createSyncWatchAbortStore();
    signalSyncWatchAbort("session-1");
    expect(isSyncWatchAborted("session-1")).toBe(true);
    expect(isSyncWatchAborted("session-2")).toBe(false);
  });

  test("undefined sessionID uses default key", () => {
    const { isSyncWatchAborted, signalSyncWatchAbort } = createSyncWatchAbortStore();
    signalSyncWatchAbort(undefined);
    expect(isSyncWatchAborted(undefined)).toBe(true);
    expect(isSyncWatchAborted("session-1")).toBe(false);
  });

  test("isSyncWatchAborted does not clear the flag", () => {
    const { isSyncWatchAborted, signalSyncWatchAbort } = createSyncWatchAbortStore();
    signalSyncWatchAbort("session-1");
    expect(isSyncWatchAborted("session-1")).toBe(true);
    expect(isSyncWatchAborted("session-1")).toBe(true);
  });

  test("__resetSyncWatchAbortForTests clears all flags", () => {
    const { __resetSyncWatchAbortForTests, isSyncWatchAborted, signalSyncWatchAbort } =
      createSyncWatchAbortStore();
    signalSyncWatchAbort("session-1");
    signalSyncWatchAbort("session-2");
    __resetSyncWatchAbortForTests();
    expect(isSyncWatchAborted("session-1")).toBe(false);
    expect(isSyncWatchAborted("session-2")).toBe(false);
  });

  test("a listener hears the signals of its session until it is removed", () => {
    const { isSyncWatchAborted, onSyncWatchAbort, signalSyncWatchAbort } =
      createSyncWatchAbortStore();
    const heard: boolean[] = [];
    const remove = onSyncWatchAbort("session-1", () => heard.push(isSyncWatchAborted("session-1")));
    signalSyncWatchAbort("session-2");
    expect(heard).toEqual([]);
    // The flag is set before the listener runs.
    signalSyncWatchAbort("session-1");
    expect(heard).toEqual([true]);
    remove();
    signalSyncWatchAbort("session-1");
    expect(heard).toEqual([true]);
  });

  test("stores isolate overlapping session IDs", () => {
    const first = createSyncWatchAbortStore();
    const second = createSyncWatchAbortStore();
    first.signalSyncWatchAbort("session-1");
    expect(first.isSyncWatchAborted("session-1")).toBe(true);
    expect(second.isSyncWatchAborted("session-1")).toBe(false);
  });
});
