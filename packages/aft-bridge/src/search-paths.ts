import * as path from "node:path";

/** One place that a `grep` path argument names. */
export interface SearchPath {
  /** The text that names it, as typed. */
  raw: string;
  /** Its absolute path, still with any `*`. */
  path: string;
  /** The existing folder or file that a permission check must judge: `path`
   * itself, or for a pattern the folder that holds everything it can match. */
  folder: string;
}

interface Places {
  resolve(target: string): string;
  exists(absolute: string): boolean;
}

function searchPath(raw: string, places: Places): SearchPath {
  const absolute = places.resolve(raw);
  if (!absolute.includes("*") || places.exists(absolute)) {
    return { raw, path: absolute, folder: absolute };
  }
  const { root } = path.parse(absolute);
  let folder = root;
  for (const part of absolute.slice(root.length).split(path.sep).filter(Boolean)) {
    const next = path.join(folder, part);
    if (/[*?[{]/.test(part) && !places.exists(next)) break;
    folder = next;
  }
  return { raw, path: absolute, folder };
}

/** Split at commas outside `{a,b}` and `[a,b]`. */
function splitAtCommas(raw: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index < raw.length; index++) {
    const char = raw[index];
    if (char === "{" || char === "[") depth++;
    else if (char === "}" || char === "]") depth = Math.max(0, depth - 1);
    else if (char === "," && depth === 0) {
      parts.push(raw.slice(start, index));
      start = index + 1;
    }
  }
  parts.push(raw.slice(start));
  return parts.map((part) => part.trim()).filter(Boolean);
}

function existingPaths(raw: string, places: Places): SearchPath[] | undefined {
  const whole = searchPath(raw, places);
  const isPattern = whole.folder !== whole.path;
  if (!isPattern && places.exists(whole.path)) return [whole];

  const parts = splitAtCommas(raw);
  if (parts.length > 1) {
    const found = parts.map((part) => existingPaths(part, places));
    if (!found.some(Boolean)) return undefined;
    return found.flatMap((paths, index) => paths ?? [searchPath(parts[index], places)]);
  }

  const fragments = raw.split(/\s+/).filter(Boolean);
  if (fragments.length > 1) {
    const paths = fragments.map((fragment) => searchPath(fragment, places));
    const leadsSomewhere = (entry: SearchPath) => places.exists(entry.folder);
    // A path with a `*` can hold blanks itself, so blanks separate it only
    // when every fragment leads somewhere.
    const splits = raw.includes("*") ? paths.every(leadsSomewhere) : paths.some(leadsSomewhere);
    if (splits) return paths;
  }
  return isPattern && places.exists(whole.folder) ? [whole] : undefined;
}

/**
 * Read a `grep` path argument that names one place, or several with commas or
 * blanks between them, each with or without a `*`. An existing file or folder
 * of exactly this name wins over reading the text as a list.
 *
 * The engine reads the argument in the same way (`grep_paths.rs`). A plugin
 * must know the places too, because it asks the host about each before the
 * engine sees the call.
 */
export function splitSearchPaths(raw: string, places: Places): SearchPath[] {
  return existingPaths(raw, places) ?? [searchPath(raw, places)];
}
