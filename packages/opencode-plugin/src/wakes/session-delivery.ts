import type { BgCompletion } from "@cortexkit/aft-bridge";
import { Effect, Exit } from "effect";
import { warn } from "../logger.js";

export const MAX_ADMITTED_WAKES = 4096;

export class WakeDeliveryOverflow extends Error {
  readonly type = "wake_delivery_overflow";
  constructor() {
    super(`wake_delivery_overflow: ${MAX_ADMITTED_WAKES} unretired wake keys; admission deferred`);
  }
}

/**
 * The `metadata.source` marker for AFT-written session input. Synthetic wakes
 * retain it, and the prompt hook recognises it on machine-originated prompts
 * so they are not treated as text an operator typed.
 */
export const AFT_PROMPT_SOURCE = "aft";

/** True when a prompt's metadata marks it as one AFT admitted itself. */
export function isAftOriginatedPrompt(metadata: unknown): boolean {
  return (
    typeof metadata === "object" &&
    metadata !== null &&
    (metadata as { source?: unknown }).source === AFT_PROMPT_SOURCE
  );
}

export interface V2SessionPromptInput {
  readonly sessionID: string;
  readonly text: string;
  readonly delivery: "steer";
  readonly metadata?: Readonly<Record<string, unknown>>;
  readonly resume?: boolean;
}

export interface V2SessionSyntheticInput {
  readonly sessionID: string;
  readonly text: string;
  readonly description?: string;
  readonly metadata?: Readonly<Record<string, unknown>>;
  readonly delivery?: "steer" | "queue";
  readonly resume?: boolean;
}

export interface V2SessionAdmission {
  get(input: { readonly sessionID: string }): Effect.Effect<{ readonly revert?: unknown }, unknown>;
  prompt(input: V2SessionPromptInput): Effect.Effect<unknown, unknown>;
  synthetic(input: V2SessionSyntheticInput): Effect.Effect<unknown, unknown>;
}

export interface CompletionWake {
  readonly sessionID: string;
  readonly taskIDs: readonly string[];
  readonly text: string;
  readonly description?: string;
  readonly metadata?: Readonly<Record<string, unknown>>;
  /** Distinguish a watch match from the later terminal completion of the same task. */
  readonly notificationID?: string;
}

export type WakeAdmission = "delivered" | "already-delivered" | "not-delivered";

export interface PatternMatchWake extends CompletionWake {
  readonly watchID: string;
  readonly matchOffset: number;
  readonly reason?: string;
}

export interface StatusOnlyUpdate {
  readonly sessionID: string;
  readonly text: string;
  readonly description?: string;
  readonly metadata?: Readonly<Record<string, unknown>>;
}

type CommandCompletion = Pick<BgCompletion, "task_id" | "display_command" | "status" | "exit_code">;
type NoticePresentation = {
  description: string;
  error?: { jobID: string; state: "error" };
};

export function noticeCommand(input: { task_id: string; display_command?: string }): string {
  // Only the daemon's display field is redacted. Older daemons omit it.
  const firstLine =
    typeof input.display_command === "string" ? input.display_command.match(/^.{1,60}/u)?.[0] : "";
  return firstLine?.trim() ? firstLine : input.task_id;
}

function timedOut(status: string): boolean {
  return status === "timed_out" || status === "timeout";
}

function completionNotice(
  completions: readonly CommandCompletion[],
  description = "Background bash completed",
): NoticePresentation {
  const failures = completions.filter(({ status }) => status === "failed" || timedOut(status));
  const firstFailure = failures[0];
  const error = firstFailure ? { jobID: firstFailure.task_id, state: "error" as const } : undefined;
  if (completions.length > 1) {
    if (firstFailure) {
      return {
        description: `${failures.length} of ${completions.length} commands failed: ${noticeCommand(firstFailure)}`,
        error,
      };
    }
    if (completions.every(({ status }) => status === "completed")) {
      return { description: `Finished: ${completions.length} commands` };
    }
    return { description };
  }
  const completion = completions[0];
  if (!completion) return { description };
  const command = noticeCommand(completion);
  switch (completion.status) {
    case "completed":
      return { description: `Finished: ${command}` };
    case "failed": {
      const exit = completion.exit_code === null ? "" : ` (exit ${completion.exit_code})`;
      return { description: `Failed${exit}: ${command}`, error };
    }
    case "timed_out":
    case "timeout":
      return { description: `Timed out: ${command}`, error };
    case "killed":
      return { description: `Killed: ${command}` };
    case "fate_unknown":
      return { description: `Ended while AFT restarted: ${command}` };
    default:
      return { description };
  }
}

/**
 * Admit V2 session updates as synthetic input so machine-written notices are
 * not rendered as user turns. Completions and pattern matches wake execution;
 * status does not.
 */
export class V2SessionDelivery {
  private readonly admittedWakes = new Map<string, "pending" | "delivered">();
  private disposed = false;

  constructor(
    private readonly session: V2SessionAdmission,
    private readonly retainedWakeLimit = MAX_ADMITTED_WAKES,
    private readonly wakeBlocked?: (input: CompletionWake) => boolean,
  ) {}

  completion(
    input: CompletionWake & { readonly completions?: readonly CommandCompletion[] },
  ): Effect.Effect<WakeAdmission, unknown> {
    return this.admitWake(
      input,
      [...new Set(input.taskIDs)].map(
        (taskID) => `${input.sessionID}\0${taskID}\0${input.notificationID ?? "completion"}`,
      ),
      completionNotice(input.completions ?? [], input.description),
    );
  }

  patternMatch(input: PatternMatchWake): Effect.Effect<WakeAdmission, unknown> {
    // A sticky watch can match repeatedly before the task completes. Neither
    // its later offsets nor the task's completion may share a delivery key.
    return this.admitWake(input, [this.patternKey(input)], {
      description: input.description ?? "Background bash pattern matched",
    });
  }

  private patternKey(input: PatternMatchWake): string {
    return JSON.stringify([
      "pattern",
      input.sessionID,
      input.taskIDs,
      input.watchID,
      input.matchOffset,
      input.reason,
    ]);
  }

  // The consumer checks durable pending matches before admitting a replay, so
  // an acknowledged or superseded match needs no permanent in-memory tombstone.
  retirePatternMatch(input: PatternMatchWake): void {
    this.admittedWakes.delete(this.patternKey(input));
  }

  retireCompletion(input: Pick<CompletionWake, "sessionID" | "taskIDs" | "notificationID">): void {
    for (const taskID of input.taskIDs)
      this.admittedWakes.delete(
        `${input.sessionID}\0${taskID}\0${input.notificationID ?? "completion"}`,
      );
  }

  private admitWake(
    input: CompletionWake,
    keys: string[],
    presentation: NoticePresentation,
  ): Effect.Effect<WakeAdmission, unknown> {
    return Effect.suspend(() => {
      if (this.disposed || keys.length === 0) return Effect.succeed("not-delivered");
      if (keys.every((key) => this.admittedWakes.get(key) === "delivered")) {
        return Effect.succeed("already-delivered");
      }
      // An in-flight reservation is not proof that synthetic input was admitted.
      if (keys.some((key) => this.admittedWakes.get(key) === "pending")) {
        return Effect.succeed("not-delivered");
      }
      const reserved = keys.filter((key) => !this.admittedWakes.has(key));
      if (this.admittedWakes.size + reserved.length > this.retainedWakeLimit) {
        const error = new WakeDeliveryOverflow();
        warn(
          JSON.stringify({
            type: error.type,
            cap: MAX_ADMITTED_WAKES,
            session_id: input.sessionID,
          }),
        );
        // Evicting an existing key could admit the same pattern or completion twice.
        return Effect.fail(error);
      }
      for (const key of reserved) this.admittedWakes.set(key, "pending");

      return Effect.suspend(() =>
        this.session.get({ sessionID: input.sessionID }).pipe(
          Effect.flatMap((session) => {
            // The session lookup can outlast a stop or a parent revert.
            if (this.disposed || this.wakeBlocked?.(input))
              return Effect.succeed("not-delivered" as const);
            // A staged revert can later delete synthetic input after its
            // boundary. Keep the wake unacknowledged and retryable instead.
            if (session.revert) {
              return Effect.fail(
                new Error("Background bash wake deferred: session has a staged revert"),
              );
            }
            return this.session
              .synthetic({
                sessionID: input.sessionID,
                text: input.text,
                description: presentation.description,
                delivery: "steer",
                metadata: {
                  ...input.metadata,
                  ...presentation.error,
                  // Keep the origin marker even if the caller supplies its own source.
                  source: AFT_PROMPT_SOURCE,
                  task_ids: [...new Set(input.taskIDs)],
                },
              })
              .pipe(Effect.as("delivered" as const));
          }),
        ),
      ).pipe(
        Effect.onExit((exit) =>
          Effect.sync(() => {
            // Reserve while admission is in flight, but a failed or interrupted
            // admission must not suppress the bridge's next delivery attempt.
            if (Exit.isFailure(exit) || exit.value === "not-delivered") {
              for (const key of reserved) this.admittedWakes.delete(key);
            } else if (!this.disposed) {
              for (const key of reserved) this.admittedWakes.set(key, "delivered");
            }
          }),
        ),
      );
    });
  }

  status(input: StatusOnlyUpdate): Effect.Effect<void, unknown> {
    return Effect.suspend(() => {
      if (this.disposed) return Effect.succeed(undefined);
      return this.session
        .synthetic({
          sessionID: input.sessionID,
          text: input.text,
          description: input.description,
          metadata: input.metadata,
          resume: false,
        })
        .pipe(Effect.asVoid);
    });
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.admittedWakes.clear();
  }
}
