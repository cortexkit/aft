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

The runner uses fresh AFT cache directories for first-word grep and first-word
search. It doesn't flush the kernel page cache. It logs idle completion,
background responsiveness, broad warm calls, disk use, optional edits, in-process
switch-away/back, and a fresh AFT process over the same store. `--changes`
modifies the generated library, so regenerate it before a comparable run.
Each phase writes a JSONL row and flushes it before proceeding. A timed-out
round or a capped tool reply is not a successful full-library scan.

`--meaning --meaning-wait SECONDS` enables the document lane and measures the
question and published progress. The production document lane requires a
provisioned Local AI Engine with a text embedding model; it does not fall back
to AFT's code embedding model. Report a missing model instead of treating a
lexical response as a meaning measurement.
