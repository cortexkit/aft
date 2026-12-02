import { lstatSync, readdirSync } from "node:fs";
import { join } from "node:path";

/** Discover the retained native log generations, newest files first. */
export function engineLogFiles(directory: string): string[] {
  const files: { path: string; modified: number }[] = [];
  try {
    for (const name of readdirSync(directory)) {
      if (!/^aft-\d+\.log(?:\.1)?$/.test(name)) continue;
      try {
        const path = join(directory, name);
        const stat = lstatSync(path);
        if (stat.isFile()) files.push({ path, modified: stat.mtimeMs });
      } catch {
        // Rotation or cleanup can remove a file during discovery.
      }
    }
  } catch {
    // Storage and its log directory are created lazily.
  }
  return files
    .sort((a, b) => b.modified - a.modified || a.path.localeCompare(b.path))
    .map((file) => file.path);
}
