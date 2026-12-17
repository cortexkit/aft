import type { AftProjectTransport, AftTransportPool } from "@cortexkit/aft-bridge";
import type { SessionDomain } from "@opencode/plugin/effect/session";
import { Effect } from "effect";
import { isPatternMatchEntry } from "../bg-notifications.js";
import { debug, warn } from "../logger.js";
import { V2_SESSION_LOOKUP_TIMEOUT_MS } from "../shared/session-directory.js";
import { v2SessionDeleted } from "../v2-session-lifecycle.js";

function send(bridge: AftProjectTransport, command: string, params: Record<string, unknown> = {}) {
  return Effect.tryPromise({
    try: (abortSignal) => bridge.send(command, params, { abortSignal, keepBridgeOnTimeout: true }),
    catch: (error) => error,
  });
}

function sessionNotFound(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "_tag" in error &&
    error._tag === "Session.NotFoundError"
  );
}

function retireNotices(bridge: AftProjectTransport, sessionID: string) {
  return Effect.gen(function* () {
    const identity = { session_id: sessionID };
    while (true) {
      const current = yield* send(bridge, "bash_drain_completions", identity);
      if (current.success !== true || !Array.isArray(current.bg_completions)) return;
      const task_ids = current.bg_completions.flatMap((entry) =>
        typeof entry?.task_id === "string" &&
        (entry.session_id === undefined || entry.session_id === sessionID)
          ? [entry.task_id]
          : [],
      );
      const matches = (Array.isArray(current.pending_matches) ? current.pending_matches : [])
        .filter(isPatternMatchEntry)
        .filter((match) => match.session_id === sessionID)
        .map(({ task_id, watch_id, match_offset }) => ({ task_id, watch_id, match_offset }));
      if (task_ids.length === 0 && matches.length === 0) return;
      const ack = yield* send(bridge, "bash_ack_completions", { ...identity, task_ids, matches });
      // Acknowledgements may bring overflowed completions into the queue.
      // Do not loop if the bridge could not actually retire anything.
      const ackedTasks = Array.isArray(ack.acked_task_ids) && ack.acked_task_ids.length > 0;
      const ackedMatches = Array.isArray(ack.acked_matches) && ack.acked_matches.length > 0;
      if (ack.success !== true || (!ackedTasks && !ackedMatches)) return;
    }
  }).pipe(
    Effect.catch((error) =>
      Effect.sync(() =>
        warn(`[bash_completion] missing session notice cleanup failed: ${String(error)}`),
      ),
    ),
  );
}

/** Restore only routes whose task registry and host session agree on the Location. */
export function recoverV2StandaloneSessions(
  context: unknown,
  pool: AftTransportPool,
  registerSession: (sessionID: string, bridge: AftProjectTransport) => void,
) {
  const host = context as {
    location: { directory: string; workspaceID?: string };
    session?: Pick<SessionDomain, "get">;
  };
  return Effect.gen(function* () {
    const { session, location } = host;
    if (typeof session?.get !== "function") return;
    const bridge = yield* Effect.try(() => pool.getBridge(location.directory));
    while (true) {
      const inventory = yield* send(bridge, "bash_wake_sessions");
      if (inventory.code === "unknown_command") {
        debug("[bash_completion] standalone bridge does not support session recovery");
        return;
      }
      if (inventory.success !== true || !Array.isArray(inventory.session_ids)) {
        return yield* Effect.fail(
          new Error(String(inventory.message ?? "invalid bash_wake_sessions reply")),
        );
      }
      for (const id of inventory.session_ids) {
        if (typeof id !== "string" || id.length === 0) continue;
        if (v2SessionDeleted(context, id)) {
          yield* retireNotices(bridge, id);
          continue;
        }
        const owner = yield* session
          .get({ sessionID: id as Parameters<SessionDomain["get"]>[0]["sessionID"] })
          .pipe(
            Effect.timeout(V2_SESSION_LOOKUP_TIMEOUT_MS),
            Effect.match({
              onFailure: (error) => ({ missing: sessionNotFound(error), location: undefined }),
              onSuccess: (session) => ({ missing: false, location: session?.location }),
            }),
          );
        // The registry can outlive a deleted session or contain sessions from
        // a different workspace backed by the same bridge directory.
        if (owner.missing || v2SessionDeleted(context, id)) {
          yield* retireNotices(bridge, id);
        } else if (
          owner.location?.directory === location.directory &&
          owner.location.workspaceID === location.workspaceID
        ) {
          registerSession(id, bridge);
        }
      }
      if (inventory.replay_pending !== true) {
        if (inventory.complete === false)
          warn("[bash_completion] standalone session inventory was capped");
        return;
      }
      // Configure restores DB-backed tasks before this query, but disk-only
      // records may still be arriving in bounded maintenance batches.
      yield* Effect.sleep("500 millis");
    }
  }).pipe(
    Effect.timeout("30 seconds"),
    Effect.catch((error) =>
      Effect.sync(() =>
        warn(`[bash_completion] standalone session recovery failed: ${String(error)}`),
      ),
    ),
  );
}
