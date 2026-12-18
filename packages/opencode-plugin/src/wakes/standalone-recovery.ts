import type { AftProjectTransport, AftTransportPool } from "@cortexkit/aft-bridge";
import type { SessionDomain } from "@opencode/plugin/effect/session";
import { Clock, Effect } from "effect";
import { isPatternMatchEntry } from "../bg-notifications.js";
import { debug, warn } from "../logger.js";
import { V2_SESSION_LOOKUP_TIMEOUT_MS } from "../shared/session-directory.js";
import { v2SessionDeleted } from "../v2-session-lifecycle.js";

const LOOKUP_CONCURRENCY = 8;
const MAX_LOOKUP_ATTEMPTS = 4;
const REPLAY_POLL_MS = 500;
const FAST_REPLAY_WINDOW_MS = 30_000;
const MAX_REPLAY_POLL_MS = 120_000;
const INVENTORY_TIMEOUT_MS = 30_000;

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

function readInventory(bridge: AftProjectTransport) {
  return Effect.gen(function* () {
    const inventory = yield* send(bridge, "bash_wake_sessions").pipe(
      Effect.timeout(INVENTORY_TIMEOUT_MS),
    );
    if (inventory.code === "unknown_command") {
      debug("[bash_completion] standalone bridge does not support session recovery");
      return;
    }
    if (inventory.success !== true || !Array.isArray(inventory.session_ids)) {
      return yield* Effect.fail(
        new Error(String(inventory.message ?? "invalid bash_wake_sessions reply")),
      );
    }
    const sessionIDs: unknown[] = inventory.session_ids;
    return {
      sessionIDs,
      replayPending: inventory.replay_pending === true,
      complete: inventory.complete !== false,
    };
  }).pipe(
    Effect.catch((error) =>
      Effect.sync(() =>
        warn(`[bash_completion] standalone session inventory failed: ${String(error)}`),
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
    const clock = yield* Clock.clockWith(Effect.succeed);
    const now = () => Number(clock.monotonicTimeNanosUnsafe() / 1_000_000n);
    const fastPollUntil = now() + FAST_REPLAY_WINDOW_MS;
    const exhausted = new Set<string>();
    const missingSessions = new Set<string>();
    let pending = new Map<string, number>();
    let replayPending = true;
    let replayDelay = REPLAY_POLL_MS;
    let nextReplayPollAt: number | undefined;
    let retryDelay = REPLAY_POLL_MS;
    while (replayPending || pending.size > 0) {
      if (replayPending && (nextReplayPollAt === undefined || now() >= nextReplayPollAt)) {
        const inventory = yield* readInventory(bridge);
        replayPending = inventory?.replayPending === true;
        if (inventory) {
          for (const id of inventory.sessionIDs) {
            if (typeof id === "string" && id && !pending.has(id) && !exhausted.has(id)) {
              pending.set(id, 1);
            }
          }
          if (!replayPending && !inventory.complete) {
            warn("[bash_completion] standalone session inventory was capped");
          }
        }
        const checkedAt = now();
        if (replayPending && checkedAt >= fastPollUntil) {
          // Disk replay can keep retrying an unreadable directory. Slow down
          // inventory reads without slowing retries of host session lookups.
          nextReplayPollAt = checkedAt + replayDelay;
          replayDelay = Math.min(replayDelay * 2, MAX_REPLAY_POLL_MS);
        }
      }

      const retry = new Map<string, number>();
      const previouslyExhausted = exhausted.size;
      yield* Effect.forEach(
        pending,
        ([id, attempt]) =>
          Effect.gen(function* () {
            if (missingSessions.has(id) || v2SessionDeleted(context, id)) {
              yield* retireNotices(bridge, id);
              return;
            }
            const owner = yield* Effect.suspend(() =>
              session.get({ sessionID: id as Parameters<SessionDomain["get"]>[0]["sessionID"] }),
            ).pipe(
              Effect.catchDefect((error) => Effect.fail(error)),
              Effect.timeout(V2_SESSION_LOOKUP_TIMEOUT_MS),
              Effect.match({
                onFailure: (error) =>
                  ({ status: sessionNotFound(error) ? "missing" : "retry" }) as const,
                onSuccess: (session) => ({ status: "found", location: session?.location }) as const,
              }),
            );
            // The registry can outlive a deleted session or contain sessions from
            // a different workspace backed by the same bridge directory.
            if (owner.status === "missing" || v2SessionDeleted(context, id)) {
              // Later replay batches can still contain notices for this ID.
              missingSessions.add(id);
              yield* retireNotices(bridge, id);
            } else if (
              owner.status === "found" &&
              owner.location?.directory === location.directory &&
              owner.location.workspaceID === location.workspaceID
            ) {
              registerSession(id, bridge);
            } else if (owner.status === "retry") {
              if (attempt < MAX_LOOKUP_ATTEMPTS) retry.set(id, attempt + 1);
              else exhausted.add(id);
            }
          }),
        { concurrency: LOOKUP_CONCURRENCY, discard: true },
      );
      if (exhausted.size > previouslyExhausted) {
        warn(
          `[bash_completion] standalone session lookup retries exhausted for ${exhausted.size - previouslyExhausted} session(s)`,
        );
      }

      pending = retry;
      if (pending.size > 0) {
        yield* Effect.sleep(retryDelay);
        retryDelay = Math.min(retryDelay * 2, 4 * REPLAY_POLL_MS);
      } else if (replayPending) {
        // Disk-only records may still arrive after configure in bounded batches.
        yield* Effect.sleep(
          nextReplayPollAt === undefined ? REPLAY_POLL_MS : Math.max(0, nextReplayPollAt - now()),
        );
        retryDelay = REPLAY_POLL_MS;
      }
    }
  }).pipe(
    Effect.catch((error) =>
      Effect.sync(() =>
        warn(`[bash_completion] standalone session recovery failed: ${String(error)}`),
      ),
    ),
  );
}
