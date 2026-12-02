import { constants } from "node:fs";
import { chmod, copyFile, link, lstat, mkdir, readdir, rename, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

/*
 * Pre-publish AFT's Linux executable pin into a fresh rig storage root.
 *
 * On Linux every AFT module started by a subc daemon "pins" its executable at
 * startup: it copies the running image to
 * `<storage>/run/aft-images/<key>/aft` and fsyncs it, unless a pin for the same
 * image is already there. Filesystems with reflink make that copy free, but on
 * ext4 (hosted CI runners) a debug binary of several hundred MB costs seconds
 * to tens of seconds. A fresh rig storage would pay it on every daemon start,
 * inside the rig's startup deadline.
 *
 * This copies the binary once per image identity into a shared seed directory
 * and hard-links that copy into the rig storage, where AFT finds and reuses it.
 *
 * The layout is coupled to AFT's own: `ImageKey::directory_name`,
 * `ImageKey::matches_pin` and `pin_with` in
 * `crates/aft-base/src/pinned_executable/linux_image.rs` (the Rust test seed
 * `prepare_fixture_pin` there follows the same layout). If that layout
 * changes, `assertSeededPinReused` fails the rig start, so the old
 * startup cost cannot come back unnoticed.
 */

/** A pin seeded into one rig storage root. */
export interface SeededPin {
  /** Directory AFT should use for this image: `<storage>/run/aft-images/<key>`. */
  imageDir: string;
  /** Inode of the seeded `aft` file that AFT should keep using. */
  inode: bigint;
}

/**
 * Seed `storageDir` with a pin for `aftBinaryPath`. Returns null when seeding
 * is not possible (not Linux, or a copy or link failed, for example across
 * filesystems); AFT then pins on its own as it would without this. Tests of
 * this module pass their own `seedRoot` so they never prune the shared seeds.
 */
export async function seedLinuxExecutablePin(
  aftBinaryPath: string,
  storageDir: string,
  seedRoot?: string,
): Promise<SeededPin | null> {
  if (process.platform !== "linux") return null;
  const uid = process.getuid?.();
  if (uid === undefined) return null;
  const root = seedRoot ?? join(tmpdir(), `aft-subc-pin-seeds-${uid}`);
  try {
    await mkdir(root, { mode: 0o700 }).catch((err: NodeJS.ErrnoException) => {
      if (err.code !== "EEXIST") throw err;
    });
    // The predictable path in the temporary directory might already belong to someone else.
    const rootInfo = await lstat(root);
    if (!rootInfo.isDirectory() || rootInfo.uid !== uid || (rootInfo.mode & 0o022) !== 0) {
      return null;
    }
    const source = await stat(aftBinaryPath, { bigint: true });
    const key = imageKeyDirectoryName(source);
    const seed = await ensureSeed(aftBinaryPath, root, key, source.size);
    const imageDir = join(storageDir, "run", "aft-images", key);
    await mkdir(imageDir, { recursive: true, mode: 0o700 });
    const destination = join(imageDir, "aft");
    await link(seed, destination);
    const linked = await stat(destination, { bigint: true });
    return { imageDir, inode: linked.ino };
  } catch {
    return null;
  }
}

/**
 * Throw unless AFT used the seeded pin. Call it only after the module has
 * registered with the daemon: AFT pins before it attaches, so by then it has
 * locked `image.lock` in the directory it chose and either reused `aft` or
 * replaced it with its own copy (a new inode).
 */
export async function assertSeededPinReused(seeded: SeededPin): Promise<void> {
  const lockPresent = await stat(join(seeded.imageDir, "image.lock")).then(
    () => true,
    () => false,
  );
  const current = await stat(join(seeded.imageDir, "aft"), { bigint: true }).catch(() => null);
  if (lockPresent && current?.ino === seeded.inode) return;
  throw new Error(
    `AFT did not reuse the executable pin seeded at ${seeded.imageDir} ` +
      `(image.lock ${lockPresent ? "present" : "missing"}, ` +
      `aft inode ${current ? (current.ino === seeded.inode ? "unchanged" : "replaced") : "missing"}). ` +
      "The pin layout in crates/aft-base/src/pinned_executable/linux_image.rs probably changed; " +
      "update packages/aft-bridge/src/__tests__/test-utils/linux-pin-seed.ts to match.",
  );
}

/** Mirrors `ImageKey::directory_name`: device, inode, size and mtime in hex. */
function imageKeyDirectoryName(source: {
  dev: bigint;
  ino: bigint;
  size: bigint;
  mtimeNs: bigint;
}): string {
  const seconds = source.mtimeNs / 1_000_000_000n;
  const nanos = source.mtimeNs % 1_000_000_000n;
  return [source.dev, source.ino, source.size, seconds, nanos]
    .map((value) => value.toString(16))
    .join("-");
}

/**
 * Return a private copy of the binary for this image key, creating it once.
 * AFT only reuses a pin that is a separate file from the running image (a
 * different inode), mode 0500, with the same size; a hard link of the binary
 * itself would be rejected and replaced.
 */
async function ensureSeed(
  aftBinaryPath: string,
  seedRoot: string,
  key: string,
  size: bigint,
): Promise<string> {
  const directory = join(seedRoot, key);
  const seed = join(directory, "aft");
  const existing = await stat(seed, { bigint: true }).catch(() => null);
  if (existing && existing.size === size && (existing.mode & 0o7777n) === 0o500n) return seed;

  await pruneOtherSeeds(seedRoot, key);
  await mkdir(directory, { recursive: true });
  // Publish by rename so a concurrent rig never links a partial copy.
  const partial = join(directory, `aft.${process.pid}.part`);
  await rm(partial, { force: true });
  try {
    await copyFile(aftBinaryPath, partial, constants.COPYFILE_FICLONE);
    await chmod(partial, 0o500);
    await rename(partial, seed);
  } catch (err) {
    await rm(partial, { force: true });
    throw err;
  }
  return seed;
}

/**
 * Each rebuilt binary gets a new key, and every seed is a full copy of a large
 * debug binary, so keep only the current one. Pins already linked into a rig
 * storage keep their data; a rig that loses a seed it was about to link only
 * falls back to AFT's own copy.
 */
async function pruneOtherSeeds(seedRoot: string, key: string): Promise<void> {
  const entries = await readdir(seedRoot, { withFileTypes: true });
  await Promise.all(
    entries
      .filter((entry) => entry.name !== key)
      .map((entry) =>
        rm(join(seedRoot, entry.name), { recursive: entry.isDirectory(), force: true }),
      ),
  );
}
