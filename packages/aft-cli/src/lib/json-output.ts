import { type CommandPath, cliError } from "./argv.js";
import { CLI } from "./cli.js";

/** Forward one native JSON document, including on failure. Cached binaries can still emit text. */
export function writeNativeJson(
  path: CommandPath,
  native: { stdout: string; stderr: string; status: number },
  write = (text: string): void => {
    process.stdout.write(text);
  },
): number {
  let document: unknown;
  try {
    document = JSON.parse(native.stdout);
  } catch {
    // Older native builds may log before the report or emit only a text diagnostic.
  }
  if (typeof document === "object" && document !== null) {
    if ("help" in document && typeof document.help === "string") {
      write(`${JSON.stringify({ ...document, help: `${CLI} ${path} --help` })}\n`);
    } else write(native.stdout);
    return native.status;
  }
  const error =
    native.stderr.trim() || native.stdout.trim() || "The AFT binary did not return JSON.";
  write(`${JSON.stringify({ error, help: `${CLI} ${path} --help` })}\n`);
  return native.status || 1;
}

export function nativeJsonLaunchError(path: CommandPath, error: string): number {
  cliError(path, error, true);
  return 1;
}
