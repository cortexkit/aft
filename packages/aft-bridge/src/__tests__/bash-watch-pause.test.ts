/// <reference path="../bun-test.d.ts" />
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { watchClock } from "../bash-hints.js";
import { BashReminderFreshness } from "../bash-reminder-freshness.js";
import { pauseForWatchNews, statusRecheckMs } from "../bash-watch-pause.js";
import { createSyncWatchAbortStore } from "../sync-watch-abort.js";

const TASK = "bash-watched";
const SESSION = "session-watched";

const realSleep = watchClock.sleep;
/** Length of each sleep, and whether news ended it. */
let sleeps: Array<{ ms: number; woken: boolean }>;
/** What happens during the next sleep. */
let duringSleep: () => void;

beforeEach(() => {
  sleeps = [];
  duringSleep = () => {};
  watchClock.sleep = async (ms, signal) => {
    duringSleep();
    sleeps.push({ ms, woken: signal?.aborted === true });
  };
});

afterEach(() => {
  watchClock.sleep = realSleep;
});

/** The news sources of one wait, with a count of the listeners they hold. */
function newsSources() {
  const freshness = new BashReminderFreshness();
  const store = createSyncWatchAbortStore();
  const controller = new AbortController();
  const { signal } = controller;
  let listeners = 0;
  let registered = 0;
  const counted = (remove: () => void) => {
    listeners += 1;
    registered += 1;
    return () => {
      listeners -= 1;
      remove();
    };
  };
  const addToSignal = signal.addEventListener.bind(signal);
  const removeFromSignal = signal.removeEventListener.bind(signal);
  signal.addEventListener = ((...args: Parameters<typeof addToSignal>) => {
    listeners += 1;
    registered += 1;
    addToSignal(...args);
  }) as typeof signal.addEventListener;
  signal.removeEventListener = ((...args: Parameters<typeof removeFromSignal>) => {
    listeners -= 1;
    removeFromSignal(...args);
  }) as typeof signal.removeEventListener;
  return {
    freshness,
    store,
    controller,
    counts: () => ({ listeners, registered }),
    news: {
      taskId: TASK,
      sessionID: SESSION,
      ends: {
        isTerminal: (taskId: string) => freshness.isTerminal(taskId),
        onTerminal: (taskId: string, listener: () => void) =>
          counted(freshness.onTerminal(taskId, listener)),
      },
      messages: {
        isSyncWatchAborted: store.isSyncWatchAborted,
        onSyncWatchAbort: (sessionID: string | undefined, listener: () => void) =>
          counted(store.onSyncWatchAbort(sessionID, listener)),
      },
      signal,
    },
  };
}

describe("pauseForWatchNews", () => {
  test("the end of its task ends the pause, the end of another task does not", async () => {
    const { freshness, news } = newsSources();
    duringSleep = () => freshness.rememberTerminal("bash-other");
    await pauseForWatchNews(0, 60_000, news);
    duringSleep = () => freshness.rememberTerminal(TASK);
    await pauseForWatchNews(0, 60_000, news);
    expect(sleeps.map((sleep) => sleep.woken)).toEqual([false, true]);
  });

  test("a message in its session ends the pause, one in another session does not", async () => {
    const { store, news } = newsSources();
    duringSleep = () => store.signalSyncWatchAbort("session-other");
    await pauseForWatchNews(0, 60_000, news);
    duringSleep = () => store.signalSyncWatchAbort(SESSION);
    await pauseForWatchNews(0, 60_000, news);
    expect(sleeps.map((sleep) => sleep.woken)).toEqual([false, true]);
  });

  test("an aborted tool call ends the pause", async () => {
    const { controller, news } = newsSources();
    duringSleep = () => controller.abort();
    await pauseForWatchNews(0, 60_000, news);
    expect(sleeps.map((sleep) => sleep.woken)).toEqual([true]);
  });

  test("a message or an abort from before the pause leaves no sleep", async () => {
    const messaged = newsSources();
    messaged.store.signalSyncWatchAbort(SESSION);
    await pauseForWatchNews(0, 60_000, messaged.news);
    const aborted = newsSources();
    aborted.controller.abort();
    await pauseForWatchNews(0, 60_000, aborted.news);
    expect(sleeps).toEqual([]);
  });

  test("without news the pause ends at the recheck time or at the deadline", async () => {
    const { news } = newsSources();
    await pauseForWatchNews(20_000, Number.POSITIVE_INFINITY, news);
    await pauseForWatchNews(20_000, 1_500, news);
    expect(sleeps).toEqual([
      { ms: 4_000, woken: false },
      { ms: 1_500, woken: false },
    ]);
    expect([0, 20_000, 3_600_000].map(statusRecheckMs)).toEqual([1_000, 4_000, 10_000]);
  });

  test("a known end sets the usual pace, and a second report of it wakes nothing", async () => {
    const { freshness, news } = newsSources();
    freshness.rememberTerminal(TASK);
    duringSleep = () => freshness.rememberTerminal(TASK);
    await pauseForWatchNews(60_000, 60_000, news);
    expect(sleeps).toEqual([{ ms: 500, woken: false }]);
  });

  test("each pause removes its listeners, also when the sleep is woken or throws", async () => {
    const { freshness, counts, news } = newsSources();
    let whileAsleep = 0;
    duringSleep = () => {
      whileAsleep = counts().listeners;
    };
    await pauseForWatchNews(0, 60_000, news);
    expect(whileAsleep).toBe(3);
    expect(counts()).toEqual({ listeners: 0, registered: 3 });

    duringSleep = () => {
      throw new Error("sleep failed");
    };
    await expect(pauseForWatchNews(0, 60_000, news)).rejects.toThrow("sleep failed");
    expect(counts()).toEqual({ listeners: 0, registered: 6 });

    duringSleep = () => freshness.rememberTerminal(TASK);
    await pauseForWatchNews(0, 60_000, news);
    expect(counts()).toEqual({ listeners: 0, registered: 9 });
  });
});
