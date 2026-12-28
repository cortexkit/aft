// Check the standalone programs with the downloader that the CLI and plugins
// ship. In particular, the signed Mac app is not the standalone executable.
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { mkdir, mkdtemp, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { createGzip } from "node:zlib";
import {
  MAX_BINARY_BYTES,
  MAX_DOWNLOAD_BYTES,
  writeVerifiedAsset,
} from "../packages/aft-bridge/src/download-asset.ts";
import { PLATFORM_ASSET_MAP } from "../packages/aft-bridge/src/platform.ts";

const [, , mode, programs, compressed] = process.argv;
if (!programs || !compressed || !["pack", "check"].includes(mode)) {
  throw new Error("usage: direct-downloads.mjs pack|check PROGRAMS COMPRESSED");
}

async function digest(path, limit) {
  const { size } = await stat(path);
  if (!size || size > limit) throw new Error(`${path}: ${size} bytes, expected 1 to ${limit}`);
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

async function check(name, scratch) {
  const original = join(programs, name);
  const archive = join(compressed, `${name}.gz`);
  const expected = await digest(original, MAX_BINARY_BYTES);
  if (mode === "pack") {
    await pipeline(
      createReadStream(original),
      createGzip(),
      createWriteStream(archive, { flags: "wx" }),
    );
  }
  const gzipHash = await digest(archive, MAX_DOWNLOAD_BYTES);
  const output = join(scratch, name);
  await writeVerifiedAsset(
    Readable.toWeb(createReadStream(archive), { strategy: { highWaterMark: 1 } }),
    name,
    output,
    expected,
    AbortSignal.timeout(300_000),
    gzipHash,
  );
  if ((await digest(output, MAX_BINARY_BYTES)) !== expected) {
    throw new Error(`${archive}: installed bytes differ from the tested program`);
  }
  await rm(output);
  console.log(`${archive}: ${(await stat(archive)).size} bytes, verified ${expected}`);
}

if (mode === "pack") await mkdir(compressed);
const scratch = await mkdtemp(join(tmpdir(), "aft-download-check-"));
try {
  for (const [platform, name] of Object.entries(PLATFORM_ASSET_MAP)) {
    await check(name, scratch);
    if (platform.startsWith("win32-")) await check(`aft-mxc-launch-${platform}.exe`, scratch);
  }
} finally {
  await rm(scratch, { recursive: true, force: true });
}
