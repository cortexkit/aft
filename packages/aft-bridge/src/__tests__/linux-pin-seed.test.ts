import { afterEach, expect, test } from "bun:test";
import { mkdir, mkdtemp, readdir, readFile, rm, stat, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { assertSeededPinReused, seedLinuxExecutablePin } from "./test-utils/linux-pin-seed.js";

const dirs: string[] = [];

afterEach(async () => {
  await Promise.all(dirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

async function fixture() {
  const dir = await mkdtemp(join(tmpdir(), "linux-pin-seed-test-"));
  dirs.push(dir);
  const binary = join(dir, "aft-binary");
  await writeFile(binary, "not really an executable\n", { mode: 0o755 });
  return { dir, binary, storage: join(dir, "storage"), seedRoot: join(dir, "seeds") };
}

test.skipIf(process.platform !== "linux")(
  "seeded pin is a separate 0500 file of the same size under run/aft-images",
  async () => {
    const { binary, storage, seedRoot } = await fixture();
    const seeded = await seedLinuxExecutablePin(binary, storage, seedRoot);
    if (!seeded) throw new Error("seeding returned null on Linux");

    expect(seeded.imageDir.startsWith(join(storage, "run", "aft-images"))).toBe(true);
    const source = await stat(binary, { bigint: true });
    const pin = await stat(join(seeded.imageDir, "aft"), { bigint: true });
    // AFT only reuses a pin that is not the running image's own inode.
    expect(pin.ino).not.toBe(source.ino);
    expect(pin.size).toBe(source.size);
    expect(pin.mode & 0o7777n).toBe(0o500n);
    expect(pin.ino).toBe(seeded.inode);
    expect((await stat(seedRoot)).mode & 0o777).toBe(0o700);
  },
);

test.skipIf(process.platform !== "linux")(
  "a second storage root shares the same seed copy",
  async () => {
    const { binary, storage, seedRoot } = await fixture();
    const first = await seedLinuxExecutablePin(binary, storage, seedRoot);
    const second = await seedLinuxExecutablePin(binary, `${storage}-2`, seedRoot);
    expect(first?.inode).toBeDefined();
    expect(second?.inode).toBe(first?.inode as bigint);
  },
);

test.skipIf(process.platform !== "linux")(
  "a symlinked seed root is refused without changing its target",
  async () => {
    const { dir, binary, storage, seedRoot } = await fixture();
    const outside = join(dir, "outside");
    await mkdir(outside, { mode: 0o700 });
    const sentinel = join(outside, "keep");
    await writeFile(sentinel, "keep me");
    await symlink(outside, seedRoot);

    expect(await seedLinuxExecutablePin(binary, storage, seedRoot)).toBeNull();
    expect(await readdir(outside)).toEqual(["keep"]);
    expect(await readFile(sentinel, "utf8")).toBe("keep me");
  },
);

test.skipIf(process.platform !== "linux")(
  "pruning removes a stale seed symlink without changing its target",
  async () => {
    const { dir, binary, storage, seedRoot } = await fixture();
    const outside = join(dir, "outside");
    await mkdir(outside);
    const sentinel = join(outside, "keep");
    await writeFile(sentinel, "keep me");
    await mkdir(seedRoot, { mode: 0o700 });
    await symlink(outside, join(seedRoot, "old-key"));

    const seeded = await seedLinuxExecutablePin(binary, storage, seedRoot);
    if (!seeded) throw new Error("seeding returned null on Linux");
    expect(await readdir(seedRoot)).toEqual([basename(seeded.imageDir)]);
    expect(await readdir(outside)).toEqual(["keep"]);
    expect(await readFile(sentinel, "utf8")).toBe("keep me");
  },
);

test.skipIf(process.platform !== "linux")(
  "reuse check fails loudly unless AFT locked the seeded directory and kept the file",
  async () => {
    const { binary, storage, seedRoot } = await fixture();
    const seeded = await seedLinuxExecutablePin(binary, storage, seedRoot);
    if (!seeded) throw new Error("seeding returned null on Linux");

    // AFT never touched this directory: its pin layout no longer matches.
    await expect(assertSeededPinReused(seeded)).rejects.toThrow(/image\.lock missing/);
    await expect(assertSeededPinReused(seeded)).rejects.toThrow(/linux_image\.rs/);

    // AFT locked the directory and reused the seeded file.
    await writeFile(join(seeded.imageDir, "image.lock"), "");
    await assertSeededPinReused(seeded);

    // AFT rejected the seed and published its own copy over it.
    const pin = join(seeded.imageDir, "aft");
    await rm(pin);
    await writeFile(pin, "aft's own copy\n", { mode: 0o500 });
    await expect(assertSeededPinReused(seeded)).rejects.toThrow(/aft inode replaced/);
  },
);
