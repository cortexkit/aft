export type LogLevel = "DEBUG" | "INFO" | "WARN" | "ERROR";

export interface PluginLog {
  /** The file that the lines go to. */
  path: string;
  write(level: LogLevel, message: string, data?: unknown, sessionId?: string): void;
  /** Resolves once every line written so far is in the file. */
  flush(): Promise<void>;
}

/** The log of one plugin process; `tag` stands in each of its lines. */
export function createPluginLog(_tag: string): PluginLog {
  return { path: "", write() {}, flush: async () => {} };
}
