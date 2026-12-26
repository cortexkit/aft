import { createSyncWatchAbortStore } from "@cortexkit/aft-bridge";

export const {
  __resetSyncWatchAbortForTests,
  clearSyncWatchAbort,
  isSyncWatchAborted,
  signalSyncWatchAbort,
} = createSyncWatchAbortStore();
