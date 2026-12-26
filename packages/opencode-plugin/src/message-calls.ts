/**
 * The shell calls of each assistant message, and the background tasks they
 * started.
 *
 * A model can send a command and the watch on it in one message. OpenCode 2
 * starts each call when it arrives in the stream, so the watch can run before
 * the command is started, or before it arrives.
 */

const SHELL_TOOLS = new Set(["bash", "aft_bash"]);

/** Longest wait for shell calls of the same message that are still in progress. */
const SIBLING_WAIT_MS = 10_000;
/** Longest wait for a shell call that the model has not sent yet. */
const SHELL_ARRIVAL_WAIT_MS = 3_000;
const POLL_MS = 25;
/** Bound on the notes of all sessions; each session keeps its last message. */
const MAX_MESSAGES = 256;
/** Tasks kept and named for each message; the others are only counted. */
const MAX_TASKS = 10;

export interface MessageTask {
  taskId: string;
  command: string;
}

interface MessageNote {
  sessionID: string;
  /** Shell calls in progress. */
  shells: number;
  /** All shell calls seen. */
  shellsSeen: number;
  tasks: MessageTask[];
  tasksStarted: number;
}

/** The part of a tool context that names the message. OpenCode 1 contexts have no notes. */
interface MessageContext {
  hostVersion?: 2;
  sessionID?: string;
  messageID?: string;
  abort?: AbortSignal;
}

const notes = new Map<string, MessageNote>();

function noteKey(context: MessageContext): string | undefined {
  const { sessionID, messageID } = context;
  return sessionID && messageID ? `${sessionID}\n${messageID}` : undefined;
}

function findNote(context: MessageContext): MessageNote | undefined {
  const key = noteKey(context);
  return key === undefined ? undefined : notes.get(key);
}

function openNote(key: string, sessionID: string): MessageNote {
  const existing = notes.get(key);
  if (existing) return existing;
  // A session writes one message at a time, so its earlier idle messages are over.
  for (const [other, note] of notes) {
    if (note.sessionID === sessionID && note.shells === 0) notes.delete(other);
  }
  while (notes.size >= MAX_MESSAGES) {
    const idle = [...notes].find(([, note]) => note.shells === 0);
    notes.delete(idle ? idle[0] : (notes.keys().next().value as string));
  }
  const note = {
    sessionID,
    shells: 0,
    shellsSeen: 0,
    tasks: [],
    tasksStarted: 0,
  };
  notes.set(key, note);
  return note;
}

/** Note that a call of `tool` started. The caller runs the result when the call ends. */
export function beginMessageCall(tool: string, context: MessageContext): () => void {
  const key = noteKey(context);
  if (key === undefined || !SHELL_TOOLS.has(tool)) return () => {};
  const note = openNote(key, context.sessionID as string);
  note.shells++;
  note.shellsSeen++;
  return () => {
    note.shells--;
  };
}

/** Note a background task that a shell call of this message started. */
export function noteMessageTask(context: MessageContext, task: MessageTask): void {
  const note = findNote(context);
  if (!note) return;
  note.tasksStarted++;
  if (note.tasks.length < MAX_TASKS) note.tasks.push(task);
}

/** Poll until `done` answers true for the elapsed time, or the call is cancelled. */
async function pollUntil(
  done: (elapsedMs: number) => boolean,
  signal: AbortSignal | undefined,
): Promise<void> {
  const startedAt = performance.now();
  while (!signal?.aborted && !done(performance.now() - startedAt)) {
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
}

/**
 * The note of this message, after its shell calls ended or the wait limit
 * passed. The host does not say when a message is complete, so a shell call
 * that arrives later is not in the note.
 */
async function settledNote(context: MessageContext): Promise<MessageNote | undefined> {
  if (context.hostVersion !== 2 || noteKey(context) === undefined) return undefined;
  await pollUntil((elapsedMs) => {
    const note = findNote(context);
    return note?.shellsSeen
      ? note.shells === 0 || elapsedMs >= SIBLING_WAIT_MS
      : elapsedMs >= SHELL_ARRIVAL_WAIT_MS;
  }, context.abort);
  return findNote(context);
}

/** Errors for a task that was known when the call started and whose record was lost later. */
const lostTaskErrors = new WeakSet<object>();

export function markLostTask(error: unknown): void {
  if (typeof error === "object" && error !== null) lostTaskErrors.add(error);
}

function isUnknownTask(error: unknown, taskId: string): error is Error {
  return (
    error instanceof Error &&
    !lostTaskErrors.has(error) &&
    // The second form is the reply of bash_notify, which does not name the task.
    (error.message.startsWith(`background task not found: ${taskId}.`) ||
      error.message === "invalid_request: task_not_found")
  );
}

function shownReference(taskId: string): string {
  const line = taskId.replace(/[\s`]+/g, " ").trim();
  return `\`${line.length <= 60 ? line : `${line.slice(0, 57)}...`}\``;
}

const PLACEHOLDER_WORDS = new Set([
  "placeholder",
  "place-holder",
  "id",
  "task",
  "taskid",
  "task-id",
  "latest",
  "last",
  "current",
  "new",
  "pending",
  "next",
  "none",
  "null",
  "nil",
  "undefined",
  "unknown",
  "n/a",
  "na",
  "x",
  "xx",
  "xxx",
  "xxxx",
  "any",
  "example",
  "sample",
  "dummy",
  "fake",
  "todo",
  "tbd",
]);

/**
 * Whether `taskId` is plainly a stand-in the caller invented before it could
 * know an ID. IDs in the shapes AFT hands out (`bash-` plus 16 hex characters,
 * or a remote job's UUID), and near misses of them, are concrete references:
 * their callers mean that task and no other. Only placeholders may borrow the
 * task of their message in `bash_status`.
 */
export function isPlaceholderTaskId(taskId: string): boolean {
  const bare = taskId
    .trim()
    .toLowerCase()
    .replace(/^[`"']+|[`"']+$/g, "")
    .trim();
  if (!bare) return false;
  // Template stand-ins such as <task_id>, ${id}, [id], task-... or bash-….
  if (/[<>{[\]$]|[.]{2,}|…/.test(bare)) return true;
  const withoutPrefix = bare.replace(/^bash[-_]/, "");
  const word = withoutPrefix.replace(/[_\s]+/g, "-");
  if (PLACEHOLDER_WORDS.has(word)) return true;
  // Short decimal counters ("0", "bash-1") never match AFT's 16-hex suffix.
  if (/^\d{1,6}$/.test(word)) return true;
  return (
    word.startsWith("your-") ||
    word.endsWith("-here") ||
    word.startsWith("placeholder-") ||
    word.endsWith("-placeholder")
  );
}

/**
 * Run `call` with the given task ID. If this session does not know the ID and
 * the same message started one background task, run it again with that task. A
 * model that sends the command and the watch together cannot know the ID.
 * With more than one task, name them instead of a guess.
 *
 * Only for tools that read a task: a wrong guess must not stop a task or type
 * into it.
 */
export async function withMessageTask(
  tool: "bash_watch" | "bash_status",
  taskId: string,
  context: MessageContext,
  call: (taskId: string, substituted: boolean) => Promise<string>,
): Promise<string> {
  try {
    return await call(taskId, false);
  } catch (error) {
    if (!isUnknownTask(error, taskId)) throw error;
    const note = await settledNote(context);
    if (!note?.tasks.length || context.abort?.aborted) throw error;
    const { tasks, tasksStarted } = note;
    if (tasks.some((task) => task.taskId === taskId)) throw error;
    const reference = `${shownReference(taskId)} is not a task ID that this session knows`;
    const starting = note.shells > 0;
    if (tasksStarted > 1 || starting) {
      const lines = [
        `${reference}, and the same message started ${tasksStarted} ${tasksStarted === 1 ? "task" : "tasks"}:`,
        ...tasks.map((task) => `- ${task.taskId}: \`${task.command}\``),
      ];
      if (tasksStarted > tasks.length) lines.push(`- and ${tasksStarted - tasks.length} more`);
      if (starting) lines.push("A further command of the message is still starting.");
      lines.push(`Call ${tool} with ${tasksStarted === 1 ? "this ID" : "one of these IDs"}.`);
      return lines.join("\n");
    }
    const only = tasks[0].taskId;
    const used = tool === "bash_watch" ? "watched" : "shows";
    return `${reference}, so this ${used} the task that the same message started: ${only}\n${await call(only, true)}`;
  }
}

/** Test-only: the number of messages with notes. */
export function __messageNoteCountForTests(): number {
  return notes.size;
}

/** Test-only: drop all notes. */
export function __resetMessageCallsForTests(): void {
  notes.clear();
}
