import { existsSync } from "node:fs";
import { join } from "node:path";
import { spawn } from "./child-process.js";
import type { BashHostFallbackCause } from "./error-contract.js";
import { withPathPrepended } from "./path-env.js";
import { resolveCortexKitStorageRoot, resolveStoragePath } from "./storage-paths.js";

export const BASH_HOST_FALLBACK_BANNER =
  "[AFT host fallback - module transport down; no rewrites/compression/background]";
export const BASH_HOST_FALLBACK_MAX_OUTPUT_BYTES = 100 * 1024;
export const BASH_HOST_FALLBACK_MAX_TIMEOUT_MS = 10 * 60 * 1000;
export const BASH_HOST_FALLBACK_REFUSAL = "AFT module connection is down";

/** The Bash `description` prompt shared by the OpenCode and Pi plugins and the generated catalog. */
export const BASH_DESCRIPTION = "Human-readable description shown in UI (5-10 words)";

// Agent-visible text, approved by Ufuk; change it only with his approval.
const BASH_RUNON_MEMORY_DESCRIPTION =
  "On Linux and Windows, add `,Ngb` to ask for N GiB of memory, for example `linux,2c,16gb` or `windows,16gb` for a Rust build.";

/** The bash `runon` description shared by OpenCode, Pi and the module catalog. */
export const BASH_RUNON_DESCRIPTION =
  'Run on a remote build server: `linux` (2 vCPUs), or `linux,Nc` for N vCPUs such as `linux,8c`; add ",net" for outbound internet (offline by default). `windows` runs the command in Git Bash on a Windows build machine (no vCPU or network options). `macos` sends the command to a macOS machine for builds and tests that need macOS (no vCPU or network options).' +
  ` ${BASH_RUNON_MEMORY_DESCRIPTION}`;

/**
 * The bash `return_paths` argument's description, offered only beside `runon`.
 * Shared by the OpenCode and Pi tools and the module catalog.
 */
export const BASH_RETURN_PATHS_DESCRIPTION =
  "With runon: up to 64 files to copy back from the build server after the command, as paths relative to workdir inside the project (up to 128 MiB in total). Each verified file replaces the local file at the same path; the result lists every path as returned or not returned, with the reason.";

/** Guidance served only beside an available remote-run parameter. */
export const BASH_RUNON_GUIDANCE =
  'When remote runs are available, put `runon: "linux"` on build and test lines (cargo, bun test), including chains and pipes. A runon job\'s file changes are not copied back; only output, the exit code and return_paths files return. Edit locally first; name a file in return_paths to regenerate it remotely. Keep git, gh, interactive and file-editing commands local, and keep a line local if it needs this machine\'s own operating system or hardware (its sandbox, code signing, service manager, permission prompts or GUI frameworks) or runs a binary that already exists on this machine; a build or test that needs only macOS (its sandbox, code signing or file watching) can use runon: "macos" instead; building and testing still go remote, and a remote build leaves no binaries or target/ output in the local worktree. Add `,Nc` to request N vCPUs (`linux,4c`); without it the job gets 2 vCPUs. The job sees exactly the CPUs it gets, so ask for what the command uses: 2c (the default) for a single test binary or script, 4c for `cargo check`/clippy on one crate, 8c for a workspace test suite, and 16c for a large release build.';

export interface BashHostFallbackOptions {
  command: string;
  projectRoot: string;
  timeoutMs?: number;
  signal?: AbortSignal;
  env?: NodeJS.ProcessEnv;
}

export interface BashHostFallbackResult extends Record<string, unknown> {
  success: true;
  output: string;
  exit_code: number;
  truncated: boolean;
}

/**
 * Host fallback spawns with the raw host environment, which would put the
 * REAL `gh` in front of any governed repository's speech commands (the shim
 * normally rides the daemon-injected child PATH that fallback bypasses). Keep
 * the shims directory in front here too: the shim passes mechanical reads
 * through to the real gh without a daemon, and fails governed verbs closed
 * while the transport is down - exactly the fallback state. Without this, a
 * transport outage silently converts bot speech into ambient-credential posts.
 */
function pathKeyForPlatform(env: NodeJS.ProcessEnv, platform: NodeJS.Platform): string | undefined {
  return platform === "win32"
    ? Object.keys(env).find((key) => key.toLowerCase() === "path")
    : "PATH";
}

function mergeEnvForPlatform(
  env: NodeJS.ProcessEnv,
  overrides: NodeJS.ProcessEnv | undefined,
  platform: NodeJS.Platform,
): NodeJS.ProcessEnv {
  const merged = { ...env };
  if (platform === "win32" && overrides) {
    const overridesPath = Object.keys(overrides).some((key) => key.toLowerCase() === "path");
    if (overridesPath) {
      for (const key of Object.keys(merged)) {
        if (key.toLowerCase() === "path") delete merged[key];
      }
    }
  }
  return Object.assign(merged, overrides);
}

function hostFallbackEnvWithShims(
  env: NodeJS.ProcessEnv,
  platform: NodeJS.Platform,
): NodeJS.ProcessEnv {
  const normalized = withPathPrepended(env, undefined, platform);
  const pathKey = pathKeyForPlatform(normalized, platform);
  const inherited = pathKey === undefined ? undefined : normalized[pathKey];

  // Honor the caller-visible AFT_STORAGE_DIR override from the SAME env the
  // child will receive, falling back to the shared storage root.
  const storageRoot = normalized.AFT_STORAGE_DIR
    ? resolveStoragePath(normalized.AFT_STORAGE_DIR)
    : resolveCortexKitStorageRoot();
  const shimsDir = join(storageRoot, "shims");
  if (!existsSync(join(shimsDir, platform === "win32" ? "gh.cmd" : "gh"))) return normalized;

  const separator = platform === "win32" ? ";" : ":";
  const entries = (inherited ?? "").split(separator).filter((entry) => entry.length > 0);
  if (entries[0] === shimsDir) return normalized;
  normalized[pathKey ?? "PATH"] = [shimsDir, ...entries.filter((entry) => entry !== shimsDir)].join(
    separator,
  );
  return normalized;
}

export function hostFallbackPathWithShims(
  env: NodeJS.ProcessEnv,
  platform: NodeJS.Platform = process.platform,
): string | undefined {
  const normalized = hostFallbackEnvWithShims(env, platform);
  const pathKey = pathKeyForPlatform(normalized, platform);
  return pathKey === undefined ? undefined : normalized[pathKey];
}

export function bashHostFallbackAskPattern(
  command: string,
  cwd: string,
  cause: BashHostFallbackCause = "transport down",
): string {
  return `AFT UNAVAILABLE (${cause}) - host fallback execution:\n\nExact command:\n${command}\n\nWorking directory:\n${cwd}`;
}

/**
 * The last `BASH_HOST_FALLBACK_MAX_OUTPUT_BYTES` of a command's combined
 * output. Chunks are kept as received and the oldest are dropped or sliced
 * (without copying) once the cap is exceeded; the tail is copied into one
 * buffer only when the command finishes. Concatenating the whole tail on every
 * chunk copied up to the cap per chunk.
 */
export class OutputTail {
  private chunks: Buffer[] = [];
  private length = 0;
  /** Some output was dropped from the front to honour the cap. */
  truncated = false;
  /** Bytes copied while assembling output; tests use it to pin the cost. */
  copiedBytes = 0;

  constructor(private readonly maxBytes = BASH_HOST_FALLBACK_MAX_OUTPUT_BYTES) {}

  push(chunk: Buffer): void {
    this.chunks.push(chunk);
    this.length += chunk.byteLength;
    let excess = this.length - this.maxBytes;
    if (excess <= 0) return;
    this.truncated = true;
    while (excess > 0) {
      const first = this.chunks[0];
      if (first.byteLength <= excess) {
        this.chunks.shift();
        this.length -= first.byteLength;
        excess -= first.byteLength;
      } else {
        this.chunks[0] = first.subarray(excess);
        this.length -= excess;
        excess = 0;
      }
    }
  }

  bytes(): Buffer {
    this.copiedBytes += this.length;
    return Buffer.concat(this.chunks, this.length);
  }
}

function renderOutput(output: Buffer, exitCode: number): string {
  const body = output.toString("utf8");
  const separator = body.length === 0 || body.endsWith("\n") ? "" : "\n";
  return `${BASH_HOST_FALLBACK_BANNER}\n${body}${separator}[exit code: ${exitCode}]`;
}

/** Execute one explicitly-approved shell command without any AFT processing. */
export async function runBashHostFallback(
  options: BashHostFallbackOptions,
): Promise<BashHostFallbackResult> {
  const timeoutMs = Math.min(
    Math.max(1, options.timeoutMs ?? BASH_HOST_FALLBACK_MAX_TIMEOUT_MS),
    BASH_HOST_FALLBACK_MAX_TIMEOUT_MS,
  );

  if (options.signal?.aborted) {
    throw new DOMException("The host fallback command was aborted", "AbortError");
  }

  return await new Promise<BashHostFallbackResult>((resolve, reject) => {
    const child = spawn(options.command, {
      cwd: options.projectRoot,
      shell: true,
      env: hostFallbackEnvWithShims(
        mergeEnvForPlatform(process.env, options.env, process.platform),
        process.platform,
      ),
      stdio: ["ignore", "pipe", "pipe"],
      detached: process.platform !== "win32",
      windowsHide: true,
    });

    const output = new OutputTail();
    let timedOut = false;
    let aborted = false;
    let settled = false;
    let abortForceTimer: ReturnType<typeof setTimeout> | undefined;

    const capture = (chunk: Buffer | string) => {
      output.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
    };
    child.stdout?.on("data", capture);
    child.stderr?.on("data", capture);

    const kill = (signal: NodeJS.Signals) => {
      if (child.exitCode !== null || child.signalCode !== null) return;
      if (process.platform !== "win32" && child.pid !== undefined) {
        try {
          process.kill(-child.pid, signal);
          return;
        } catch {
          // The process may have exited between the liveness check and group kill.
        }
      }
      child.kill(signal);
    };
    const onAbort = () => {
      aborted = true;
      kill("SIGTERM");
      abortForceTimer = setTimeout(() => kill("SIGKILL"), 250);
      abortForceTimer.unref?.();
    };
    options.signal?.addEventListener("abort", onAbort, { once: true });

    const timer = setTimeout(() => {
      timedOut = true;
      kill("SIGKILL");
    }, timeoutMs);

    const cleanup = () => {
      clearTimeout(timer);
      if (abortForceTimer !== undefined) clearTimeout(abortForceTimer);
      options.signal?.removeEventListener("abort", onAbort);
    };

    child.once("error", (error) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(error);
    });
    child.once("close", (code) => {
      if (settled) return;
      settled = true;
      cleanup();
      if (aborted) {
        reject(new DOMException("The host fallback command was aborted", "AbortError"));
        return;
      }
      const exitCode = timedOut ? 124 : (code ?? 1);
      resolve({
        success: true,
        output: renderOutput(output.bytes(), exitCode),
        exit_code: exitCode,
        truncated: output.truncated,
      });
    });
  });
}
