import { createHash } from "node:crypto";
import { createWriteStream } from "node:fs";
import { Readable, Transform } from "node:stream";
import { pipeline } from "node:stream/promises";
import { createGunzip } from "node:zlib";

export const MAX_DOWNLOAD_BYTES = 200 * 1024 * 1024;
export const MAX_BINARY_BYTES = 256 * 1024 * 1024;

function verifiedBytes(name: string, expectedHash: string, limit: number): Transform {
  const hash = createHash("sha256");
  let bytes = 0;
  return new Transform({
    transform(chunk: Buffer, _encoding, callback) {
      bytes += chunk.byteLength;
      if (bytes > limit) {
        callback(new Error(`Download of ${name} exceeded ${limit} bytes after streaming`));
        return;
      }
      hash.update(chunk);
      callback(null, chunk);
    },
    flush(callback) {
      const actualHash = hash.digest("hex");
      if (actualHash === expectedHash) callback();
      else {
        callback(
          new Error(
            `Checksum mismatch for ${name}: expected ${expectedHash}, got ${actualHash}. ` +
              "The binary may have been tampered with.",
          ),
        );
      }
    },
  });
}

/** Write to a staging path that the caller may publish only after verification succeeds. */
export async function writeVerifiedAsset(
  body: ReadableStream<Uint8Array>,
  assetName: string,
  path: string,
  expectedHash: string,
  signal: AbortSignal,
  gzipHash?: string,
): Promise<void> {
  const source = Readable.fromWeb(body as Parameters<typeof Readable.fromWeb>[0]);
  const binary = verifiedBytes(assetName, expectedHash, MAX_BINARY_BYTES);
  const output = createWriteStream(path);
  if (gzipHash === undefined) {
    await pipeline(source, binary, output, { signal });
  } else {
    await pipeline(
      source,
      verifiedBytes(`${assetName}.gz`, gzipHash, MAX_DOWNLOAD_BYTES),
      createGunzip(),
      binary,
      output,
      { signal },
    );
  }
}
