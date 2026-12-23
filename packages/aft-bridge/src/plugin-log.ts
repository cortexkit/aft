import { RotatingLogSink, writeToStderr } from "./durable-log.js";
import { resolvePluginLogPath } from "./storage-paths.js";

export type LogLevel = "DEBUG" | "INFO" | "WARN" | "ERROR";

export interface PluginLog {
  /** The file that the lines go to. */
  path: string;
  write(level: LogLevel, message: string, data?: unknown, sessionId?: string): void;
  /** Resolves once every line written so far is in the file. */
  flush(): Promise<void>;
}

/** The longest a line waits for others before the batch goes to the file. */
const MAX_WAIT_MS = 500;
/** A batch of this many lines goes to the file without waiting. */
const MAX_BATCH_LINES = 40;
/**
 * A batch never grows past this unless one line is longer by itself. The sink
 * refuses very large writes whole, so a huge line must not take others with it.
 */
const MAX_BATCH_CHARS = 64 * 1024;

function toJson(data: unknown): string | undefined {
  try {
    return JSON.stringify(data);
  } catch (error) {
    // For example a cycle, a BigInt, or a toJSON method that throws.
    const reason = error instanceof Error ? error.name : "unknown error";
    return JSON.stringify(`data left out, it cannot be written as JSON (${reason})`);
  }
}

function formatLine(
  tag: string,
  level: LogLevel,
  message: string,
  data: unknown,
  sessionId: string | undefined,
): string {
  const session = sessionId ? ` [${sessionId}]` : "";
  const json = toJson(data);
  const suffix = json === undefined ? "" : ` ${json}`;
  return `[${new Date().toISOString()}] ${level} ${tag}${session} ${message}${suffix}\n`;
}

/**
 * The log of one plugin process; `tag` stands in each of its lines, as given.
 *
 * `aft doctor` and other tools read these files, so the line format is fixed:
 * `[time] LEVEL tag [session] message json`, without the parts not given.
 */
export function createPluginLog(tag: string): PluginLog {
  const sink = new RotatingLogSink(resolvePluginLogPath());
  let batch = "";
  let batchLines = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const writeBatch = (): void => {
    clearTimeout(timer);
    timer = undefined;
    const lines = batch;
    batch = "";
    batchLines = 0;
    sink.append(lines);
  };

  return {
    path: sink.path,
    write(level, message, data, sessionId) {
      const line = formatLine(tag, level, message, data, sessionId);
      // Read on every call, so the switch also works after this module loaded.
      if (process.env.AFT_LOG_STDERR === "1") {
        writeToStderr(line);
        return;
      }
      if (batch.length + line.length > MAX_BATCH_CHARS) writeBatch();
      batch += line;
      batchLines += 1;
      if (batchLines >= MAX_BATCH_LINES) {
        writeBatch();
      } else if (timer === undefined) {
        timer = setTimeout(writeBatch, MAX_WAIT_MS);
        // A host that is done must not stay alive for its log.
        timer.unref();
      }
    },
    flush() {
      writeBatch();
      // The sink writes in order, so this also waits for earlier batches and
      // for those of a flush that is still running.
      return sink.drain();
    },
  };
}
