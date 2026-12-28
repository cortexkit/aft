import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { devNull, tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { gzipSync } from "node:zlib";
import { MAX_BINARY_BYTES, MAX_DOWNLOAD_BYTES, writeVerifiedAsset } from "../download-asset.ts";

const name = "aft-linux-x64";
const payload = Buffer.from("AFT binary bytes");
const gzip = gzipSync(payload);
const sha256 = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");
const signal = new AbortController().signal;

function streamed(chunks: Iterable<Uint8Array>): ReadableStream<Uint8Array> {
  const iterator = chunks[Symbol.iterator]();
  return new ReadableStream({
    pull(controller) {
      const { value, done } = iterator.next();
      if (done) controller.close();
      else controller.enqueue(value);
    },
  });
}

test("writes the same bytes from raw and gzip assets", async () => {
  const dir = await mkdtemp(join(tmpdir(), "aft-download-asset-"));
  try {
    const path = join(dir, "aft.tmp");
    await writeVerifiedAsset(streamed([payload]), name, path, sha256(payload), signal);
    assert.deepEqual(await readFile(path), payload);
    await writeVerifiedAsset(
      streamed([gzip.subarray(0, 3), gzip.subarray(3)]),
      name,
      path,
      sha256(payload),
      signal,
      sha256(gzip),
    );
    assert.deepEqual(await readFile(path), payload);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("rejects an incorrect gzip SHA-256 even when the binary matches", async () => {
  await assert.rejects(
    writeVerifiedAsset(streamed([gzip]), name, devNull, sha256(payload), signal, sha256(payload)),
    /Checksum mismatch for aft-linux-x64\.gz:/,
  );
});

test("rejects an incorrect binary SHA-256 even when the gzip matches", async () => {
  await assert.rejects(
    writeVerifiedAsset(streamed([gzip]), name, devNull, sha256(gzip), signal, sha256(gzip)),
    /Checksum mismatch for aft-linux-x64:/,
  );
});

test("rejects a truncated gzip even when both SHA-256 values match", async () => {
  const truncated = gzip.subarray(0, -4);
  await assert.rejects(
    writeVerifiedAsset(
      streamed([truncated]),
      name,
      devNull,
      sha256(payload),
      signal,
      sha256(truncated),
    ),
    /unexpected end/i,
  );
});

const MiB = 1024 * 1024;

test("caps compressed bytes in a stream with no advertised length", async () => {
  assert.equal(MAX_DOWNLOAD_BYTES, 200 * MiB);
  function* longGzipHeader() {
    // FCOMMENT is a NUL-terminated gzip header field. A repeated nonzero chunk
    // reaches the input limit without allocating a large fixture or producing output.
    yield Buffer.from([0x1f, 0x8b, 8, 16, 0, 0, 0, 0, 0, 255]);
    const comment = Buffer.alloc(MiB, 65);
    for (let i = 0; i < 201; i++) yield comment;
  }
  await assert.rejects(
    writeVerifiedAsset(
      streamed(longGzipHeader()),
      name,
      devNull,
      sha256(payload),
      signal,
      sha256(gzip),
    ),
    /Download of aft-linux-x64\.gz exceeded 209715200 bytes/,
  );
});

for (const compressed of [true, false]) {
  test(`caps ${compressed ? "unpacked" : "historical raw"} binary bytes`, async () => {
    assert.equal(MAX_BINARY_BYTES, 256 * MiB);
    const raw = Buffer.alloc(MiB);
    const chunk = compressed ? gzipSync(raw) : raw;
    function* repeatedChunk() {
      for (let i = 0; i < 257; i++) yield chunk;
    }
    const hash = createHash("sha256");
    if (compressed) for (const bytes of repeatedChunk()) hash.update(bytes);
    await assert.rejects(
      writeVerifiedAsset(
        streamed(repeatedChunk()),
        name,
        devNull,
        sha256(payload),
        signal,
        compressed ? hash.digest("hex") : undefined,
      ),
      /Download of aft-linux-x64 exceeded 268435456 bytes/,
    );
  });
}

test("an abort cancels the source of a stalled gzip stream", async () => {
  const abort = new AbortController();
  let cancelled = false;
  let entered!: () => void;
  const started = new Promise<void>((resolve) => {
    entered = resolve;
  });
  const body = new ReadableStream<Uint8Array>(
    {
      pull(controller) {
        controller.enqueue(gzip.subarray(0, 3));
        entered();
        return new Promise<void>(() => {});
      },
      cancel() {
        cancelled = true;
      },
    },
    { highWaterMark: 0 },
  );
  const writing = writeVerifiedAsset(
    body,
    name,
    devNull,
    sha256(payload),
    abort.signal,
    sha256(gzip),
  );
  await started;
  abort.abort();
  await assert.rejects(writing, { name: "AbortError" });
  assert.equal(cancelled, true);
});
