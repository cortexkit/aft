/**
 * Creates per-session abort flags for one host's synchronous bash watches.
 * The host signals the flag on user input and clears it before starting a new
 * wait. Keep a separate store per host: their session IDs can overlap.
 */
export function createSyncWatchAbortStore() {
  const abortFlags = new Map<string, boolean>();

  return {
    /** Signal that a sync watch for this session should abort. */
    signalSyncWatchAbort(sessionID: string | undefined): void {
      const key = sessionID || "__default__";
      abortFlags.set(key, true);
    },

    /** Clear any stale abort flag at the start of a new sync wait. */
    clearSyncWatchAbort(sessionID: string | undefined): void {
      const key = sessionID || "__default__";
      abortFlags.delete(key);
    },

    /** Check whether the abort flag is set without clearing it. */
    isSyncWatchAborted(sessionID: string | undefined): boolean {
      const key = sessionID || "__default__";
      return abortFlags.get(key) === true;
    },

    /** Test-only: reset all abort flags. */
    __resetSyncWatchAbortForTests(): void {
      abortFlags.clear();
    },
  };
}
