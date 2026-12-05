import { type CommandPath, cliError } from "./argv.js";
import { CLI } from "./cli.js";

function nativeDocument(stdout: string): object | null {
  try {
    const document: unknown = JSON.parse(stdout);
    return typeof document === "object" && document !== null ? document : null;
  } catch {
    return null;
  }
}

export function nativeJsonError(stdout: string): string | undefined {
  const document = nativeDocument(stdout);
  return document && "error" in document && typeof document.error === "string"
    ? document.error
    : undefined;
}

/** Forward one native JSON document, including on failure. Cached binaries can still emit text. */
export function writeNativeJson(
  path: CommandPath,
  native: { stdout: string; stderr: string; status: number },
  write = (text: string): void => {
    process.stdout.write(text);
  },
): number {
  const document = nativeDocument(native.stdout);
  if (document) {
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
