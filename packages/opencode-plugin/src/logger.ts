import { createPluginLog, type LogMeta } from "@cortexkit/aft-bridge";

const pluginLog = createPluginLog("[aft-plugin]");
const write = pluginLog.write;

export function log(message: string, data?: unknown): void {
  write("INFO", message, data);
}

export function debug(message: string, data?: unknown): void {
  write("DEBUG", message, data);
}

export function warn(message: string, data?: unknown): void {
  write("WARN", message, data);
}

export function error(message: string, data?: unknown): void {
  write("ERROR", message, data);
}

/**
 * Log with a session-id prefix. Use for messages that originate from a
 * specific OpenCode session (per-request errors, timeouts, crashes during
 * a session's tool call). Bridge-lifecycle logs (spawn, version, idle) are
 * project-scoped, not session-scoped — use `log`/`warn`/`error` for those.
 */
export function sessionLog(sessionId: string | undefined, message: string, data?: unknown): void {
  write("INFO", message, data, sessionId);
}

export function sessionDebug(sessionId: string | undefined, message: string, data?: unknown): void {
  write("DEBUG", message, data, sessionId);
}

export function sessionWarn(sessionId: string | undefined, message: string, data?: unknown): void {
  write("WARN", message, data, sessionId);
}

export function sessionError(sessionId: string | undefined, message: string, data?: unknown): void {
  write("ERROR", message, data, sessionId);
}

export function getLogFilePath(): string {
  return pluginLog.path;
}

/**
 * Resolves once every line logged so far is in the file. A host that is about
 * to exit has to await this, or it loses its last lines.
 */
export function flushLog(): Promise<void> {
  return pluginLog.flush();
}

/**
 * Adapter that exposes this logger as a {@link import("@cortexkit/aft-bridge").Logger}
 * for the shared bridge package. The bridge package never knows about this log
 * file or the `[aft-plugin]` tag — it just calls `log/debug/warn/error` and we map
 * its `LogMeta.sessionId` into our internal session-prefix shape.
 */
export const bridgeLogger = {
  debug(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    sessionDebug(meta?.sessionId, message);
  },
  log(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    sessionLog(meta?.sessionId, message);
  },
  warn(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    sessionWarn(meta?.sessionId, message);
  },
  error(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    sessionError(meta?.sessionId, message);
  },
  getLogFilePath,
};
