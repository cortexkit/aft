import { homedir } from "node:os";
import { join } from "node:path";
import { PLATFORM_ARCH_MAP } from "./platform.js";

interface CacheEnvironment {
  AFT_CACHE_DIR?: string;
  XDG_CACHE_HOME?: string;
  LOCALAPPDATA?: string;
  APPDATA?: string;
  USERPROFILE?: string;
  HOME?: string;
}

/** Environment values used by OpenCode's xdg-basedir path resolution. */
export interface OpenCodePathEnvironment {
  XDG_CACHE_HOME?: string;
  XDG_CONFIG_HOME?: string;
}

function homeDir(env: CacheEnvironment): string {
  return (process.platform === "win32" ? env.USERPROFILE || env.HOME : env.HOME) || homedir();
}

/** Resolve OpenCode's cache root using xdg-basedir semantics on every OS. */
export function getOpenCodeCacheRoot(
  env: OpenCodePathEnvironment = process.env,
  home = homedir(),
): string {
  return join(env.XDG_CACHE_HOME || join(home, ".cache"), "opencode");
}

export function getOpenCodeConfigRoot(
  env: OpenCodePathEnvironment = process.env,
  home = homedir(),
): string {
  return join(env.XDG_CONFIG_HOME || join(home, ".config"), "opencode");
}

/**
 * Resolve the root shared by AFT's downloadable binaries and LSP artifacts.
 *
 * `AFT_CACHE_DIR` is an explicit root override. Otherwise Windows follows
 * LOCALAPPDATA, then APPDATA, while POSIX platforms use XDG_CACHE_HOME or
 * `~/.cache`. macOS intentionally follows the POSIX `~/.cache` layout: that is
 * where existing AFT artifacts live, so switching to `~/Library/Caches` would
 * strand the cache rather than consolidate it.
 */
export function getAftCacheRoot(env: CacheEnvironment = process.env): string {
  if (env.AFT_CACHE_DIR) return env.AFT_CACHE_DIR;

  if (process.platform === "win32") {
    const base = env.LOCALAPPDATA || env.APPDATA || join(homeDir(env), "AppData", "Local");
    return join(base, "aft");
  }

  const base = env.XDG_CACHE_HOME || join(homeDir(env), ".cache");
  return join(base, "aft");
}

/** Directory holding versioned AFT binaries. */
export function getAftBinaryCacheDir(env: CacheEnvironment = process.env): string {
  return join(getAftCacheRoot(env), "bin");
}

/** Directory holding npm-installed LSP packages. */
export function getAftLspPackagesDir(env: CacheEnvironment = process.env): string {
  return join(getAftCacheRoot(env), "lsp-packages");
}

/** Directory holding GitHub-installed LSP binaries. */
export function getAftLspBinariesDir(env: CacheEnvironment = process.env): string {
  return join(getAftCacheRoot(env), "lsp-binaries");
}

/**
 * Where the binary cache keeps AFT's program for `version`, with or without its
 * `v`. Downloads, the plugins and the CLI all ask here. Windows has a folder per
 * processor below the version: a native and an emulated host can share one cache,
 * and each needs its own pair of program and launcher.
 */
export function versionedBinaryPath(
  cacheDir: string,
  version: string,
  platform: string = process.platform,
  arch: string = process.arch,
): string {
  const versionDir = join(cacheDir, version.startsWith("v") ? version : `v${version}`);
  if (platform !== "win32") return join(versionDir, "aft");
  return join(versionDir, PLATFORM_ARCH_MAP.win32?.[arch] ?? `win32-${arch}`, "aft.exe");
}
