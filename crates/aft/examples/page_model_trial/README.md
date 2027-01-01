# Scanned-table trial

Run the trial on Apple silicon macOS with the Local AI Engine kit and a Python 3
environment with Pillow installed. Start from the AFT checkout root with the two
trial binaries in `target/trial/`. The scratch folder must be on the kit's disk;
allow room for the first run's 1.23 GB model download.

```sh
KIT=/absolute/path/to/engine-kit   # contains pages.py
PAGES=/absolute/path/to/bill-pngs
SCRATCH=/absolute/path/to/trial-scratch-on-kit-disk
OUT=/absolute/path/to/trial-results
WORD='literal from one table cell in each PDF'

# Repeat for each bill. Give the PNGs in page order.
mkdir -p "$OUT"
python3 crates/aft/examples/page_model_trial/png_to_pdf.py \
  "$OUT/bill.pdf" "$PAGES/bill-page-1.png" "$PAGES/bill-page-2.png"

target/trial/page_model_trial --aft target/trial/aft --kit "$KIT" \
  --scratch "$SCRATCH" --out "$OUT" --word "$WORD" "$OUT/bill.pdf"
```

`--word` is a case-sensitive literal, not a regular expression. Add more PDFs
after the first, or run separately if the bills need different search words.
The engine cache stays at `$SCRATCH/engine`; the AFT home, project, caches and
storage are fresh for each run. AFT uses the trial's local socket, not your
installed service. The bridge relays application errors without retrying them.

The terminal shows the same Markdown saved under `$OUT/trial-*`, one numbered
report per input PDF. Per-page elapsed times start at the first **tool** read
after parsing native PDF page boundaries; they include stock OCR and retries.
Read output includes AFT's own notes and limits. Compare it to the numbered JSON
answers in the matching `.answers` folder, including any error responses.
First and final answer times are measured from the same start, not added
together. A three-minute deadline bounds polling for a page. An exit status of
1 means an error, a read still pending at the cutoff, or a missing grep match;
the reports are still useful. A match alone does not establish that the engine
read the cell correctly: compare the displayed table and its raw reply.

## Offline smoke test

With a built `aft` and trial binary, run from the checkout root:

```sh
python3 crates/aft/examples/page_model_trial/smoke.py \
  "$(pwd)/target/trial/page_model_trial" "$(pwd)/target/trial/aft" "$(pwd)/target/trial"
```

This uses the repository's synthetic scanned PDF, the real confined document
child and real `read` and `grep` handlers. It needs no Python packages, kit or
network. On macOS, AFT runs Apple's native text recognition. The smoke test
cannot pass on virtual Macs where that recognition is unavailable: it can read
the PDF but never reaches the table-model requests. On Linux, `--fake` seeds
simple OCR geometry to avoid portable model downloads, but still rasterizes
with the real child. Windows cannot run the trial because the trial's page
endpoint is Unix-only. To build both executables, use:

```sh
cargo build --profile stage -p agent-file-tools --features test-hooks,aft-tools/test-support \
  --bin aft --example page_model_trial
```

These are trial binaries only; do not install or publish them as AFT releases.
