import { createSyncWatchAbortStore } from "@cortexkit/aft-bridge";

export const {
  __resetSyncWatchAbortForTests,
  clearSyncWatchAbort,
  isSyncWatchAborted,
  onSyncWatchAbort,
  signalSyncWatchAbort,
} = createSyncWatchAbortStore();
