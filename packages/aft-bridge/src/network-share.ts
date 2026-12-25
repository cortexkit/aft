import { lstatSync, readlinkSync } from "node:fs";
import { dirname, isAbsolute, join, parse, resolve, sep } from "node:path";

/**
 * Network folders, told apart by the text of a path alone.
 *
 * Windows signs in to a server as the person as soon as a program opens or
 * only resolves a path such as `\\server\share\file`. The engine asks the
 * person before it touches such a path, so a plugin must not look at it
 * first. MUST match the engine's rule (`network_share.rs` in `aft-base`): the
 * tests of both read `test-vectors/network-share/samples.json`.
 */
export interface NetworkShare {
  /** In lower case; `.` when the text doesn't tell the server. */
  server: string;
  /** In lower case; empty for a path that names only the server. */
  share: string;
}

const SEPARATOR = /[\\/]/;
/** More links than Windows follows in one path, which stops after 63. */
const MAX_LINKS = 64;

/** Folders of the Windows device namespace in which other devices are found. */
const DEVICE_FOLDERS = new Set(["global", "globalroot", "global??", "??", "dosdevices", "device"]);
/** The usual names of the network folder in that namespace. */
const NETWORK_DEVICES = new Set(["unc", "mup", "lanmanredirector", "webdavredirector"]);

const isDrive = (name: string | undefined): boolean => /^[a-z]:$/i.test(name ?? "");

/** The share that `text` names by the rules of Windows, on every system. */
export function networkShareInText(text: string): NetworkShare | undefined {
  const start = /^(?:[\\/]{2}|[\\/]\?\?(?=[\\/]))/.exec(text)?.[0];
  if (start === undefined) return undefined;
  const names = text.slice(start.length).split(SEPARATOR).filter(Boolean);
  if (start.length > 2 || names[0] === "?" || names[0] === ".") {
    if (start.length === 2) names.shift();
    // Windows takes the text behind these two exactly as it is, and shortens
    // any other spelling first.
    const exact = text.startsWith("\\\\?\\") || text.startsWith("\\??\\");
    return shareBehindDevice(names, exact);
  }
  return names[0] === undefined ? undefined : shareOnServer(names[0], names[1]);
}

function shareOnServer(server: string, share = ""): NetworkShare | undefined {
  const name = server.toLowerCase();
  // Windows serves the files of its own Linux systems under these names. A dot
  // name in the place of the share could lead to another server.
  if ((name === "wsl$" || name === "wsl.localhost") && share !== "." && share !== "..") {
    return undefined;
  }
  return { server: name, share: share.toLowerCase() };
}

/**
 * The share named by a path into the device namespace. Only a few names there
 * are known to stay on this computer, so every other one counts as a network
 * path. With `exact`, Windows doesn't shorten `..` in the path.
 */
function shareBehindDevice(names: string[], exact: boolean): NetworkShare | undefined {
  if (exact && names.includes("..")) {
    // Only a drive has no other server to climb to.
    return isDrive(names[0]) ? undefined : { server: ".", share: ".." };
  }
  const path: string[] = [];
  for (const name of names) {
    if (name === "..") path.pop();
    else if (name !== ".") path.push(name.toLowerCase());
  }
  const [first, second, third] = path;
  if (first === undefined || isDrive(first) || first === "pipe") return undefined;
  if (first.startsWith("volume{") && first.endsWith("}")) return undefined;
  if (first === "globalroot" && second === "device" && third?.startsWith("harddiskvolume")) {
    return undefined;
  }
  let at = 0;
  while (DEVICE_FOLDERS.has(path[at] ?? "")) at += 1;
  if (NETWORK_DEVICES.has(path[at] ?? "")) {
    // A redirector's path may name the connected drive first: `;Z:0000`.
    const [server = "", share] = path.slice(at + 1).filter((name) => !name.startsWith(";"));
    return shareOnServer(server, share);
  }
  return { server: ".", share: path.join("\\") };
}

function sameShare(left: NetworkShare, right: NetworkShare | undefined): boolean {
  // Without a known server two paths can't be told to be on the same one.
  return left.server !== "." && left.server === right?.server && left.share === right.share;
}

/**
 * Whether a look at the absolute path `target` would reach a network folder
 * other than the one on which `ownFolder`, the project, lies: by its text, or
 * through a link on its way. Such a path has to stay untouched until the
 * engine has asked. The links are read one by one, so nothing follows them.
 *
 * Always false outside Windows, where two leading slashes name nothing special.
 */
export function reachesNetworkShare(target: string, ownFolder?: string): boolean {
  if (process.platform !== "win32") return false;
  const own = ownFolder === undefined ? undefined : networkShareInText(ownFolder);
  const isForeign = (path: string): boolean => {
    const share = networkShareInText(path);
    return share !== undefined && !sameShare(share, own);
  };
  if (isForeign(target)) return true;
  if (!isAbsolute(target)) return false;

  let { root: reached } = parse(target);
  let names = target.slice(reached.length).split(SEPARATOR).filter(Boolean);
  let links = 0;
  while (names.length > 0) {
    const name = names.shift() as string;
    if (name === ".") continue;
    if (name === "..") {
      reached = dirname(reached);
      continue;
    }
    const next = join(reached, name);
    let link: string;
    try {
      if (!lstatSync(next).isSymbolicLink()) {
        reached = next;
        continue;
      }
      link = readlinkSync(next);
    } catch {
      // Nothing can be reached through a part that is missing or closed.
      return false;
    }
    if (isForeign(link)) return true;
    links += 1;
    if (links > MAX_LINKS) return false;
    const linked = isAbsolute(link) ? link : `${reached}${sep}${link}`;
    const { root } = parse(linked);
    names = [...linked.slice(root.length).split(SEPARATOR).filter(Boolean), ...names];
    reached = resolve(root);
  }
  return false;
}
