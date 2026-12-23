import { createPluginLog, type LogMeta } from "@cortexkit/aft-bridge";

const pluginLog = createPluginLog("[aft-pi]");
const write = pluginLog.write;

export function log(message: string, data?: unknown): void {
  write("INFO", message, data);
}

export function warn(message: string, data?: unknown): void {
  write("WARN", message, data);
}

export function error(message: string, data?: unknown): void {
  write("ERROR", message, data);
}

/**
 * Log with a session-id prefix. Use for messages that originate from a
 * specific Pi session (per-request errors, timeouts, crashes during a
 * session's tool call). Bridge-lifecycle logs (spawn, version, idle) are
 * project-scoped, not session-scoped — use `log`/`warn`/`error` for those.
 */
export function sessionLog(sessionId: string, message: string, data?: unknown): void {
  write("INFO", message, data, sessionId);
}

export function sessionWarn(sessionId: string, message: string, data?: unknown): void {
  write("WARN", message, data, sessionId);
}

export function sessionError(sessionId: string, message: string, data?: unknown): void {
  write("ERROR", message, data, sessionId);
}

export function getLogFilePath(): string {
  return pluginLog.path;
}

/**
 * Resolves once every line logged so far is in the file. A host that is about
 * to exit has to await this, or it loses its last lines.
 */
export function flushLogs(): Promise<void> {
  return pluginLog.flush();
}

/**
 * Adapter that exposes this logger as a {@link import("@cortexkit/aft-bridge").Logger}
 * for the shared bridge package.
 */
export const bridgeLogger = {
  debug(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    write("DEBUG", message, undefined, meta?.sessionId);
  },
  log(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    if (meta?.sessionId) sessionLog(meta.sessionId, message);
    else write("INFO", message);
  },
  warn(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    if (meta?.sessionId) sessionWarn(meta.sessionId, message);
    else write("WARN", message);
  },
  error(message: string, meta?: LogMeta) {
    if (meta?.engineRecord) return;
    if (meta?.sessionId) sessionError(meta.sessionId, message);
    else write("ERROR", message);
  },
  getLogFilePath,
};
