# Document word-search benchmark

Build the real AFT binary with `cargo build --profile stage -p agent-file-tools --bin aft`, then run:

```sh
python3 benchmarks/document-search/quality.py --binary target/stage/aft
```

The script downloads [XQuAD](https://github.com/google-deepmind/xquad) and [Belebele](https://huggingface.co/datasets/facebook/belebele) (CC BY-SA 4.0) at run time. Nothing from either dataset is committed. It groups each dataset's distinct paragraphs in fours in generated Word files, and runs each language's original questions on its own corpus. It uses no answer options or annotations for ranking. A hit is correct when its file and source-line range contain the target paragraph. The reference is BM25 with unmodified Unicode word spellings on the same passages, k1=1.2 and b=0.5. Output includes each dataset/language and the pooled first-hit and first-five rates per language. It also groups misses by the share of question words present in the target after case folding, removing accents, and treating all Turkish i spellings alike. `--limit`, `--dataset`, and `--language` are useful for a smoke run and do not shrink the search corpus.

Temporary corpora go in the system temporary directory by default and are deleted after each run. If you pass `--workdir`, choose a location outside Git: search intentionally skips documents in Git checkouts unless named directly.

The warm-cache latency case is separate and runs with the same optimized profile:

```sh
AFT_TEST_AFT_BINARY="$PWD/target/stage/aft" cargo test --features test-hooks -p agent-file-tools --test integration -- document_search_measure_saved_corpus --ignored --nocapture
```

That case fills the real document cache and folder list for 5,000 Word documents with about 100 KB of extracted text each. It reports end-to-end times for three five-word questions: one with selective hits, one with no hits, and one with a word in almost every file. The integration harness uses the optimized binary named by `AFT_TEST_AFT_BINARY`. These benchmarks are not CI jobs.

## Search by meaning

Build the public search tool with its measurement hook:

```sh
cargo build --profile stage -p agent-file-tools --features test-hooks --bin aft --example document-search-bridge
python3 benchmarks/document-search/meaning.py --run-id my-run --host-dir /path/to/synapse-host
```

Use the Local AI Engine host and public packages supplied by SYNAPSE, or pass `--connection /path/to/connection.json` for a running CortexKit service. The loopback bridge forwards the public engine requests without logging their text. The script waits for AFT's own fill, then asks its public `search` tool; it does not calculate embeddings or choose candidates itself. Folders mix generated Word files, Markdown notes, plain text, and a code file. Questions are compared with the same-language and translated answer corpora. For a small run, use `--dataset XQuAD --language en tr --target de --limit 20`. Use `--holdout 0.1` to omit some answer paragraphs and find a similarity score below which AFT could say it found no clear answer. Validate that score on a separate run before using it.

For ranked results on a machine without a graphics card, send `document-rank-pairs.jsonl` to SYNAPSE and save the scores it returns. Use a distinct `--run-id` for each run. Then run:

```sh
python3 benchmarks/document-search/meaning.py --scores returned-scores.jsonl
```

Keep the trials and candidate files out of the repository. They contain excerpts of the downloaded benchmark corpus.

Use `--cross-limit 33` for all 8,360 same-language questions and a cross-language sample of up to 792 questions: 33 per dataset in each of the 12 directions. The script reports AFT's word lane alone on the same passages, then the combined results, then the reranked results when scores are available.

For fill and latency measurements, add `--latency-passages 40000` or `--latency-passages 100000` and choose `--wait` to suit the processor. This uses synthetic notes rather than downloading a corpus. It measures AFT's fill and both the time before ranking and the full tool call.

When a Linux job's time limit is too short for a sequential fill, `--fill-shards 8 --workers 8` fills eight folders in parallel. It moves the prepared files into one folder and measures queries there. The reported parallel preparation time is not the time to prepare one folder on a single processor.

To isolate the cost of a large search from embedding speed on Linux, run `python3 benchmarks/document-search/synthetic_latency.py --binary target/stage/aft --bridge target/stage/examples/document-search-bridge`. The stand-in returns deterministic 384-dimensional unit vectors, while AFT reads 100,000 synthetic passages and writes them with its usual document fill. The script reports first-search and warm-search median and 95th-percentile latency and the AFT process's memory compared with an empty folder. It does not clear the OS page cache or measure the real model's latency.
