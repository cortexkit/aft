/**
 * The shell calls of each assistant message, the background tasks they
 * started, and the calls in progress that can change files.
 *
 * A model can send a command and the watch on it in one message. OpenCode 2
 * starts each call when it arrives in the stream, so the watch can run before
 * the command is started, or before it arrives. In the same way, a read can
 * run before the command that writes its file has ended.
 */

const SHELL_TOOLS = new Set(["bash", "aft_bash"]);
/** Names without the `aft_` prefix, which a tool has beside the host's own tool. */
const WRITING_TOOLS = new Set([
  "bash",
  "write",
  "edit",
  "apply_patch",
  "delete",
  "move",
  "import",
]);
/** Operations of the `safety` tool that change files. */
const WRITING_SAFETY_OPERATIONS = new Set<unknown>(["undo", "restore"]);
const READING_TOOLS = new Set(["read", "grep", "glob", "search", "outline", "zoom"]);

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
/** For each message, the ends of its calls in progress that can change files. */
const writers = new Map<string, Set<Promise<void>>>();

function bareName(tool: string): string {
  return tool.startsWith("aft_") ? tool.slice(4) : tool;
}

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

function beginWrite(key: string): () => void {
  let resolve = () => {};
  const ended = new Promise<void>((done) => {
    resolve = done;
  });
  const running = writers.get(key) ?? new Set();
  writers.set(key, running.add(ended));
  return () => {
    running.delete(ended);
    if (running.size === 0 && writers.get(key) === running) writers.delete(key);
    resolve();
  };
}

/** Whether this call can change files, as far as its input tells before it runs. */
function changesFiles(tool: string, input: unknown): boolean {
  const name = bareName(tool);
  const options = (typeof input === "object" && input !== null ? input : {}) as {
    dryRun?: unknown;
    op?: unknown;
  };
  if (name === "ast_grep_replace") return options.dryRun !== true;
  if (name === "safety") return WRITING_SAFETY_OPERATIONS.has(options.op);
  return WRITING_TOOLS.has(name);
}

/** Note that a call of `tool` started. The caller runs the result when the call ends. */
export function beginMessageCall(
  tool: string,
  context: MessageContext,
  input?: unknown,
): () => void {
  const key = noteKey(context);
  if (key === undefined || !changesFiles(tool, input)) return () => {};
  const endWrite = beginWrite(key);
  if (!SHELL_TOOLS.has(tool)) return endWrite;
  const note = openNote(key, context.sessionID as string);
  note.shells++;
  note.shellsSeen++;
  return () => {
    note.shells--;
    endWrite();
  };
}

/**
 * Before a call that only reads files: wait until the calls of its message that
 * started before it and can change files have ended. Without this, the read
 * finds no file yet, or a content that is about to change. The model gets the
 * results of a message together, so the wait has no limit and costs no time.
 * A command that moves to the background ends its call. An abort of `signal`
 * ends the wait with its reason.
 */
export async function waitForEarlierWrites(
  tool: string,
  context: MessageContext,
  signal: AbortSignal,
): Promise<void> {
  const key = noteKey(context);
  const running = key !== undefined && READING_TOOLS.has(bareName(tool)) && writers.get(key);
  if (!running) return;
  let stop = () => {};
  const stopped = new Promise<void>((resolve) => {
    stop = resolve;
  });
  signal.addEventListener("abort", stop, { once: true });
  try {
    if (!signal.aborted) await Promise.race([Promise.all(running), stopped]);
  } finally {
    signal.removeEventListener("abort", stop);
  }
  signal.throwIfAborted();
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
  writers.clear();
}
