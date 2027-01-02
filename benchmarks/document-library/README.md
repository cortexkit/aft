# Large document library

Run on Linux. Use a disposable directory outside Git on the build server's
native drive. `/proc` provides process CPU and peak RSS; reader CPU and aggregate
reader RSS are sampled, so short-lived children can be missed. Do not copy the
library or cache back to the checkout.

```sh
cargo build --locked --profile stage -p agent-file-tools --bin aft
work=$(mktemp -d "${CARGO_TARGET_DIR:?use the server's target volume}/document-library.XXXXXX")
curl --fail --location --max-time 180 https://www.cs.cmu.edu/~enron/enron_mail_20150507.tar.gz -o "$work/enron.tar.gz"
python3 benchmarks/document-library/build.py "$work/library" --manifest "$work/manifest.json" --enron "$work/enron.tar.gz"
python3 benchmarks/document-library/measure.py --binary "$CARGO_TARGET_DIR/stage/aft" \
  --root "$work/library" --manifest "$work/manifest.json" --storage "$work/cache" \
  --output "$work/measurements" --cpus 8 --changes
```

Omit `--enron` if the download is unavailable. The generator then uses distinct
synthetic email with deterministic size and topic variation. With the archive, it
adds a unique benchmark paragraph to each original message. This is the public
CMU corpus, not anyone's local mailbox. Don't publish excerpts from result logs.
Generating the protected EPUB fixture requires `openssl`; no password recovery
is involved. `--divisor 10` makes a roughly 10,000-document sample;
`--divisor 10000 --skip-edges` makes a quick format smoke test.

The runner uses separate fresh AFT cache directories for first-word grep,
first-word search, and idle fill. It doesn't flush the kernel page cache. It logs idle completion,
background responsiveness, broad warm calls, disk use, optional edits, in-process
switch-away/back, and a fresh AFT process over the same store. `--changes`
modifies the generated library, so regenerate it before a comparable run.
Each phase writes a JSONL row and flushes it before proceeding. A timed-out
round or a capped tool reply is not a successful full-library scan.

For uncapped cohorts, use `--divisor 2` (about 50,000 files) or the full
corpus, then build `cargo build --locked --profile stage -p agent-file-tools
--bin aft --features test-support` and set `AFT_BENCH_DOCUMENT_LIMIT=100000`
when invoking `measure.py`. The production binary ignores the variable. Use
separate storage for each run. The format and size limit of saved document
lists, the text cache limit, and ordinary RPC time budgets are unchanged.

For admission checks, give `build.py --documents 100000` to bring the number
of document candidates (not total files) to 100,000 by adjusting the email
count. Give `measure.py --neighbor --settle-seconds 60` to sample `read` in a
small project opened by another session of the same AFT process during fill,
and sample current AFT RSS after a minute of idle. With
`AFT_BENCH_DOCUMENT_PHASES=1`, the `test-support` binary logs list
read/parse and candidate discovery/sort wall times. The per-file phases add time
across parallel workers; do not sum them into an RPC wall time.

`--meaning --meaning-wait SECONDS` measures the question and published
progress using a provisioned Local AI Engine. Where none is installed, use
`--fake-vectors --meaning-wait SECONDS`. This uses a loopback Ollama-shaped
stand-in returning normalized 384-dimensional vectors. It measures AFT's
passage handling, vector storage, memory and retrieval, **not** real embedding
speed, result quality, or the Local AI Engine's wire overhead. Use a smaller
sample (`--divisor 10`) to avoid spending most of the job on fill.

To reach the real 2 GiB text-cache budget, generate a separate pressure library
with `--pressure-files 350` (about 3.7 GiB of source email), then run the
measurement with `--pressure`. It records the keys still resident at the end
of idle fill and changes to those keys after each ordinary repeated grep. Cache
byte counts are not rounded to filesystem allocation units; both are reported.
